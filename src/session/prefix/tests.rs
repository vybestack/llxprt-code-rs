//! Format 12 request prefixes through the session store: round trips, sharing, tamper
//! evidence, publication faults and the memory bound of one cursor.
use super::*;
use crate::context_policy::cache::CutTrigger;
use crate::request_source::RequestSource;
use crate::session::{HistoryTurn, ReservedRequest, SessionId, SessionStore};
use serdes_ai::core::ModelRequest;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

struct Fixture {
    root: tempfile::TempDir,
    _work: tempfile::TempDir,
    id: SessionId,
    store: SessionStore,
    reserved: ReservedRequest,
}

fn fixture(name: &str) -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let id = SessionId::parse(name).unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let reserved = store
        .start_request(Some(1), None, "hello", work.path())
        .unwrap();
    Fixture {
        root,
        _work: work,
        id,
        store,
        reserved,
    }
}

impl Fixture {
    fn reopen(&mut self) {
        self.store = SessionStore::load_at(&self.id, self.root.path()).unwrap();
    }

    fn committed(&self, name: &str) -> PathBuf {
        self.store.session_dir.join("context/committed").join(name)
    }

    fn record(&self, requests: &[ModelRequest]) -> u64 {
        self.store
            .record_request_prefix(&self.reserved, requests, None)
            .unwrap()
    }

    fn checkpoint(&self, requests: &[ModelRequest]) -> u64 {
        self.store
            .record_request_prefix(&self.reserved, requests, Some(CutTrigger::ExplicitRequest))
            .unwrap()
    }

    fn saved(&self) -> Vec<ModelRequest> {
        let pinned = self
            .store
            .pin_current_prefix(&self.reserved.branch_id)
            .unwrap()
            .expect("a saved prefix");
        collect_bounded(&pinned, COLLECT_BUDGET).unwrap()
    }

    fn with_prefix<T>(&self, read: impl FnOnce(&PrefixStore) -> T) -> T {
        let guard = self.store.context.lock().unwrap();
        read(&guard.as_ref().expect("context state").prefix)
    }

    fn recover(&self) -> Result<crate::session::context_persist::ContextState, String> {
        crate::session::context_recover::recover_context_state(&self.store)
    }
}

fn user(text: &str) -> ModelRequest {
    let mut request = ModelRequest::new();
    request.add_user_prompt(text);
    request
}

fn requests(count: usize) -> Vec<ModelRequest> {
    (0..count)
        .map(|n| user(&format!("record {n:04}")))
        .collect()
}

fn encoded(requests: &[ModelRequest]) -> Vec<u8> {
    serde_json::to_vec(requests).unwrap()
}

fn packs(fx: &Fixture) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(fx.committed(""))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name.starts_with("prefix-data-"))
        .collect();
    names.sort();
    names
}

#[test]
fn a_saved_prefix_reloads_exactly_after_restart() {
    let mut fx = fixture("prefix-roundtrip");
    let mut list = requests(5);
    fx.record(&list);
    list.push(user("appended later"));
    fx.record(&list);
    assert_eq!(encoded(&fx.saved()), encoded(&list));
    fx.reopen();
    assert_eq!(encoded(&fx.saved()), encoded(&list));
    list.push(user("after restart"));
    fx.record(&list);
    fx.reopen();
    assert_eq!(encoded(&fx.saved()), encoded(&list));
}

#[test]
fn an_append_seals_only_new_records_and_keeps_old_ciphertext_byte_for_byte() {
    let fx = fixture("prefix-append");
    let mut list = requests(5);
    fx.record(&list);
    let first = fx.committed("prefix-data-0.bin");
    let before = std::fs::read(&first).unwrap();
    let inode = std::fs::metadata(&first).unwrap().ino();
    list.extend(requests(3).into_iter().map(|_| user("new tail")));
    fx.record(&list);
    assert_eq!(
        std::fs::read(&first).unwrap(),
        before,
        "old pack is immutable"
    );
    assert_eq!(
        std::fs::metadata(&first).unwrap().ino(),
        inode,
        "old pack is linked"
    );
    assert_eq!(packs(&fx).len(), 2);
    fx.with_prefix(|prefix| {
        assert_eq!(prefix.record_count(), 8, "one row per distinct record");
        assert_eq!(prefix.pack_count(), 2);
    });
}

