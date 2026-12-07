//! Unchanged vault slots and the sanitized spine are linked between publications.

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn committed(store: &SessionStore, name: &str) -> std::path::PathBuf {
    store
        .session_dir
        .join("context")
        .join(context_persist::CONTEXT_COMMITTED_DIR)
        .join(name)
}

fn slot_path(store: &SessionStore, handle: &str) -> std::path::PathBuf {
    committed(store, "vault").join(crate::context_store::vault::slot_file_name(handle))
}

fn inode(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).unwrap().ino()
}

fn prepared_store(
    id: &str,
) -> (
    tempfile::TempDir,
    SessionStore,
    context_persist::ContextState,
) {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse(id).unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    store.locked(|| store.read().map(|_| ())).unwrap();
    let state = context_recover::recover_context_state(&store).unwrap();
    (root, store, state)
}

#[test]
fn changed_vault_slots_are_written_and_unchanged_slots_are_linked() {
    let (_root, store, mut state) = prepared_store("publish-links");
    let first = state.store.vault_put(b"first prefix", "probe").unwrap();
    let erased = state.store.vault_put(b"to erase", "probe").unwrap();
    state.store.sanitized_append(b"first spine record").unwrap();

    context_publish::persist_context(&store, &mut state).unwrap();
    let first_inode = inode(&slot_path(&store, &first));
    let erased_path = slot_path(&store, &erased);
    let spine_first = inode(&committed(&store, "sanitized"));

    let second = state.store.vault_put(b"second prefix", "probe").unwrap();
    state.store.vault_erase(&erased).unwrap();
    let mark = std::fs::read(store.session_dir.join(MARK)).unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    assert_eq!(std::fs::read(store.session_dir.join(MARK)).unwrap(), mark);

    assert_eq!(
        inode(&slot_path(&store, &first)),
        first_inode,
        "unchanged slot file remains hard-linked"
    );
    assert_ne!(
        inode(&slot_path(&store, &second)),
        first_inode,
        "new slot has its own file"
    );
    assert!(
        !erased_path.exists(),
        "erased slot file is omitted from the new generation"
    );
    assert_eq!(
        inode(&committed(&store, "sanitized")),
        spine_first,
        "unchanged spine stays linked"
    );

    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.store.vault_get(&first).unwrap(), b"first prefix");
    assert_eq!(
        recovered.store.vault_get(&second).unwrap(),
        b"second prefix"
    );
    assert!(recovered.store.vault_get(&erased).is_err());
    let manifest: crate::context_store::vault::VaultManifest =
        serde_json::from_slice(&std::fs::read(committed(&store, "vault-manifest.json")).unwrap())
            .unwrap();
    assert!(
        manifest
            .slots
            .iter()
            .find(|item| item.handle == erased)
            .unwrap()
            .erased
    );
    assert_eq!(manifest.next, 3, "the slot counter survives recovery");
    assert_eq!(recovered.published.get(), None, "recovery starts unmarked");
}

#[test]
fn alternating_live_siblings_never_mix_prefix_metadata_and_vault_slots() {
    let (root, store, mut parent) = prepared_store("alternating-live-siblings");
    context_publish::persist_context(&store, &mut parent).unwrap();
    let id = SessionId::parse(&store.session_id).unwrap();
    let store_b = SessionStore::load_at(&id, root.path()).unwrap();

    let mut a = context_recover::recover_context_state(&store).unwrap();
    let mut b = context_recover::recover_context_state(&store_b).unwrap();
    let a_handle = a.store.vault_put(b"A prefix", "request-prefix").unwrap();
    let b_handle = b.store.vault_put(b"B prefix", "request-prefix").unwrap();
    assert_eq!(
        a_handle, b_handle,
        "sibling contexts allocate the same slot"
    );

    context_publish::persist_context(&store, &mut a).unwrap();
    context_publish::persist_context(&store_b, &mut b).unwrap();
    context_publish::persist_context(&store, &mut a).unwrap();

    let cold = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(cold.store.vault_get(&a_handle).unwrap(), b"A prefix");
}

