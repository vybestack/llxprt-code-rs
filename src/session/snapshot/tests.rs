use super::*;

fn open(path: &std::path::Path) -> openat::Dir {
    openat::Dir::open(path).expect("open test session directory")
}

fn reservation_event(prompt: &str) -> log::Event {
    log::Event::BranchReserved {
        cwd: Some("/workspace".into()),
        cwd_dev: 1,
        cwd_ino: 1,
        branch: Box::new(BranchRecord {
            telemetry: None,
            branch_id: "b1".into(),
            turn: 1,
            attempt: 1,
            parent_branch: None,
            parent_turn: 0,
            parent_attempt: 0,
            prompt: prompt.into(),
            digest: crate::limits::prompt_digest(prompt),
            lifecycle: Lifecycle::Pending,
            round_count: 0,
            tool_entry_count: 0,
            assistant_bytes: 0,
            argument_bytes: 0,
            result_bytes: 0,
            final_round_has_calls: false,
            final_round_assistant_digest: [0; 32],
            stream_retries: Vec::new(),
            summary: String::new(),
            error: String::new(),
            owner: "owner".into(),
            reserved_at: 1,
            lease_expiry: 2,
        }),
        next_branch_seq: 1,
    }
}

#[test]
fn missing_frontier_is_not_inferred_from_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    load_state(&dir, "missing-frontier").unwrap();
    let manifest = read_manifest(&dir).unwrap().unwrap();
    let snapshot_path = root.path().join(&manifest.current.snapshot);
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot_path).unwrap()).unwrap();
    snapshot.as_object_mut().unwrap().remove("sidecar_frontier");
    let bytes = serde_json::to_vec(&snapshot).unwrap();
    std::fs::write(&snapshot_path, &bytes).unwrap();
    let mut updated_manifest = manifest;
    updated_manifest.current.snapshot_digest = log::full_digest(&bytes);
    publish_manifest(&dir, &updated_manifest).unwrap();

    assert!(matches!(
        load_state(&dir, "missing-frontier"),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn flat_session_without_manifest_is_rejected() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());

    let flat = serde_json::to_vec(&SessionState::empty("flat")).unwrap();
    std::fs::write(root.path().join("session.json"), &flat).unwrap();
    assert!(matches!(
        load_state(&dir, "flat"),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn oversize_current_segment_recovers_retained_previous_set() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    crate::session::nonce_reservation::initialize(&dir).unwrap();
    let base = SessionState::empty("fallback");
    let first = initial_manifest(
        &dir,
        &base,
        &crate::session::records::SidecarFrontier::empty(&base),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut loaded = load_set(&dir, &first, &first.current, true).unwrap();
    loaded = append(&dir, loaded, vec![reservation_event("committed")]).unwrap();
    compact(&dir, &mut loaded).unwrap();

    let current_segment = root.path().join(&loaded.manifest.current.segment);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&current_segment)
        .unwrap()
        .set_len(log::max_replay_bytes() + 1)
        .unwrap();

    let recovered = load_state(&dir, "fallback").unwrap();
    assert_eq!(recovered.materialize(&dir).unwrap().0.branches.len(), 1);
    assert_eq!(
        recovered.materialize(&dir).unwrap().0.branches[0].prompt,
        "committed"
    );
}

#[test]
fn compaction_error_is_returned_after_committed_append() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    let state = SessionState::empty("compact-error");
    let manifest = initial_manifest(
        &dir,
        &state,
        &crate::session::records::SidecarFrontier::empty(&state),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut loaded = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    loaded.cursor.events = log::EVENT_THRESHOLD - 1;

    std::fs::create_dir(root.path().join("snapshot-1-1.json")).unwrap();
    let result = append(&dir, loaded, vec![reservation_event("committed")]);

    assert!(matches!(result, Err(StoreError::CommittedMaintenance(_))));
    std::fs::remove_dir(root.path().join("snapshot-1-1.json")).unwrap();
    let reopened = load_state(&dir, "compact-error").unwrap();
    assert_eq!(reopened.materialize(&dir).unwrap().0.branches.len(), 1);
}

#[test]
fn reclaim_event_replaces_prompt_and_digest() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    let loaded = load_state(&dir, "reclaim-prompt").unwrap();
    let mut loaded = append(&dir, loaded, vec![reservation_event("old prompt")]).unwrap();
    loaded = append(
        &dir,
        loaded,
        vec![log::Event::BranchReclaimed {
            branch_id: "b1".into(),
            prompt: "different prompt".into(),
            owner: "new-owner".into(),
            reserved_at: 2,
            lease_expiry: 3,
        }],
    )
    .unwrap();

    let branch = &loaded.materialize(&dir).unwrap().0.branches[0];
    assert_eq!(branch.prompt, "different prompt");
    assert_eq!(
        branch.digest,
        crate::limits::prompt_digest("different prompt")
    );
    assert_eq!(branch.owner, "new-owner");
}

#[test]
fn replaced_snapshot_retains_a_loadable_previous_set() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    crate::session::nonce_reservation::initialize(&dir).unwrap();
    let state = SessionState::empty("replace-fallback");
    let manifest = initial_manifest(
        &dir,
        &state,
        &crate::session::records::SidecarFrontier::empty(&state),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut loaded = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    loaded = append(&dir, loaded, vec![reservation_event("retained")]).unwrap();

    let loaded = replace_materialized(&dir, &loaded.materialize(&dir).unwrap().0).unwrap();
    std::fs::write(
        root.path().join(&loaded.manifest.current.snapshot),
        b"corrupt current snapshot",
    )
    .unwrap();

    let recovered = load_state(&dir, "replace-fallback").unwrap();
    assert_eq!(recovered.materialize(&dir).unwrap().0.branches.len(), 1);
    assert_eq!(
        recovered.materialize(&dir).unwrap().0.branches[0].prompt,
        "retained"
    );
}

#[test]
fn failed_catch_up_does_not_partially_mutate_cached_state() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    let state = SessionState::empty("atomic-catch-up");
    let manifest = initial_manifest(
        &dir,
        &state,
        &crate::session::records::SidecarFrontier::empty(&state),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut cached = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    let writer = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    let writer = append(&dir, writer, vec![reservation_event("once")]).unwrap();
    let committed_len = writer.cursor.offset;
    let segment = root.path().join(&manifest.current.segment);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    std::io::Write::write_all(&mut file, b"garbage").unwrap();
    file.sync_all().unwrap();

    assert!(matches!(
        catch_up(&dir, &mut cached),
        Err(StoreError::Corrupt(_))
    ));
    assert!(cached.materialize(&dir).unwrap().0.branches.is_empty());
    std::fs::OpenOptions::new()
        .write(true)
        .open(segment)
        .unwrap()
        .set_len(committed_len)
        .unwrap();
    catch_up(&dir, &mut cached).unwrap();
    assert_eq!(cached.materialize(&dir).unwrap().0.branches.len(), 1);
    assert_eq!(
        cached.materialize(&dir).unwrap().0.branches[0].prompt,
        "once"
    );
}

#[test]
fn dual_recovery_failure_preserves_causes_and_io_semantics() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    crate::session::nonce_reservation::initialize(&dir).unwrap();
    let state = SessionState::empty("dual-failure");
    let manifest = initial_manifest(
        &dir,
        &state,
        &crate::session::records::SidecarFrontier::empty(&state),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut loaded = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    loaded = append(&dir, loaded, vec![reservation_event("retained")]).unwrap();
    compact(&dir, &mut loaded).unwrap();

    let current_snapshot = root.path().join(&loaded.manifest.current.snapshot);
    std::fs::remove_file(&current_snapshot).unwrap();
    std::fs::create_dir(&current_snapshot).unwrap();
    let previous_segment = root
        .path()
        .join(&loaded.manifest.previous.as_ref().unwrap().segment);
    std::fs::OpenOptions::new()
        .append(true)
        .open(previous_segment)
        .unwrap()
        .write_all(b"corrupt retained segment")
        .unwrap();

    let error = match load_state(&dir, "dual-failure") {
        Ok(_) => panic!("dual recovery failure unexpectedly loaded"),
        Err(error) => error,
    };
    assert!(matches!(error, StoreError::Io(_)));
    let message = error.to_string();
    assert!(message.contains("current recovery set failed"));
    assert!(message.contains("retained recovery set failed"));
}

fn indexed_test_round() -> RoundRecord {
    RoundRecord {
        thinking: "safe projection".into(),
        continuation: None,
        assistant: "answer".into(),
        calls: Vec::new(),
    }
}

fn checkpoint_event(round: RoundRecord) -> log::Event {
    log::Event::Checkpoint {
        branch_id: "b1".into(),
        owner: "owner".into(),
        rounds: vec![round],
        lease_expiry: 3,
    }
}

fn loaded_reserved_session(root: &std::path::Path) -> (openat::Dir, LoadedStore) {
    let dir = open(root);
    crate::session::nonce_reservation::initialize(&dir).unwrap();
    let state = SessionState::empty("round-crash");
    let manifest = initial_manifest(
        &dir,
        &state,
        &crate::session::records::SidecarFrontier::empty(&state),
        0,
        [0; 16],
        None,
    )
    .unwrap();
    let mut loaded = load_set(&dir, &manifest, &manifest.current, true).unwrap();
    loaded = append(&dir, loaded, vec![reservation_event("prompt")]).unwrap();
    (dir, loaded)
}

mod round_publication;

fn indexed_provider_intent_event() -> log::Event {
    let intent = crate::context_gateway::SendIntent {
        identity: "indexed-provider-turn".into(),
        branch: "b1".into(),
        owner: "owner".into(),
        epoch: 1,
        context_version: 1,
        request_hash: crate::context_gateway::digest(b"request"),
        contract_hash: crate::context_gateway::digest(b"contract"),
        class: crate::context_gateway::ProviderClass::AtMostOneAttempt,
        kind: crate::context_gateway::TurnKind::Conversation,
        allowance: 4096,
    };
    log::Event::Provider {
        branch_id: "b1".into(),
        owner: "owner".into(),
        command: crate::context_gateway::Command::Intent(intent),
    }
}

#[test]
fn uncommitted_provider_ledger_tail_is_removed_during_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let event = indexed_provider_intent_event();
    let sequence = loaded.cursor.seq + 1;
    let reference = bind_provider_ledger_reference(
        &dir,
        &loaded.sidecar_frontier.ledger,
        loaded.state.provider_epoch,
        sequence,
        loaded.cursor.digest,
        &event,
    )
    .unwrap();
    let reference = reference.unwrap();
    assert_eq!(
        provider_turn::ledger::replay(&dir, |_| Ok(())).unwrap(),
        0,
        "staging must not advance the visible ledger manifest"
    );
    assert_eq!(
        provider_turn::ledger::read_reference(&dir, &reference)
            .unwrap()
            .branch,
        "b1"
    );

    let _recovered = load_set(&dir, &loaded.manifest, &loaded.manifest.current, true).unwrap();
    assert_eq!(provider_turn::ledger::replay(&dir, |_| Ok(())).unwrap(), 0);
    assert_eq!(
        std::fs::metadata(root.path().join("provider-turn-ledger.log"))
            .unwrap()
            .len(),
        0,
        "writable recovery removes staged bytes no committed log event names"
    );
}