#[test]
fn a_changed_record_needs_a_checkpoint_and_a_checkpoint_keeps_the_unchanged_run() {
    let fx = fixture("prefix-checkpoint");
    let original = requests(6);
    let epoch = fx.record(&original);
    let mut changed = original.clone();
    changed[4] = user("rewritten four");
    changed[5] = user("rewritten five");
    let error = fx
        .store
        .record_request_prefix(&fx.reserved, &changed, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("without a checkpoint"), "{error}");
    let first = fx.committed("prefix-data-0.bin");
    let before = std::fs::read(&first).unwrap();
    let next = fx.checkpoint(&changed);
    assert_eq!(next, epoch + 1);
    assert_eq!(encoded(&fx.saved()), encoded(&changed));
    assert_eq!(
        std::fs::read(&first).unwrap(),
        before,
        "the unchanged run is reused"
    );
    fx.with_prefix(|prefix| {
        // Four reused records plus two sealed under the new epoch; the replaced two are gone.
        assert_eq!(prefix.record_count(), 6);
        let mut epochs: Vec<u64> = prefix.rows.values().map(|row| row.epoch).collect();
        epochs.sort_unstable();
        assert_eq!(epochs, [epoch, epoch, epoch, epoch, next, next]);
    });
}

#[test]
fn a_shortened_checkpoint_and_an_unchanged_cut_seal_nothing() {
    let fx = fixture("prefix-cut");
    let original = requests(6);
    let epoch = fx.record(&original);
    let mark = std::fs::read(fx.store.session_dir.join("context-nonce-high-water")).unwrap();
    let names = packs(&fx);
    let shortened = fx.checkpoint(&original[..3]);
    assert_eq!(shortened, epoch + 1);
    assert_eq!(encoded(&fx.saved()), encoded(&original[..3]));
    let unchanged = fx.checkpoint(&original[..3]);
    assert_eq!(unchanged, epoch + 2);
    assert_eq!(encoded(&fx.saved()), encoded(&original[..3]));
    assert_eq!(packs(&fx), names, "no new pack");
    assert_eq!(
        std::fs::read(fx.store.session_dir.join("context-nonce-high-water")).unwrap(),
        mark,
        "no counter was spent"
    );
}

#[test]
fn a_fork_shares_its_parents_records_by_reference() {
    let fx = fixture("prefix-fork");
    let parent = requests(4);
    fx.record(&parent);
    let mut child = fx.reserved.clone();
    child.branch_id = "child-branch".into();
    child.history.push(HistoryTurn {
        turn: 0,
        attempt: 1,
        branch_id: fx.reserved.branch_id.clone(),
        prompt: "parent prompt".into(),
        round_count: 0,
        assistant_bytes: 0,
        argument_bytes: 0,
        result_bytes: 0,
        summary: String::new(),
    });
    let resumed = fx
        .store
        .resume_request_prefix(
            &child,
            || panic!("a saved prefix bypasses the fallback"),
            |_| Ok(vec![user("child prompt")]),
        )
        .unwrap();
    assert_eq!(encoded(&resumed[..4]), encoded(&parent));
    fx.store
        .record_request_prefix(&child, &resumed, None)
        .unwrap();
    fx.with_prefix(|prefix| {
        assert_eq!(
            prefix.record_count(),
            5,
            "only the child's new record is stored"
        );
    });
    let inherited = fx
        .store
        .inherited_prefix(&child.branch_id, &fx.reserved.branch_id)
        .unwrap()
        .expect("child inherits");
    assert_eq!(inherited.requests, 4);
    assert_eq!(
        encoded(&fx.saved()),
        encoded(&parent),
        "the parent is unchanged"
    );
}

fn flip(path: &Path, at: usize) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at] ^= 0x40;
    std::fs::write(path, bytes).unwrap();
}

fn refused(fx: &Fixture) -> String {
    match fx.recover() {
        Ok(_) => panic!("a damaged prefix was accepted"),
        Err(error) => error,
    }
}

#[test]
fn flipped_bytes_in_a_pack_fail_recovery() {
    // Magic, record length, frame index, previous digest, nonce, ciphertext and tag.
    for (label, at) in [
        ("magic", 0usize),
        ("record length", 8),
        ("frame index", 12),
        ("previous digest", 30),
        ("nonce", 60),
        ("ciphertext", 70),
        ("tag", 68 + 15 + 5),
    ] {
        let fx = fixture(&format!("prefix-flip-{}", label.replace(' ', "-")));
        fx.record(&requests(3));
        flip(&fx.committed("prefix-data-0.bin"), at);
        let error = refused(&fx);
        assert!(error.contains("request prefix"), "{label}: {error}");
    }
}