#[test]
fn recovered_process_writes_each_live_slot_before_linking_it() {
    let (_root, store, mut state) = prepared_store("publish-links-restart");
    let handle = state.store.vault_put(b"retained", "probe").unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let first_inode = inode(&slot_path(&store, &handle));

    let mut recovered = context_recover::recover_context_state(&store).unwrap();
    context_publish::persist_context(&store, &mut recovered).unwrap();
    assert_ne!(
        inode(&slot_path(&store, &handle)),
        first_inode,
        "recovery has no committed-slot marks and writes a fresh slot file"
    );
    assert_eq!(recovered.store.vault_get(&handle).unwrap(), b"retained");
}

#[test]
fn missing_or_truncated_vault_slot_fails_recovery() {
    for truncated in [false, true] {
        let (_root, store, mut state) = prepared_store(if truncated {
            "truncated-slot"
        } else {
            "missing-slot"
        });
        let handle = state.store.vault_put(b"payload", "probe").unwrap();
        context_publish::persist_context(&store, &mut state).unwrap();
        let path = slot_path(&store, &handle);
        if truncated {
            std::fs::write(path, [0u8; 12]).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
        let error = context_recover::recover_context_state(&store)
            .err()
            .expect("corrupt slot is refused");
        let expected = if truncated {
            "context vault corrupt: slot "
        } else {
            "context vault unreadable: slot "
        };
        assert!(
            error.contains(expected),
            "typed vault slot corruption: {error}"
        );
    }
}

#[test]
fn invalid_vault_manifest_handle_fails_recovery() {
    let (_root, store, mut state) = prepared_store("invalid-slot-handle");
    let handle = state.store.vault_put(b"payload", "probe").unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let path = committed(&store, "vault-manifest.json");
    let mut manifest: crate::context_store::vault::VaultManifest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest.slots[0].handle = "vault-../0".to_string();
    std::fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = context_recover::recover_context_state(&store)
        .err()
        .expect("invalid manifest handle is refused");
    assert!(
        error.contains("invalid handle"),
        "invalid manifest handle is typed corruption: {error}"
    );
    assert!(slot_path(&store, &handle).exists());
}

#[test]
fn context_publication_never_accepts_a_generation_its_reader_refuses() {
    let (_root, store, mut state) = prepared_store("context-publication-reader-bounds");
    let retained = state.store.vault_put(b"prior generation", "probe").unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();

    let extra = state.store.vault_put(b"next generation", "probe").unwrap();
    let mut count_limits = context_publish::TestPublicationLimits::reader();
    count_limits.live_slots = 1;
    let error =
        context_publish::persist_context_with_limits_for_test(&store, &mut state, count_limits)
            .expect_err("live count over the reader limit is refused");
    assert_eq!(
        error,
        context_publish::ContextPublishError::SlotCountLimit {
            artifact: "vault-manifest.json".to_string(),
            limit: 1,
        }
    );
    assert!(!store.session_dir.join("context/.stage").exists());
    let reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(
        reopened.store.vault_get(&retained).unwrap(),
        b"prior generation"
    );
    assert!(reopened.store.vault_get(&extra).is_err());

    let oversized = state.store.vault_put(&[b'x'; 64], "probe").unwrap();
    let slot_len = state.store.vault_slot_file(&oversized).unwrap().len();
    let mut slot_limits = context_publish::TestPublicationLimits::reader();
    slot_limits.slot = slot_len - 1;
    let error =
        context_publish::persist_context_with_limits_for_test(&store, &mut state, slot_limits)
            .expect_err("a slot larger than its read bound is refused");
    let exceeded_slot_limit = match error {
        context_publish::ContextPublishError::ArtifactLimit {
            ref artifact,
            limit,
        } => artifact.starts_with("vault/") && limit == slot_len - 1,
        _ => false,
    };
    assert!(exceeded_slot_limit);
    assert!(!store.session_dir.join("context/.stage").exists());
    let reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(
        reopened.store.vault_get(&retained).unwrap(),
        b"prior generation"
    );
    assert!(reopened.store.vault_get(&extra).is_err());
    assert!(reopened.store.vault_get(&oversized).is_err());

    check_exact_publication_bounds();

    let (_tombstone_root, tombstone_store, mut tombstones) =
        prepared_store("context-publication-tombstones");
    for _ in 0..100_001 {
        let handle = tombstones.store.vault_put(b"x", "probe").unwrap();
        tombstones.store.vault_erase(&handle).unwrap();
    }
    context_publish::persist_context(&tombstone_store, &mut tombstones).unwrap();
    let reopened = context_recover::recover_context_state(&tombstone_store)
        .expect("short tombstones are bounded by manifest bytes, not the live-slot count");
    let manifest = reopened.store.vault_manifest();
    assert_eq!(manifest.slots.len(), 100_001);
    assert!(manifest.slots.iter().all(|slot| slot.erased));
}

fn check_exact_publication_bounds() {
    let (_exact_root, exact_store, mut exact_state) =
        prepared_store("context-publication-exact-bounds");
    exact_state
        .store
        .sanitized_append(b"at each configured artifact boundary")
        .unwrap();
    let exact_handle = exact_state.store.vault_put(b"exact", "probe").unwrap();
    context_publish::persist_context(&exact_store, &mut exact_state).unwrap();
    let committed = exact_store
        .session_dir
        .join("context")
        .join(context_persist::CONTEXT_COMMITTED_DIR);
    let mut exact_limits = context_publish::TestPublicationLimits::reader();
    exact_limits.spine = std::fs::metadata(committed.join("sanitized"))
        .unwrap()
        .len() as usize;
    exact_limits.live_slots = 1;
    exact_limits.slot = std::fs::metadata(slot_path(&exact_store, &exact_handle))
        .unwrap()
        .len() as usize;
    exact_limits.vault_manifest = std::fs::metadata(committed.join("vault-manifest.json"))
        .unwrap()
        .len() as usize;
    exact_limits.manifest = std::fs::metadata(committed.join("manifest.json"))
        .unwrap()
        .len() as usize;
    exact_limits.events = std::fs::metadata(committed.join("events.log"))
        .unwrap()
        .len() as usize;
    exact_limits.checkpoints = std::fs::metadata(committed.join("checkpoints"))
        .unwrap()
        .len() as usize;
    exact_limits.epochs = std::fs::metadata(committed.join("epochs.json"))
        .unwrap()
        .len()
        .max(
            std::fs::metadata(committed.join("request-prefixes.json"))
                .unwrap()
                .len(),
        ) as usize;
    exact_limits.kernel_chain = std::fs::metadata(committed.join("kernel-chain"))
        .unwrap()
        .len() as usize;
    context_publish::persist_context_with_limits_for_test(
        &exact_store,
        &mut exact_state,
        exact_limits,
    )
    .expect("artifacts exactly at their read bounds are accepted");
    let reopened = context_recover::recover_context_state(&exact_store).unwrap();
    assert_eq!(reopened.store.vault_get(&exact_handle).unwrap(), b"exact");
    let spine = b"at each configured artifact boundary";
    assert_eq!(
        reopened
            .store
            .read_page(0..spine.len() as u64, usize::MAX)
            .unwrap()
            .bytes,
        spine
    );
}

#[test]
fn oversized_vault_slot_is_refused_at_the_real_reader_limit() {
    // A slot file is nonce (12) + ciphertext (plaintext + 16-byte tag). One byte
    // over the reader's slot limit must be refused before it is committed.
    let (_root, store, mut state) = prepared_store("oversized-slot");
    let kept = state.store.vault_put(b"kept evidence", "probe").unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let plaintext = context_persist::VAULT_SLOT_RELOAD_MAX - 28 + 1;
    state
        .store
        .vault_put(&vec![b'x'; plaintext], "probe")
        .unwrap();
    assert!(
        context_publish::persist_context(&store, &mut state).is_err(),
        "a slot the reader refuses must not be published"
    );
    assert!(!store.session_dir.join("context/.stage").exists());
    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.store.vault_get(&kept).unwrap(), b"kept evidence");
    assert_eq!(recovered.store.vault_live_slots(), 1);
}