#[test]
fn committed_provider_reference_recovers_before_manifest_publication() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let event = indexed_provider_intent_event();
    let sequence = loaded.cursor.seq + 1;
    let mut loaded = loaded;
    let (frame, _, reference) =
        transaction::prepare(&dir, &mut loaded, &[event], sequence).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let reference = reference.unwrap();
    assert_eq!(
        provider_turn::ledger::replay(&dir, |_| Ok(())).unwrap(),
        0,
        "simulate a crash after the durable log commit but before ledger publication"
    );

    let _recovered = load_state(&dir, "round-crash").unwrap();
    let recovered_entry = provider_turn::ledger::read_reference(&dir, &reference).unwrap();
    let recovered_intent = match recovered_entry.command {
        crate::context_gateway::Command::Intent(intent) => {
            intent.identity == "indexed-provider-turn"
        }
        _ => false,
    };
    assert!(recovered_intent);
    assert_eq!(
        provider_turn::ledger::replay(&dir, |_| Ok(())).unwrap(),
        1,
        "replay publishes the ledger manifest only after validating the log reference"
    );
    assert_eq!(
        provider_turn::ledger::read_reference(&dir, &reference)
            .unwrap()
            .transaction_id,
        reference.transaction_id
    );
}

#[test]
fn large_provider_completion_payload_stays_out_of_session_log_segments() {
    use crate::context_gateway::Command;

    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let identity = "large-complete-result";
    let loaded = admit_large_completion(&dir, loaded, identity);

    let marker = "UNIQUE_LAZY_CONTEXT_LARGE_PROVIDER_RESULT_MARKER_7f1c9a";
    let result = marker.repeat(5_500);
    assert!(result.len() >= 256 * 1024);
    let _loaded = append(
        &dir,
        loaded,
        vec![log::Event::Provider {
            branch_id: "b1".into(),
            owner: "owner".into(),
            command: Command::Complete {
                identity: identity.into(),
                call: "call-large".into(),
                ok: true,
                result: result.clone(),
            },
        }],
    )
    .unwrap();

    let mut segment_count = 0;
    for entry in std::fs::read_dir(root.path()).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("segment-") && name.ends_with(".log") {
            segment_count += 1;
            let bytes = std::fs::read(entry.path()).unwrap();
            assert!(
                !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes()),
                "large completion marker leaked into session log segment {name}"
            );
        }
    }
    assert!(
        segment_count > 0,
        "test must inspect at least one log segment"
    );

    let _restored = load_state(&dir, "round-crash").unwrap();
    let mut turns = Vec::new();
    let mut completion = None;
    let entry_count = provider_turn::ledger::replay(&dir, |entry| {
        crate::context_gateway::apply(&mut turns, &entry.command).unwrap();
        if let Command::Complete { ok, result, .. } = &entry.command {
            completion = Some((*ok, result.clone()));
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(
        turns[0].executions[0].completion,
        Some((true, result.clone()))
    );
    assert_eq!(entry_count, 4);
    assert_eq!(completion, Some((true, result)));
}

fn admit_large_completion(
    dir: &openat::Dir,
    mut loaded: LoadedStore,
    identity: &str,
) -> LoadedStore {
    use crate::context_gateway::{Command, ExecutionIntent, ProviderClass, SendIntent, TurnKind};

    let intent = SendIntent {
        identity: identity.into(),
        branch: "b1".into(),
        owner: "owner".into(),
        epoch: loaded.state.provider_epoch,
        context_version: 1,
        request_hash: crate::context_gateway::digest(b"request"),
        contract_hash: crate::context_gateway::digest(b"contract"),
        class: ProviderClass::AtMostOneAttempt,
        kind: TurnKind::Conversation,
        allowance: 4096,
    };
    loaded = append(
        dir,
        loaded,
        vec![log::Event::Provider {
            branch_id: "b1".into(),
            owner: "owner".into(),
            command: Command::Intent(intent),
        }],
    )
    .unwrap();
    loaded = append(
        dir,
        loaded,
        vec![log::Event::Provider {
            branch_id: "b1".into(),
            owner: "owner".into(),
            command: Command::Stage {
                identity: identity.into(),
                bytes: b"provider response".to_vec(),
            },
        }],
    )
    .unwrap();
    loaded = append(
        dir,
        loaded,
        vec![log::Event::Provider {
            branch_id: "b1".into(),
            owner: "owner".into(),
            command: Command::Admit {
                identity: identity.into(),
                executions: vec![ExecutionIntent {
                    id: "call-large".into(),
                    tool: "write_file".into(),
                    args: "{}".into(),
                    read_only: false,
                    completion: None,
                }],
            },
        }],
    )
    .unwrap();
    loaded
}

mod append_sync;

const LEDGER_MANIFEST: &str = "provider-turn-ledger.manifest";
const LEDGER_LOG: &str = "provider-turn-ledger.log";

fn artifact_inventory(path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let mut artifacts: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let bytes = if entry.file_type().unwrap().is_dir() {
                pages::encode(&artifact_inventory(&entry.path())).unwrap()
            } else {
                std::fs::read(entry.path()).unwrap()
            };
            (entry.file_name(), bytes)
        })
        .collect();
    artifacts.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    artifacts
}