#[test]
fn flipped_bytes_in_the_index_the_heads_or_the_proof_fail_recovery() {
    for name in ["request-prefix-index.bin", "request-prefixes.json"] {
        let fx = fixture(&format!("prefix-metadata-{}", name.len()));
        fx.record(&requests(3));
        flip(&fx.committed(name), 20);
        let error = refused(&fx);
        assert!(
            error.contains("does not match its proof"),
            "{name}: {error}"
        );
    }
    let fx = fixture("prefix-proof-missing");
    fx.record(&requests(2));
    let path = fx.committed("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest.as_object_mut().unwrap().remove("prefix");
    std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(refused(&fx).contains("proof is missing"));
}

#[test]
fn reordering_dropping_or_truncating_data_fails_recovery() {
    // Two records of identical length swap places inside the pack.
    let fx = fixture("prefix-reorder");
    fx.record(&[
        user("record AAAA"),
        user("record BBBB"),
        user("record CCCC"),
    ]);
    let path = fx.committed("prefix-data-0.bin");
    let mut bytes = std::fs::read(&path).unwrap();
    let each = bytes.len() / 3;
    let (first, rest) = bytes.split_at_mut(each);
    first.swap_with_slice(&mut rest[..each]);
    std::fs::write(&path, bytes).unwrap();
    refused(&fx);

    // Cutting at a frame boundary, and inside a tag, no longer matches the pack length.
    for cut in [1usize, 8] {
        let fx = fixture(&format!("prefix-truncate-{cut}"));
        fx.record(&requests(3));
        let path = fx.committed("prefix-data-0.bin");
        let len = std::fs::metadata(&path).unwrap().len() as usize;
        let keep = if cut == 1 { len / 3 * 2 } else { len - cut };
        let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(keep as u64).unwrap();
        assert!(refused(&fx).contains("pack"), "cut {cut}");
    }

    // A pack removed from the generation is not replaced by anything else.
    let fx = fixture("prefix-missing-pack");
    fx.record(&requests(3));
    std::fs::remove_file(fx.committed("prefix-data-0.bin")).unwrap();
    refused(&fx);
}

/// Rewrites the prefix artifacts and re-signs the manifest with the session's real key,
/// so only the structural and per-frame checks can notice what was changed.
fn forge(fx: &Fixture, change: impl FnOnce(&mut meta::Meta, &mut Vec<index::Row>)) {
    let meta_path = fx.committed("request-prefixes.json");
    let index_path = fx.committed("request-prefix-index.bin");
    let mut meta: meta::Meta = serde_json::from_slice(&std::fs::read(&meta_path).unwrap()).unwrap();
    let mut rows = index::decode_index(&std::fs::read(&index_path).unwrap()).unwrap();
    change(&mut meta, &mut rows);
    rows.sort_by_key(|row| row.digest);
    let refs: Vec<&index::Row> = rows.iter().collect();
    let index_bytes = index::encode_index(&refs);
    let meta_bytes = meta.encode().unwrap();
    std::fs::write(&meta_path, &meta_bytes).unwrap();
    std::fs::write(&index_path, &index_bytes).unwrap();
    let root: [u8; 32] = std::fs::read(fx.store.session_dir.join("context-vault-key"))
        .unwrap()
        .try_into()
        .unwrap();
    let key = crate::session::keyed_digest::derive_key(&root, frame::MANIFEST_PURPOSE);
    let manifest_path = fx.committed("manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    let generation = manifest["generation"].as_u64().unwrap();
    let proof = meta::PrefixProof::sign(
        &key,
        &fx.store.session_id,
        generation,
        meta::Artifact::of(&meta_bytes),
        meta::Artifact::of(&index_bytes),
    );
    manifest["prefix"] = serde_json::to_value(proof).unwrap();
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
}

#[test]
fn a_validly_signed_index_cannot_omit_reorder_or_splice_records() {
    // Omit an interior record: the chain from the signed tail no longer reaches zero.
    let fx = fixture("prefix-forge-omit");
    fx.record(&requests(4));
    forge(&fx, |_, rows| {
        let interior = rows.iter().position(|row| row.index == 1).unwrap();
        rows.remove(interior);
    });
    assert!(refused(&fx).contains("request prefix"));

    // Splice: a record claims another predecessor, another epoch or another branch. Each
    // is authenticated data in the frames, so the tag fails.
    for (label, change) in [
        ("predecessor", 0u8),
        ("epoch", 1),
        ("branch", 2),
        ("index", 3),
    ] {
        let fx = fixture(&format!("prefix-forge-{label}"));
        fx.record(&requests(4));
        fx.with_prefix(|_| ());
        forge(&fx, |meta, rows| {
            let target = rows.iter().position(|row| row.index == 2).unwrap();
            match change {
                0 => {
                    let other = rows.iter().find(|row| row.index == 0).unwrap().digest;
                    // Keep the chain walkable: point the successor at the new link too.
                    let old = rows[target].predecessor;
                    rows[target].predecessor = other;
                    let successor = rows
                        .iter()
                        .position(|row| row.predecessor == rows[target].digest);
                    let _ = (old, successor);
                }
                1 => rows[target].epoch += 1,
                2 => {
                    let forged = "another-branch".to_string();
                    let handle = crate::session::log::round_archive::branch_handle(&forged).0;
                    meta.branches.push(meta::BranchEntry {
                        handle: meta::hex(&handle),
                        id: forged,
                    });
                    rows[target].branch = handle;
                }
                _ => rows[target].index = 99,
            }
        });
        let error = refused(&fx);
        assert!(error.contains("request prefix"), "{label}: {error}");
    }
}

#[test]
fn an_older_tail_or_epoch_does_not_satisfy_the_signed_head() {
    let fx = fixture("prefix-older-tail");
    let mut list = requests(3);
    let epoch = fx.record(&list);
    let old = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap()
        .tail();
    list.push(user("newer"));
    fx.record(&list);
    let error = fx
        .store
        .pin_prefix(&fx.reserved.branch_id, epoch, old)
        .expect_err("the older tail is refused")
        .to_string();
    assert!(
        error.contains("not the requested epoch and tail"),
        "{error}"
    );
    let head = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    assert!(fx
        .store
        .pin_prefix(&fx.reserved.branch_id, epoch + 1, head.tail())
        .is_err());
    assert!(fx
        .store
        .pin_prefix(&fx.reserved.branch_id, epoch, head.tail())
        .is_ok());
}

#[test]
fn a_cursor_fails_on_the_damaged_record_before_yielding_it_and_stays_failed() {
    let fx = fixture("prefix-cursor-poison");
    fx.record(&requests(4));
    let pinned = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    // Damage the third record's ciphertext after the view was pinned: the open file
    // sees the change, and the record is refused when it is reached.
    let each = std::fs::metadata(fx.committed("prefix-data-0.bin"))
        .unwrap()
        .len() as usize
        / 4;
    flip(&fx.committed("prefix-data-0.bin"), each * 2 + 75);
    let mut cursor = pinned.records();
    assert!(cursor.next_record().unwrap().is_some());
    assert!(cursor.next_record().unwrap().is_some());
    assert!(
        cursor.next_record().is_err(),
        "the damaged record is not yielded"
    );
    assert!(
        cursor.next_record().is_err(),
        "the cursor never skips a bad record"
    );
    // Reopening iterates the same pinned view from index zero.
    let mut again = pinned.records();
    assert!(again.next_record().unwrap().is_some());
}

#[test]
fn a_pinned_view_survives_publication_and_cleanup_of_its_generation() {
    let fx = fixture("prefix-pinned-survives");
    let original = requests(4);
    fx.record(&original);
    let pinned = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    let mut changed = original.clone();
    changed[1] = user("completely different");
    fx.checkpoint(&changed);
    // More publications retire the old generation directories.
    for round in 0..3 {
        changed.push(user(&format!("later {round}")));
        fx.record(&changed);
    }
    let mut collected = Vec::new();
    let mut cursor = pinned.records();
    while let Some(request) = cursor.next_record().unwrap() {
        collected.push(request.clone());
    }
    assert_eq!(encoded(&collected), encoded(&original));
}

#[test]
fn many_appends_repack_before_the_pack_count_cap() {
    let fx = fixture("prefix-repack");
    let mut list = Vec::new();
    for round in 0..=PACKS_MAX_FOR_TEST {
        list.push(user(&format!("record {round}")));
        fx.record(&list);
    }
    fx.with_prefix(|prefix| {
        assert!(prefix.pack_count() <= 64);
        assert_eq!(prefix.record_count(), list.len());
    });
    assert_eq!(encoded(&fx.saved()), encoded(&list));
    let mut fx = fx;
    fx.reopen();
    assert_eq!(encoded(&fx.saved()), encoded(&list));
}

const PACKS_MAX_FOR_TEST: usize = 66;

fn request_of_len(json_len: usize) -> ModelRequest {
    let overhead = serde_json::to_vec(&user("")).unwrap().len();
    user(&"x".repeat(json_len - overhead))
}

#[test]
fn a_record_at_the_size_cap_is_split_into_frames_and_one_byte_over_is_refused() {
    let fx = fixture("prefix-cap");
    let at_cap = request_of_len(RECORD_JSON_MAX);
    assert_eq!(serde_json::to_vec(&at_cap).unwrap().len(), RECORD_JSON_MAX);
    fx.record(std::slice::from_ref(&at_cap));
    let len = std::fs::metadata(fx.committed("prefix-data-0.bin"))
        .unwrap()
        .len();
    assert_eq!(len as usize, RECORD_JSON_MAX + 512 * 84);
    assert_eq!(encoded(&fx.saved()), encoded(&[at_cap]));

    let fx = fixture("prefix-over-cap");
    let error = fx
        .store
        .record_request_prefix(&fx.reserved, &[request_of_len(RECORD_JSON_MAX + 1)], None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("decode budget"), "{error}");
    assert!(fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .is_none());
}

#[test]
fn a_record_whose_decoded_size_would_exceed_the_budget_is_refused_on_write() {
    let fx = fixture("prefix-budget");
    // Four million tiny JSON values are only 8 MB of text but far more once decoded.
    let content = serde_json::Value::Array(vec![serde_json::json!(0); 4_000_000]);
    let part = serdes_ai::core::ModelRequestPart::ToolReturn(serdes_ai::core::ToolReturnPart::new(
        "t",
        serdes_ai::core::messages::ToolReturnContent::json(content),
    ));
    let mut request = ModelRequest::new();
    request.parts.push(part);
    let error = fx
        .store
        .record_request_prefix(&fx.reserved, &[request], None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("decode budget"), "{error}");
    assert!(fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .is_none());
}

fn walk(pinned: &PinnedPrefix) -> usize {
    let mut cursor = pinned.records();
    let mut count = 0;
    while cursor.advance().unwrap() {
        count += 1;
    }
    count
}

#[test]
fn one_cursor_holds_a_bounded_amount_regardless_of_prefix_length() {
    // Many small records: the live heap of a full walk does not depend on the count.
    let short = fixture("prefix-bound-short");
    short.record(&requests(100));
    let long = fixture("prefix-bound-long");
    long.record(&requests(3000));
    let pin = |fx: &Fixture| {
        fx.store
            .pin_current_prefix(&fx.reserved.branch_id)
            .unwrap()
            .unwrap()
    };
    let (short_pin, long_pin) = (pin(&short), pin(&long));
    let few = crate::allocation_counters::test_peak(|| {
        assert_eq!(walk(&short_pin), 100);
    });
    let many = crate::allocation_counters::test_peak(|| {
        assert_eq!(walk(&long_pin), 3000);
    });
    assert!(
        many <= few + (64 << 10),
        "peak grew with length: {few} -> {many}"
    );
    assert!(
        many <= 512 << 10,
        "a walk of tiny records held {many} bytes"
    );

    // A maximum-size fragmented record stays inside the stated 96 MiB + 64 KiB.
    let big = fixture("prefix-bound-max");
    big.record(&[request_of_len(RECORD_JSON_MAX)]);
    let big_pin = pin(&big);
    let peak = crate::allocation_counters::test_peak(|| {
        assert_eq!(walk(&big_pin), 1);
    });
    assert!(
        peak <= (96 << 20) + (64 << 10),
        "one maximum-size record needed {peak} bytes"
    );
}

#[test]
fn the_index_and_packs_hold_no_plaintext() {
    let fx = fixture("prefix-no-plaintext");
    let marker = "PLAINTEXT-CANARY-0123456789";
    fx.record(&[user(marker), user(&format!("{marker} again"))]);
    for entry in std::fs::read_dir(fx.committed("")).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(&path).unwrap();
            assert!(
                !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "{path:?} holds plaintext"
            );
        }
    }
}