const MARK: &str = "context-nonce-high-water";
const CRASH_TEST: &str =
    "session::tests::publish_links::crashed_and_abandoned_seals_never_reissue_nonces";

fn crash_writer(root: &std::path::Path) {
    let id = SessionId::parse("crash-nonces").unwrap();
    let store = SessionStore::load_at(&id, root).unwrap();
    let mut state = context_recover::recover_context_state(&store).unwrap();
    state.store.vault_put(b"crashed", "probe").unwrap();
    state
        .store
        .sanitized_append(b"uncommitted crash spine")
        .unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    panic!("crash writer published its stage");
}

fn kill_staged_writer(root: &std::path::Path) {
    use std::io::Read as _;
    use std::os::fd::AsRawFd as _;
    let socket = root.join("crash.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", CRASH_TEST])
        .env("LLXPRT_TEST_CONTEXT_CRASH_SOCKET", &socket)
        .env("LLXPRT_TEST_CONTEXT_CRASH_ROOT", root)
        .spawn()
        .unwrap();
    let mut ready = libc::pollfd {
        fd: listener.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let stage_ready = unsafe { libc::poll(&mut ready, 1, 10_000) } == 1;
    if stage_ready {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let mut signal = [0];
        peer.read_exact(&mut signal).unwrap();
        assert_eq!(signal, *b"!");
        child.kill().unwrap();
        assert!(!child.wait().unwrap().success());
    } else {
        let _ = child.kill();
        let status = child.wait().unwrap();
        panic!("writer did not reach its staged ciphertext: {status}");
    }
}