fn recovery_fixture(root: &Path) -> (SessionId, SessionStore, openat::Dir) {
    let session = SessionId::fresh();
    let store = SessionStore::load_at(&session, root).unwrap();
    let dir = open(store.session_dir());
    store
        .locked(|| {
            let loaded = load_state(&dir, &session.id)?;
            append(&dir, loaded, vec![reservation_event("prompt")])?;
            Ok(())
        })
        .unwrap();
    (session, store, dir)
}

fn unrelated_renewal() -> log::Event {
    log::Event::LeaseRenewed {
        branch_id: "b1".into(),
        owner: "owner".into(),
        lease_expiry: 4,
    }
}

fn assert_refusal_preserves_artifacts(store: &SessionStore, case: &str) {
    let before = artifact_inventory(store.session_dir());
    let result = store.snapshot();
    assert!(
        artifact_inventory(store.session_dir()) == before,
        "{case}: refusal changed artifacts"
    );
    assert!(
        matches!(result, Err(StoreError::Corrupt(_))),
        "{case}: expected Corrupt, got {:?}",
        result.err()
    );
}

fn append_with_failed_sync(dir: &openat::Dir, loaded: LoadedStore, provider: bool) {
    let event = if provider {
        indexed_provider_intent_event()
    } else {
        checkpoint_event(indexed_test_round())
    };
    let _guard = log::AppendSyncFailureGuard::install();
    assert!(matches!(
        append(dir, loaded, vec![event]),
        Err(StoreError::AppendDurabilityUnknown(_))
    ));
}