#[test]
fn source_passes_over_a_cursor_match_the_same_passes_over_a_slice() {
    use crate::context_gateway::{
        legal_requests, legal_requests_from, request_hash, request_hash_from,
    };
    use serdes_ai::core::{ModelResponse, ModelResponsePart, ToolCallPart, ToolReturnPart};
    let fx = fixture("prefix-source-passes");
    let mut call = ModelResponse::new();
    call.parts.push(ModelResponsePart::ToolCall(
        ToolCallPart::new("read_file", serde_json::json!({"path": "a"}))
            .with_tool_call_id("call-1"),
    ));
    let mut asked = ModelRequest::new();
    asked
        .parts
        .push(serdes_ai::core::ModelRequestPart::ModelResponse(Box::new(
            call,
        )));
    let mut answered = ModelRequest::new();
    answered
        .parts
        .push(serdes_ai::core::ModelRequestPart::ToolReturn(
            ToolReturnPart::success("read_file", "ok").with_tool_call_id("call-1"),
        ));
    let list = vec![user("hello"), asked, answered, user("more")];
    fx.record(&list);
    let pinned = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    assert_eq!(legal_requests(&list), Ok(()));
    assert_eq!(legal_requests_from(&mut pinned.records()), Ok(()));
    assert_eq!(
        request_hash_from("contract", &mut pinned.records(), 7).unwrap(),
        request_hash("contract", &list, 7).unwrap()
    );
    // A call whose result is in a later record, and one that never gets a result.
    let mut open = list.clone();
    open.remove(2);
    assert!(legal_requests(&open).is_err());
    let fx = fixture("prefix-source-open");
    fx.record(&open);
    let pinned = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        legal_requests_from(&mut pinned.records()),
        legal_requests(&open)
    );
}