#[test]
fn crashed_and_abandoned_seals_never_reissue_nonces() {
    if let Some(root) = std::env::var_os("LLXPRT_TEST_CONTEXT_CRASH_ROOT") {
        crash_writer(std::path::Path::new(&root));
        return;
    }
    let (root, store, mut state) = prepared_store("crash-nonces");
    let kept = state.store.vault_put(b"retained", "probe").unwrap();
    let (_, kept_spine) = state
        .store
        .sanitized_append(b"retained crash spine")
        .unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let key = store.session_dir.join("context-vault-key");
    let before = std::fs::read(&key).unwrap();
    drop(state);
    kill_staged_writer(root.path());
    let context = store.session_dir.join("context");
    let name = crate::context_store::vault::slot_file_name("vault-probe-1");
    let crashed = std::fs::read(context.join(".stage/vault").join(name)).unwrap();
    let staged_spine = std::fs::read(context.join(".stage/sanitized")).unwrap();
    assert!(!staged_spine
        .windows(b"uncommitted crash spine".len())
        .any(|bytes| bytes == b"uncommitted crash spine"));
    assert!(context.join(".prev").is_dir());
    assert!(!context.join("committed").exists());
    let mut state = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(state.store.vault_get(&kept).unwrap(), b"retained");
    assert_eq!(state.store.spine_ref().len(), kept_spine.end);
    assert_eq!(
        state.store.read_page(kept_spine, 128).unwrap().bytes,
        b"retained crash spine"
    );
    let abandoned = state.store.vault_put(b"abandoned", "probe").unwrap();
    let abandoned_bytes = state.store.vault_slot_file(&abandoned).unwrap();
    let mut limits = context_publish::TestPublicationLimits::reader();
    // Both slot bytes reach the staging path before the metadata limit refuses publication.
    limits.checkpoints = 0;
    assert!(
        context_publish::persist_context_with_limits_for_test(&store, &mut state, limits).is_err()
    );
    drop(state);
    let mut state = context_recover::recover_context_state(&store).unwrap();
    let next = state.store.vault_put(b"next", "probe").unwrap();
    assert_eq!(next, abandoned, "rollback reuses the slot handle");
    context_publish::persist_context(&store, &mut state).unwrap();
    let next_bytes = std::fs::read(slot_path(&store, &next)).unwrap();
    assert_eq!(std::fs::read(key).unwrap(), before);
    assert_ne!(
        crashed[4..12],
        abandoned_bytes[4..12],
        "crashed allocation counter was reissued"
    );
    assert_ne!(
        abandoned_bytes[..12],
        next_bytes[..12],
        "abandoned nonce was reissued"
    );
    assert_ne!(
        crashed[..12],
        next_bytes[..12],
        "crashed nonce was reissued"
    );
    let reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(reopened.store.vault_get(&next).unwrap(), b"next");
}