#[test]
fn recovery_sync_failure_leaves_artifacts_unchanged() {
    for provider in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        store
            .locked(|| {
                let mut loaded = load_state(&dir, &session.id)?;
                compact(&dir, &mut loaded)?;
                append_with_failed_sync(&dir, loaded, provider);
                Ok(())
            })
            .unwrap();
        let before = artifact_inventory(store.session_dir());
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        let calls = log::recovery_sync_calls();
        let _guard = log::SyncHookGuard::install(log::SyncPoint::RecoverySync, || {
            Err(std::io::Error::other("injected recovery sync error"))
        });
        let result = fresh.snapshot();
        assert!(
            artifact_inventory(store.session_dir()) == before,
            "failed recovery sync published or repaired artifacts"
        );
        let injected_sync_error = match result {
            Err(StoreError::Io(message)) => message.contains("injected recovery sync error"),
            _ => false,
        };
        assert!(injected_sync_error);
        assert_eq!(log::recovery_sync_calls() - calls, 1);
    }
}

#[test]
fn recovery_sync_publishes_once_then_clean_cold_and_warm_loads_skip_sync() {
    use std::os::unix::fs::MetadataExt as _;

    for provider in [false, true] {
        for warm in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (session, store, dir) = recovery_fixture(root.path());
            if warm {
                store.snapshot().unwrap();
            }
            store
                .locked(|| {
                    append_with_failed_sync(&dir, load_state(&dir, &session.id)?, provider);
                    Ok(())
                })
                .unwrap();
            let calls = log::recovery_sync_calls();
            assert_eq!(
                store.snapshot().unwrap().branches[0].round_count,
                usize::from(!provider)
            );
            assert_eq!(
                log::recovery_sync_calls() - calls,
                1,
                "publication must be preceded by one recovery sync"
            );
            if provider {
                assert_eq!(provider_turn::ledger::replay(&dir, |_| Ok(())).unwrap(), 1);
            }
            let installed = || {
                std::fs::read_dir(store.session_dir())
                    .unwrap()
                    .map(Result::unwrap)
                    .find(|entry| {
                        let name = entry.file_name();
                        name == LEDGER_MANIFEST || name.to_string_lossy().ends_with("-head.json")
                    })
                    .unwrap()
                    .metadata()
                    .unwrap()
                    .ino()
            };
            let publication_inode = installed();
            let after = artifact_inventory(store.session_dir());
            let clean = SessionStore::load_at(&session, root.path()).unwrap();
            let calls = log::recovery_sync_calls();
            clean.snapshot().unwrap();
            assert_eq!(log::recovery_sync_calls() - calls, 0, "clean cold load");
            clean.snapshot().unwrap();
            assert_eq!(log::recovery_sync_calls() - calls, 0, "clean warm load");
            assert_eq!(
                installed(),
                publication_inode,
                "clean loads replaced the published end"
            );
            assert!(artifact_inventory(store.session_dir()) == after);
        }
    }
}