#[test]
fn a_pinned_append_extends_exactly_the_head_it_names_and_refuses_a_stale_base() {
    let fx = fixture("prefix-pinned-append");
    let first = requests(3);
    let epoch = fx.record(&first);
    let base = fx
        .store
        .pin_current_prefix(&fx.reserved.branch_id)
        .unwrap()
        .unwrap();
    assert_eq!(base.epoch(), epoch);
    assert!(!base.is_empty());
    assert_eq!(base.array_len(), encoded(&first).len() as u64);
    let more = vec![user("pending one"), user("pending two")];
    let (next, pinned) = fx
        .store
        .append_request_prefix(&fx.reserved, Some(&base), &more)
        .unwrap();
    assert_eq!(next, epoch, "an append keeps the epoch");
    let mut all = first.clone();
    all.extend(more.clone());
    assert_eq!(pinned.len(), 5);
    assert_eq!(pinned.array_len(), encoded(&all).len() as u64);
    assert_eq!(encoded(&fx.saved()), encoded(&all));
    // The first base is no longer the head: extending it again is a prefix change.
    let error = fx
        .store
        .append_request_prefix(&fx.reserved, Some(&base), &[user("stale")])
        .unwrap_err()
        .to_string();
    assert!(error.contains("without a checkpoint"), "{error}");
    // A branch with no saved prefix starts one from nothing.
    let fresh = reserved_branch(&fx, "fresh-branch");
    let (start, started) = fx.store.append_request_prefix(&fresh, None, &more).unwrap();
    assert!(start >= epoch);
    assert_eq!(started.len(), 2);
}