#[test]
fn read_paths_do_not_provision_or_reserve() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse("nonce-read-only").unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    assert!(SessionStore::read_transcript_at(&id, root.path()).is_err());
    assert!(!store.session_dir.join("context-vault-key").exists());
    store.snapshot().unwrap();
    let _ = context_recover::recover_context_state(&store);
    assert!(
        !store.session_dir.join("context-vault-key").exists(),
        "context read created a root secret"
    );
    assert!(!store.session_dir.join(MARK).exists());
    let _reserved = store
        .start_request(None, None, "hello", root.path())
        .unwrap();
    let mark = std::fs::read(store.session_dir.join(MARK)).unwrap();
    SessionStore::read_transcript_at(&id, root.path()).unwrap();
    context_recover::recover_context_state(&store).unwrap();
    assert_eq!(std::fs::read(store.session_dir.join(MARK)).unwrap(), mark);
}

#[test]
fn missing_nonce_mark_refuses_a_seal() {
    let (_root, store, mut state) = prepared_store("missing-nonce-mark");
    state.store.vault_put(b"already used", "probe").unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let mark = store.session_dir.join(MARK);
    std::fs::remove_file(&mark).unwrap();
    assert!(
        state.store.vault_put(b"must not seal", "probe").is_err(),
        "vault sealed with no nonce mark"
    );
    assert!(!mark.exists());
}

#[test]
fn reopened_spine_retains_no_historical_payload() {
    let (_root, store, mut state) = prepared_store("disk-spine-retention");
    state
        .store
        .sanitized_append(&vec![b'x'; 512 << 10])
        .unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(
        recovered.store.spine_ref().resident_payload_bytes(),
        0,
        "reopen retained historical spine payload"
    );
}

#[test]
fn reopened_spine_pages_only_covering_fragments_and_authenticates_them() {
    use std::os::unix::fs::FileExt as _;
    let (_root, store, mut state) = prepared_store("disk-spine-pages");
    let chunk = 64 << 10;
    let body: Vec<_> = (0..4 * chunk).map(|i| (i % 251) as u8).collect();
    state.store.sanitized_append(&body).unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let recovered = context_recover::recover_context_state(&store).unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(committed(&store, "sanitized"))
        .unwrap();
    let last_fragment = (3 * (chunk + 40 + 16) + 40) as u64;
    file.write_all_at(&[0; 8], last_fragment).unwrap();
    let requested = chunk as u64 - 3..chunk as u64 + 6;
    let page = recovered.store.read_page(requested.clone(), 7).unwrap();
    assert_eq!(page.bytes, &body[chunk - 3..chunk + 4]);
    let rest = page.remaining.unwrap();
    assert_eq!(rest, chunk as u64 + 4..requested.end);
    assert_eq!(
        recovered.store.read_page(rest, 10).unwrap().bytes,
        &body[chunk + 4..chunk + 6]
    );
    assert!(
        recovered
            .store
            .read_page((3 * chunk) as u64..(3 * chunk + 1) as u64, 1)
            .is_err(),
        "the requested fragment must be read and authenticated after recovery"
    );
}

#[test]
fn spine_reader_keeps_its_inode_across_divergent_publications() {
    let (_root, store, mut state) = prepared_store("disk-spine-rotation");
    context_publish::persist_context(&store, &mut state).unwrap();
    let mut a = context_recover::recover_context_state(&store).unwrap();
    let mut b = context_recover::recover_context_state(&store).unwrap();
    let (_, range) = a.store.sanitized_append(b"first").unwrap();
    context_publish::persist_context(&store, &mut a).unwrap();
    let reader = context_recover::recover_context_state(&store).unwrap();
    let old = inode(&committed(&store, "sanitized"));
    b.store.sanitized_append(b"other").unwrap();
    context_publish::persist_context(&store, &mut b).unwrap();
    assert_ne!(inode(&committed(&store, "sanitized")), old);
    assert_eq!(
        reader.store.read_page(range.clone(), 5).unwrap().bytes,
        b"first"
    );
    assert_eq!(b.store.read_page(range, 5).unwrap().bytes, b"other");
}