#[test]
fn recovery_sync_rejects_same_length_frame_change_before_any_repair() {
    use std::io::Write as _;

    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let (segment, cursor) = store
        .locked(|| {
            let mut loaded = load_state(&dir, &session.id)?;
            compact(&dir, &mut loaded)?;
            let segment = store.session_dir().join(&loaded.manifest.current.segment);
            let offset = loaded.cursor;
            append_with_failed_sync(&dir, loaded, false);
            Ok((segment, offset))
        })
        .unwrap();
    let mut bytes = std::fs::read(&segment).unwrap();
    log::validate_complete_frame(&bytes[cursor.offset as usize..], &cursor).unwrap();
    let changed_at = bytes.len() - 1;
    let mut tail = std::fs::OpenOptions::new()
        .append(true)
        .open(&segment)
        .unwrap();
    tail.write_all(b"LLX").unwrap();
    bytes.extend_from_slice(b"LLX");
    bytes[changed_at] ^= 1;
    let mut expected = artifact_inventory(store.session_dir());
    expected
        .iter_mut()
        .find(|(name, _)| name == segment.file_name().unwrap())
        .unwrap()
        .1 = bytes.clone();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    let calls = log::recovery_sync_calls();
    let _guard = log::SyncHookGuard::install(log::SyncPoint::AfterRecoverySync, move || {
        use std::os::unix::fs::FileExt as _;
        std::fs::OpenOptions::new()
            .write(true)
            .open(segment)?
            .write_all_at(&bytes[changed_at..=changed_at], changed_at as u64)
    });
    let result = fresh.snapshot();
    assert!(
        matches!(result, Err(StoreError::Corrupt(_))),
        "same-length change accepted: {:?}",
        result.err()
    );
    assert!(
        artifact_inventory(store.session_dir()) == expected,
        "revalidation changed artifacts or fell back"
    );
    assert_eq!(log::recovery_sync_calls() - calls, 1);
}

mod sidecar_recovery;

mod round_recovery;

mod ledger_rotation;

#[test]
fn transcript_audits_committed_unpublished_intent_without_writing() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let mut loaded = load_state(&dir, &session.id).unwrap();
    let seq = loaded.cursor.seq + 1;
    let (frame, _, _) =
        transaction::prepare(&dir, &mut loaded, &[indexed_provider_intent_event()], seq).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let before = artifact_inventory(store.session_dir());
    read_transcript(&session, root.path()).unwrap();
    assert_eq!(before, artifact_inventory(store.session_dir()));
}