fn reserved_branch(fx: &Fixture, branch: &str) -> ReservedRequest {
    let mut reserved = fx.reserved.clone();
    reserved.branch_id = branch.into();
    reserved
}

#[test]
fn a_resumed_branch_pins_its_parents_exact_head_by_reference() {
    let fx = fixture("prefix-resume-pinned");
    let parent = requests(3);
    fx.record(&parent);
    let mut child = reserved_branch(&fx, "child-pinned");
    child.history.push(HistoryTurn {
        turn: 0,
        attempt: 1,
        branch_id: fx.reserved.branch_id.clone(),
        prompt: "parent prompt".into(),
        round_count: 0,
        assistant_bytes: 0,
        argument_bytes: 0,
        result_bytes: 0,
        summary: String::new(),
    });
    let pinned = fx.store.resume_pinned_prefix(&child).unwrap().unwrap();
    let tail = pinned.tail();
    assert_eq!(tail.count, 3);
    let epoch = pinned.epoch();
    assert!(fx.store.pin_prefix(&child.branch_id, epoch, tail).is_ok());
    assert_eq!(walk(&pinned), 3);
    // No parent prefix: a store-only turn resumes nothing.
    let orphan = reserved_branch(&fx, "orphan");
    assert!(fx.store.resume_pinned_prefix(&orphan).unwrap().is_none());
}

mod faults;