fn wrap_up(state: &mut context_persist::ContextState) {
    state.policy.wrap_up(1, u64::MAX, true);
}

#[test]
fn reopened_policy_retains_time_but_no_event_values() {
    let (_root, store, mut state) = prepared_store("disk-policy-retention");
    wrap_up(&mut state);
    context_publish::persist_context(&store, &mut state).unwrap();
    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.policy.logical_time(), 1);
    assert!(
        recovered.policy.events().is_empty(),
        "reopen retained historical policy events"
    );
}

#[test]
fn policy_recovery_refuses_malformed_and_over_bound_lines() {
    let (_root, store, mut state) = prepared_store("disk-policy-invalid");
    wrap_up(&mut state);
    context_publish::persist_context(&store, &mut state).unwrap();
    let path = committed(&store, "events.log");
    let valid = std::fs::read(&path).unwrap();
    let early = [b"invalid\n".as_slice(), &valid].concat();
    let late = [&valid, b"\n{".as_slice()].concat();
    let oversized = vec![b' '; context_persist::EVENTS_RELOAD_MAX + 1];
    for invalid in [early, late, oversized] {
        std::fs::write(&path, &invalid).unwrap();
        let error = context_recover::recover_context_state(&store)
            .err()
            .unwrap();
        assert!(error.contains("context policy event"), "{error}");
        assert_eq!(std::fs::read(&path).unwrap(), invalid);
    }
}

#[test]
fn policy_recovery_and_staged_retry_preserve_each_event_once() {
    let (_root, store, mut state) = prepared_store("disk-policy-retry");
    wrap_up(&mut state);
    let first = serde_json::to_string(&state.policy.events()[0]).unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let path = committed(&store, "events.log");
    let mut state = context_recover::recover_context_state(&store).unwrap();
    wrap_up(&mut state);
    let second = serde_json::to_string(state.policy.events().last().unwrap()).unwrap();
    let mut limits = context_publish::TestPublicationLimits::reader();
    limits.checkpoints = 0;
    assert!(
        context_publish::persist_context_with_limits_for_test(&store, &mut state, limits).is_err()
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), first);
    let mut state = context_recover::recover_context_state(&store).unwrap();
    wrap_up(&mut state);
    context_publish::persist_context(&store, &mut state).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}\n{second}")
    );
    wrap_up(&mut state);
    let third = serde_json::to_string(state.policy.events().last().unwrap()).unwrap();
    context_publish::persist_context(&store, &mut state).unwrap();
    let mut reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(reopened.policy.logical_time(), 3);
    context_publish::persist_context(&store, &mut reopened).unwrap();
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        format!("{first}\n{second}\n{third}")
    );
}

#[test]
fn staging_larger_histories_uses_bounded_heap_scratch() {
    let (_root, store, mut state) = prepared_store("disk-history-stage-scratch");
    state
        .store
        .sanitized_append(&vec![b'x'; 512 << 10])
        .unwrap();
    for _ in 0..2400 {
        wrap_up(&mut state);
    }
    context_publish::persist_context(&store, &mut state).unwrap();
    assert!(
        std::fs::metadata(committed(&store, "events.log"))
            .unwrap()
            .len()
            > 256 << 10
    );
    let mut state = context_recover::recover_context_state(&store).unwrap();
    state.store.sanitized_append(b"pending spine").unwrap();
    wrap_up(&mut state);
    let peak = crate::allocation_counters::test_peak(|| {
        context_publish::persist_context(&store, &mut state).unwrap();
    });
    assert!(
        peak <= 128 << 10,
        "publishing used {peak} bytes of live heap scratch"
    );
}
