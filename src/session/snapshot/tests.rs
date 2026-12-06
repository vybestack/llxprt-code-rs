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
    assert_eq!(recovered.state.branches.len(), 1);
    assert_eq!(recovered.state.branches[0].prompt, "committed");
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
    assert_eq!(reopened.state.branches.len(), 1);
}

#[test]
fn reclaim_event_replaces_prompt_and_digest() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
    let mut state = SessionState::empty("reclaim-prompt");
    replay::apply_batch(
        &mut state,
        &log::EventBatch {
            txn_id: "setup".into(),
            events: vec![reservation_event("old prompt")],
        },
    )
    .unwrap();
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

    let branch = &loaded.state.branches[0];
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

    let loaded = replace_materialized(&dir, &loaded.state).unwrap();
    std::fs::write(
        root.path().join(&loaded.manifest.current.snapshot),
        b"corrupt current snapshot",
    )
    .unwrap();

    let recovered = load_state(&dir, "replace-fallback").unwrap();
    assert_eq!(recovered.state.branches.len(), 1);
    assert_eq!(recovered.state.branches[0].prompt, "retained");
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
    assert!(cached.state.branches.is_empty());
    std::fs::OpenOptions::new()
        .write(true)
        .open(segment)
        .unwrap()
        .set_len(committed_len)
        .unwrap();
    catch_up(&dir, &mut cached).unwrap();
    assert_eq!(cached.state.branches.len(), 1);
    assert_eq!(cached.state.branches[0].prompt, "once");
}

#[test]
fn dual_recovery_failure_preserves_causes_and_io_semantics() {
    let root = tempfile::tempdir().unwrap();
    let dir = open(root.path());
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

#[test]
fn rotation_carries_exact_sidecar_ends() {
    use sha2::{Digest as _, Sha256};

    let root = tempfile::tempdir().unwrap();
    let (dir, mut loaded) = loaded_reserved_session(root.path());
    loaded = append(
        &dir,
        loaded,
        vec![log::Event::Checkpoint {
            branch_id: "b1".into(),
            owner: "owner".into(),
            rounds: vec![indexed_test_round(), indexed_test_round()],
            lease_expiry: 4,
        }],
    )
    .unwrap();
    for _ in 0..2 {
        loaded = append(
            &dir,
            loaded,
            vec![log::Event::Provider {
                branch_id: "b1".into(),
                owner: "owner".into(),
                command: crate::context_gateway::Command::Recover {
                    branch: "b1".into(),
                },
            }],
        )
        .unwrap();
    }
    compact(&dir, &mut loaded).unwrap();
    let mut metadata = loaded.state.clone();
    metadata.branches[0].prompt = "metadata-only change".into();
    metadata.branches[0].digest = crate::limits::prompt_digest("metadata-only change");
    let before_replace = loaded;
    let loaded = replace_materialized(&dir, &metadata).unwrap();

    let branch = loaded.sidecar_frontier.branches[0].branch;
    let mut digest = [0; 16];
    for ordinal in 0..2 {
        let location = log::round_archive::lookup_round(&dir, branch, ordinal)
            .unwrap()
            .unwrap();
        let mut bytes = b"llxprt-round-frontier-v1".to_vec();
        bytes.extend_from_slice(&digest);
        bytes.extend_from_slice(&branch.0);
        bytes.extend_from_slice(&ordinal.to_le_bytes());
        bytes.extend_from_slice(&location.handle.0);
        bytes.extend_from_slice(&location.segment.to_le_bytes());
        bytes.extend_from_slice(&location.offset.to_le_bytes());
        bytes.extend_from_slice(&location.frame_len.to_le_bytes());
        bytes.extend_from_slice(&location.digest);
        let full = Sha256::digest(&bytes);
        digest.copy_from_slice(&full[..16]);
    }
    let round_frontier = &loaded.sidecar_frontier.branches[0].rounds;
    assert_eq!(round_frontier.round_count, 2);
    assert_eq!(round_frontier.index_digest, digest);

    let snapshot_bytes =
        std::fs::read(root.path().join(&loaded.manifest.current.snapshot)).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot_bytes).unwrap();
    let snapshot_frontier = &snapshot["sidecar_frontier"];
    assert_eq!(snapshot_frontier["ledger"]["sequence"], 2);
    assert_eq!(
        snapshot_frontier["ledger"]["end_offset"],
        loaded.sidecar_frontier.ledger.end_offset
    );
    assert_eq!(
        snapshot_frontier["branches"][0]["rounds"]["index_digest"],
        serde_json::to_value(digest).unwrap()
    );

    let head_name = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("round-index-") && name.ends_with("-head.json"))
        .unwrap();
    let head: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.path().join(head_name)).unwrap()).unwrap();
    assert_eq!(
        head["frontier"]["index_digest"],
        serde_json::to_value(digest).unwrap()
    );

    let retained = load_set(
        &dir,
        &loaded.manifest,
        loaded.manifest.previous.as_ref().unwrap(),
        false,
    )
    .unwrap();
    // The retained set still proves the exact frontier it had before replacement.
    let loaded = before_replace;
    assert_eq!(
        retained.sidecar_frontier.ledger,
        loaded.sidecar_frontier.ledger
    );
    assert_eq!(
        retained.sidecar_frontier.branches,
        loaded.sidecar_frontier.branches
    );
}

#[test]
fn uncommitted_round_sidecar_tail_is_removed_during_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let event = checkpoint_event(indexed_test_round());
    let sequence = loaded.cursor.seq + 1;
    let (_stored, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none()
    );

    let recovered = load_set(&dir, &loaded.manifest, &loaded.manifest.current, true).unwrap();
    assert!(recovered.state.branches[0].round_count == 0);
    assert!(log::round_archive::read_round_at(
        &dir,
        reference.branch,
        reference.ordinal,
        reference.location,
    )
    .is_err());
}

#[test]
fn read_round_through_accepts_only_verified_unpublished_ordinals() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let round = indexed_test_round();
    let event = checkpoint_event(round.clone());
    let sequence = loaded.cursor.seq + 1;
    let (stored_events, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let frame = log::encode_frame(sequence, loaded.cursor.digest, &stored_events).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none()
    );

    let mut replayed = loaded.state.clone();
    let mut replayed_frontier = loaded.sidecar_frontier.clone();
    let mut segment =
        crate::session::open_regular_at(&dir, &loaded.manifest.current.segment, libc::O_RDONLY, 0)
            .unwrap();
    log::scan(
        &dir,
        &mut segment,
        &mut replayed,
        &mut replayed_frontier,
        loaded.cursor,
        true,
    )
    .unwrap();
    assert_eq!(replayed.branches[0].round_count, 1);

    let before = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .collect::<Vec<_>>();
    for _mode in ["human", "json"] {
        let bytes = log::round_archive::read_round_through(
            &dir,
            reference.branch,
            reference.ordinal,
            replayed.branches[0].round_count as u64,
        )
        .unwrap();
        let rendered_round: RoundRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            serde_json::to_value(rendered_round).unwrap(),
            serde_json::to_value(&round).unwrap()
        );
    }
    let after = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .collect::<Vec<_>>();
    assert_eq!(after, before);
}

#[test]
fn committed_round_reference_recovers_before_head_publication() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let round = indexed_test_round();
    let event = checkpoint_event(round.clone());
    let sequence = loaded.cursor.seq + 1;
    let (stored_events, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let frame = log::encode_frame(sequence, loaded.cursor.digest, &stored_events).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none(),
        "head must remain unpublished at the simulated crash boundary"
    );

    let mut loaded = loaded;
    catch_up(&dir, &mut loaded).unwrap();
    let recovered_round: RoundRecord = serde_json::from_slice(
        &log::round_archive::read_round_at(
            &dir,
            reference.branch,
            reference.ordinal,
            reference.location,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&recovered_round).unwrap(),
        serde_json::to_value(&round).unwrap()
    );
    assert_eq!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal).unwrap(),
        Some(reference.location),
    );
    assert_eq!(
        log::round_archive::read_round_at(
            &dir,
            reference.branch,
            reference.ordinal,
            reference.location,
        )
        .unwrap(),
        serde_json::to_vec(&round).unwrap(),
    );
}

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
    let (stored_events, reference) = bind_provider_ledger_reference(
        &dir,
        &loaded.sidecar_frontier.ledger,
        loaded.state.provider_epoch,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    assert!(matches!(
        stored_events.first(),
        Some(log::Event::IndexedProvider { .. })
    ));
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
    let (stored_events, reference) = bind_provider_ledger_reference(
        &dir,
        &loaded.sidecar_frontier.ledger,
        loaded.state.provider_epoch,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let frame = log::encode_frame(sequence, loaded.cursor.digest, &stored_events).unwrap();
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
    assert!(matches!(
        recovered_entry.command,
        crate::context_gateway::Command::Intent(intent)
            if intent.identity == "indexed-provider-turn"
    ));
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
    use crate::context_gateway::{Command, ExecutionIntent, ProviderClass, SendIntent, TurnKind};

    let root = tempfile::tempdir().unwrap();
    let (dir, mut loaded) = loaded_reserved_session(root.path());
    let identity = "large-complete-result";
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
        &dir,
        loaded,
        vec![log::Event::Provider {
            branch_id: "b1".into(),
            owner: "owner".into(),
            command: Command::Intent(intent),
        }],
    )
    .unwrap();
    loaded = append(
        &dir,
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
        &dir,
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

#[test]
fn failed_append_discards_cache_without_reloading() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::fresh();
    let store = SessionStore::load_at(&session, root.path()).unwrap();
    store
        .start_request(None, None, "prompt", root.path())
        .unwrap();

    let result = store.append_event(log::Event::BranchReclaimed {
        branch_id: "missing".into(),
        prompt: "changed".into(),
        owner: "new-owner".into(),
        reserved_at: 2,
        lease_expiry: 3,
    });
    assert!(result.is_err());
    assert_eq!(store.profile_branch_count(), None);

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    let state = fresh.read().unwrap();
    assert_eq!(state.branches.len(), 1);
    assert_eq!(state.branches[0].prompt, "prompt");
    assert_ne!(state.branches[0].owner, "new-owner");
}

#[test]
fn complete_frame_sync_failure_cannot_publish_sidecar() {
    use crate::context_gateway::{Command, ProviderClass, SendIntent, TurnKind};

    for provider in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (dir, mut loaded) = loaded_reserved_session(root.path());
        let identity = "sync-failure";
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
        if provider {
            loaded = append(
                &dir,
                loaded,
                vec![log::Event::Provider {
                    branch_id: "b1".into(),
                    owner: "owner".into(),
                    command: Command::Intent(intent),
                }],
            )
            .unwrap();
        }
        let event = if provider {
            log::Event::Provider {
                branch_id: "b1".into(),
                owner: "owner".into(),
                command: Command::Stage {
                    identity: identity.into(),
                    bytes: b"provider response".to_vec(),
                },
            }
        } else {
            checkpoint_event(indexed_test_round())
        };
        let sidecars = || {
            std::fs::read_dir(root.path())
                .unwrap()
                .map(|entry| {
                    let path = entry.unwrap().path();
                    (path.clone(), std::fs::read(path).unwrap_or_default())
                })
                .filter(|(path, _)| {
                    let name = path.file_name().unwrap().to_string_lossy();
                    name.ends_with("-head.json") || name == "provider-turn-ledger.manifest"
                })
                .collect::<Vec<_>>()
        };
        let before = sidecars();
        let cursor = log::ReplayCursor {
            seq: loaded.cursor.seq,
            offset: loaded.cursor.offset,
            digest: loaded.cursor.digest,
            events: loaded.cursor.events,
        };
        let _guard = log::AppendSyncFailureGuard::install();
        let result = append(&dir, loaded, vec![event]);
        assert!(matches!(
            result,
            Err(StoreError::AppendDurabilityUnknown(_))
        ));
        assert_eq!(sidecars(), before);

        let segment = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("segment-")
            })
            .unwrap();
        let bytes = std::fs::read(segment).unwrap();
        let frame = &bytes[cursor.offset as usize..];
        log::validate_complete_frame(frame, &cursor).unwrap();
    }
}

#[test]
fn append_sync_failure_discards_cached_store() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::fresh();
    let store = SessionStore::load_at(&session, root.path()).unwrap();
    let reserved = store
        .start_request(None, None, "prompt", root.path())
        .unwrap();
    let (cursor, segment) = {
        let cache = store.cache.lock().unwrap();
        let loaded = cache.as_ref().unwrap();
        (
            log::ReplayCursor {
                seq: loaded.cursor.seq,
                offset: loaded.cursor.offset,
                digest: loaded.cursor.digest,
                events: loaded.cursor.events,
            },
            loaded.manifest.current.segment.clone(),
        )
    };
    let dir = store.session_dir();
    let sidecars_before = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .filter(|(path, _)| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-head.json")
        })
        .collect::<Vec<_>>();

    let _guard = log::AppendSyncFailureGuard::install();
    let result = store.checkpoint(&reserved, &[indexed_test_round()]);
    assert!(matches!(
        result,
        Err(StoreError::AppendDurabilityUnknown(_))
    ));
    assert_eq!(store.profile_branch_count(), None);
    let sidecars_after = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .filter(|(path, _)| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-head.json")
        })
        .collect::<Vec<_>>();
    assert_eq!(sidecars_after, sidecars_before);
    let bytes = std::fs::read(dir.join(segment)).unwrap();
    log::validate_complete_frame(&bytes[cursor.offset as usize..], &cursor).unwrap();

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.read().unwrap().branches[0].round_count, 1);
}

const LEDGER_MANIFEST: &str = "provider-turn-ledger.manifest";
const LEDGER_LOG: &str = "provider-turn-ledger.log";

fn artifact_inventory(path: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let mut artifacts: Vec<_> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (entry.file_name(), std::fs::read(entry.path()).unwrap())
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
        assert!(
            matches!(result, Err(StoreError::Io(message)) if message.contains("injected recovery sync error"))
        );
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

#[test]
fn rotated_ledger_manifest_loss_or_rollback_preserves_committed_bytes() {
    for rollback in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let path = store.session_dir();
        let manifest = path.join(LEDGER_MANIFEST);
        let loaded = load_state(&dir, &session.id).unwrap();
        let segment = path.join(&loaded.manifest.current.segment);
        let offset = loaded.cursor.offset;
        {
            let _guard = log::AppendSyncFailureGuard::install();
            assert!(matches!(
                append(&dir, loaded, vec![indexed_provider_intent_event()]),
                Err(StoreError::AppendDurabilityUnknown(_))
            ));
        }
        let older_manifest = std::fs::read(&manifest).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap()
            .set_len(offset)
            .unwrap();
        let loaded = load_state(&dir, &session.id).unwrap();
        let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let mut loaded = append(&dir, loaded, vec![unrelated_renewal()]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let generation = loaded.sidecar_frontier.ledger.generation;
        let cursor = ledger::replay_from(
            &dir,
            generation,
            Default::default(),
            &mut Vec::new(),
            &mut |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(cursor.sequence, 1);
        let manifest = path.join(ledger::manifest_name(generation));
        if rollback {
            std::fs::write(&manifest, older_manifest).unwrap();
        } else {
            std::fs::remove_file(&manifest).unwrap();
        }
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(
            &fresh,
            if rollback {
                "rollback"
            } else {
                "manifest loss"
            },
        );
    }
}

#[test]
fn active_short_tail_repairs_only_before_sidecar_commit() {
    for provider in [false, true] {
        for cut in [0, 5, 100] {
            for warm in [false, true] {
                for published in [false, true] {
                    let root = tempfile::tempdir().unwrap();
                    let (session, store, dir) = recovery_fixture(root.path());
                    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
                    let reader = if warm {
                        store.snapshot().unwrap();
                        &store
                    } else {
                        &fresh
                    };
                    let loaded = load_state(&dir, &session.id).unwrap();
                    let offset = loaded.cursor.offset as usize;
                    let segment = store.session_dir().join(&loaded.manifest.current.segment);
                    let event = if provider {
                        indexed_provider_intent_event()
                    } else {
                        checkpoint_event(indexed_test_round())
                    };
                    {
                        let _guard = log::AppendSyncFailureGuard::install();
                        assert!(matches!(
                            append(&dir, loaded, vec![event]),
                            Err(StoreError::AppendDurabilityUnknown(_))
                        ));
                    }
                    let bytes = std::fs::read(&segment).unwrap();
                    assert!(bytes.len() > offset + cut);
                    if published {
                        let publisher = SessionStore::load_at(&session, root.path()).unwrap();
                        publisher.snapshot().unwrap();
                        assert_eq!(std::fs::read(&segment).unwrap(), bytes);
                    }
                    std::fs::write(&segment, &bytes[..offset + cut]).unwrap();
                    let case =
                        format!("provider={provider} cut={cut} warm={warm} published={published}");
                    if published {
                        assert_refusal_preserves_artifacts(reader, &case);
                    } else {
                        assert_eq!(
                            reader.snapshot().unwrap().branches[0].round_count,
                            0,
                            "{case}"
                        );
                        assert_eq!(std::fs::read(&segment).unwrap(), bytes[..offset], "{case}");
                        if provider {
                            assert_eq!(
                                std::fs::metadata(store.session_dir().join(LEDGER_LOG))
                                    .unwrap()
                                    .len(),
                                0,
                                "{case}"
                            );
                        } else {
                            assert!(
                                artifact_inventory(store.session_dir())
                                    .iter()
                                    .all(|(name, _)| !name.to_string_lossy().starts_with("round-")),
                                "{case}: staged rounds remain"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn earlier_valid_reference_does_not_publish_before_later_refusal() {
    for invalid_frame in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let loaded = load_state(&dir, &session.id).unwrap();
        {
            let _guard = log::AppendSyncFailureGuard::install();
            assert!(matches!(
                append(&dir, loaded, vec![indexed_provider_intent_event()]),
                Err(StoreError::AppendDurabilityUnknown(_))
            ));
        }
        let manifest = store.session_dir().join(LEDGER_MANIFEST);
        let unpublished = std::fs::read(&manifest).unwrap();
        let loaded = load_state(&dir, &session.id).unwrap();
        let provider_end = loaded.cursor.offset as usize;
        let segment = store.session_dir().join(&loaded.manifest.current.segment);
        append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
        std::fs::write(&manifest, unpublished).unwrap();
        let mut bytes = std::fs::read(&segment).unwrap();
        if invalid_frame {
            *bytes.last_mut().unwrap() ^= 1;
        } else {
            bytes.truncate(provider_end);
        }
        std::fs::write(&segment, bytes).unwrap();
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(
            &fresh,
            if invalid_frame {
                "bad later frame"
            } else {
                "ahead round head"
            },
        );
    }
}

#[test]
fn retained_set_with_older_frontier_is_not_promoted() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let mut loaded = load_state(&dir, &session.id).unwrap();
    compact(&dir, &mut loaded).unwrap();
    let loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
    let current = store.session_dir().join(&loaded.manifest.current.snapshot);
    std::fs::write(current, b"damaged snapshot").unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "older retained frontier");
}

#[test]
fn retained_set_cannot_truncate_newer_committed_archive() {
    for case in ["existing branch", "new branch", "ledger only"] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let mut loaded = load_state(&dir, &session.id).unwrap();
        loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let event = match case {
            "existing branch" => checkpoint_event(indexed_test_round()),
            "new branch" => {
                let mut event = reservation_event("new branch");
                if let log::Event::BranchReserved {
                    branch,
                    next_branch_seq,
                    ..
                } = &mut event
                {
                    branch.branch_id = "b2".into();
                    *next_branch_seq = 2;
                }
                loaded = append(&dir, loaded, vec![event]).unwrap();
                let mut event = checkpoint_event(indexed_test_round());
                if let log::Event::Checkpoint { branch_id, .. } = &mut event {
                    *branch_id = "b2".into();
                }
                event
            }
            _ => indexed_provider_intent_event(),
        };
        let loaded = append(&dir, loaded, vec![event]).unwrap();
        std::fs::write(
            store.session_dir().join(&loaded.manifest.current.snapshot),
            b"damaged snapshot",
        )
        .unwrap();
        let before = artifact_inventory(store.session_dir());
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(&fresh, case);
        assert!(
            matches!(read_transcript(&session, root.path()), Err(StoreError::Corrupt(ref message))
            if message.contains("current recovery set failed") && message.contains("retained sidecar validation failed")),
            "{case}"
        );
        assert!(
            artifact_inventory(store.session_dir()) == before,
            "{case}: read-only selection changed artifacts"
        );
    }
}

fn tool_round(id: &str) -> RoundRecord {
    let mut round = indexed_test_round();
    round.calls.push(ToolCallRecord {
        id: id.into(),
        name: "read_file".into(),
        args: "{}".into(),
        ok: true,
        refused: false,
        result: "payload".repeat(32),
        result_live: String::new(),
    });
    round
}

fn rotated_round_fixture(root: &Path) -> (SessionId, SessionStore, openat::Dir, LoadedStore) {
    let (session, store, dir) = recovery_fixture(root);
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = log::round_archive::with_test_segment_limit(512, || {
        ["old-a", "old-b", "old-c"]
            .into_iter()
            .fold(loaded, |loaded, id| {
                append(&dir, loaded, vec![checkpoint_event(tool_round(id))]).unwrap()
            })
    });
    assert_eq!(
        loaded.sidecar_frontier.branches[0]
            .rounds
            .last_location
            .unwrap()
            .segment,
        2
    );
    compact(&dir, &mut loaded).unwrap();
    (session, store, dir, loaded)
}

fn early_round_segment(store: &SessionStore) -> std::path::PathBuf {
    std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-s00000000.dat")
        })
        .unwrap()
}

fn replace_round_segment(path: &Path, change: impl FnOnce(&mut [u8])) {
    let mut bytes = std::fs::read(path).unwrap();
    change(&mut bytes);
    let replacement = path.with_extension("replacement");
    std::fs::write(&replacement, bytes).unwrap();
    std::fs::rename(replacement, path).unwrap();
}

#[test]
fn rotated_round_archive_missing_early_segment_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    std::fs::remove_file(early_round_segment(&store)).unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "missing early round segment");
}

#[test]
fn rotated_round_archive_changed_early_frame_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    replace_round_segment(&early_round_segment(&store), |bytes| bytes[80] ^= 1);
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "same-length changed round frame");
}

#[test]
fn round_probe_metadata_only_replacement_audits_without_refusing() {
    use log::round_archive::take_payload_reads;

    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    replace_round_segment(&early_round_segment(&store), |_| {});
    let before = artifact_inventory(store.session_dir());
    let syncs = log::recovery_sync_calls();
    take_payload_reads();
    assert_eq!(
        read_transcript(&session, root.path()).unwrap().branches[0].round_count,
        3
    );
    assert_eq!(
        take_payload_reads(),
        [0, 1, 2],
        "read-only open must audit on a changed inode"
    );
    assert!(artifact_inventory(store.session_dir()) == before);

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert_eq!(take_payload_reads(), [0, 1, 2]);
    let after = artifact_inventory(store.session_dir());
    assert_eq!(after.len(), before.len());
    for ((name, before), (after_name, after)) in before.iter().zip(&after) {
        assert_eq!(name, after_name);
        if name.to_string_lossy().ends_with("-head.json") {
            let mut before: serde_json::Value = serde_json::from_slice(before).unwrap();
            let mut after: serde_json::Value = serde_json::from_slice(after).unwrap();
            let before_probe = before.as_object_mut().unwrap().remove("probe").unwrap();
            let after_probe = after.as_object_mut().unwrap().remove("probe").unwrap();
            assert_ne!(before_probe, after_probe);
            assert_eq!(before, after);
        } else {
            assert_eq!(before, after, "{name:?} changed");
        }
    }
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert!(
        take_payload_reads().is_empty(),
        "a refreshed probe must skip the audit"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);
}

#[test]
fn clean_open_only_reads_referenced_round_frames() {
    use log::round_archive::take_payload_reads;

    let root = tempfile::tempdir().unwrap();
    let (session, store, dir, loaded) = rotated_round_fixture(root.path());
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    take_payload_reads();
    let syncs = log::recovery_sync_calls();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert!(
        take_payload_reads().is_empty(),
        "no active references after rotation"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);

    append(&dir, loaded, vec![checkpoint_event(tool_round("new"))]).unwrap();
    take_payload_reads();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 4);
    assert_eq!(
        take_payload_reads(),
        [3],
        "only the active reference should read a round payload"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);

    replace_round_segment(&early_round_segment(&store), |_| {});
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 4);
    assert_eq!(
        take_payload_reads(),
        [0, 1, 2, 3],
        "warm open must audit on a changed inode"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);
}

fn append_unpublished_checkpoints(dir: &openat::Dir, loaded: &LoadedStore, ids: &[&str]) {
    use log::round_archive::{branch_handle, round_handle, stage_round};

    let mut cursor = loaded.cursor;
    let branch = branch_handle("b1");
    let first = loaded.sidecar_frontier.branches[0].rounds.round_count;
    for (ordinal, id) in (first..).zip(ids) {
        let location = stage_round(
            dir,
            branch,
            ordinal,
            round_handle(branch, ordinal),
            &serde_json::to_vec(&tool_round(id)).unwrap(),
        )
        .unwrap();
        let mut event = checkpoint_event(tool_round(id));
        let log::Event::Checkpoint { rounds, .. } = &mut event else {
            unreachable!()
        };
        rounds.clear();
        let sequence = cursor.seq + 1;
        let event = log::Event::IndexedHistory {
            sequence,
            previous_digest: cursor.digest,
            round_references: vec![log::RoundReference {
                branch_id: "b1".into(),
                branch,
                ordinal,
                location,
            }],
            event: Box::new(event),
        };
        let frame = log::encode_frame(sequence, cursor.digest, &[event]).unwrap();
        log::append_frame(dir, &loaded.manifest.current.segment, cursor.offset, &frame).unwrap();
        cursor.seq = sequence;
        cursor.offset += frame.bytes.len() as u64;
        cursor.digest = frame.digest;
    }
}

fn assert_duplicate_replay_is_read_only(ids: &[&str]) {
    let root = tempfile::tempdir().unwrap();
    let (_, store, dir, loaded) = rotated_round_fixture(root.path());
    append_unpublished_checkpoints(&dir, &loaded, ids);
    let before = artifact_inventory(store.session_dir());
    log::round_archive::take_payload_reads();
    let calls = log::recovery_sync_calls();
    // Inspect the current set directly so a valid retained set cannot mask the replay result.
    let result = load_set(&dir, &loaded.manifest, &loaded.manifest.current, true);
    assert!(
        matches!(&result, Err(StoreError::Corrupt(message)) if message.contains("duplicate tool call id")),
        "expected duplicate rejection, got {:?}",
        result.err()
    );
    assert!(artifact_inventory(store.session_dir()) == before);
    assert_eq!(log::recovery_sync_calls() - calls, 0);
    assert_eq!(
        log::round_archive::take_payload_reads(),
        (3..3 + ids.len() as u64).collect::<Vec<_>>(),
        "duplicate validation must read only the unpublished references"
    );
}

#[test]
fn duplicate_tool_id_from_rotated_prefix_is_rejected_without_old_reads() {
    assert_duplicate_replay_is_read_only(&["old-a"]);
}

#[test]
fn duplicate_tool_id_from_complete_unpublished_references_is_rejected_without_old_reads() {
    assert_duplicate_replay_is_read_only(&["new-a", "new-b", "new-c", "new-a"]);
}

#[test]
fn rotated_round_archive_missing_sealed_page_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let mut loaded = load_state(&dir, &session.id).unwrap();
    let count = records::RoundIndexPage::MAX_ENTRIES + 1;
    for _ in 0..count {
        loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
    }
    compact(&dir, &mut loaded).unwrap();
    let page = std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-p0000000000000000.json")
        })
        .unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    log::round_archive::take_payload_reads();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, count);
    assert!(log::round_archive::take_payload_reads().is_empty());
    std::fs::remove_file(page).unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "missing sealed round page");
}

#[test]
fn interrupted_ledger_rotation_keeps_old_generation_and_cleans_stage() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
    let manifest = store.session_dir().join(MANIFEST);
    let installed = std::fs::read(&manifest).unwrap();
    let count_ledger_files = || {
        artifact_inventory(store.session_dir())
            .iter()
            .filter(|(name, _)| name.to_str().unwrap().starts_with("provider-turn-ledger"))
            .count()
    };
    assert_eq!(count_ledger_files(), 2);
    let blocker = store.session_dir().join(MANIFEST_TEMP);
    std::fs::create_dir(&blocker).unwrap();
    assert!(compact(&dir, &mut loaded).is_err());
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(std::fs::read(&manifest).unwrap(), installed);
    assert_eq!(
        count_ledger_files(),
        4,
        "new ledger was staged before the switch"
    );
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.committed_provider_turns().unwrap().len(), 1);
    assert_eq!(count_ledger_files(), 2);
    assert_eq!(std::fs::read(&manifest).unwrap(), installed);
    store.replace_snapshot(&fresh.snapshot().unwrap()).unwrap();
    assert_eq!(fresh.committed_provider_turns().unwrap().len(), 1);
    assert_ne!(std::fs::read(&manifest).unwrap(), installed);
}

#[test]
fn missing_referenced_ledger_generation_refuses_without_writes() {
    for retained in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let loaded = load_state(&dir, &session.id).unwrap();
        let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
        let before = artifact_inventory(store.session_dir());
        compact(&dir, &mut loaded).unwrap();
        let after = artifact_inventory(store.session_dir());
        let (name, _) = after
            .iter()
            .find(|(name, bytes)| {
                let existed = before.iter().any(|(old, _)| old == name);
                name.to_str().unwrap().starts_with("provider-turn-ledger")
                    && name.to_str().unwrap().ends_with(".log")
                    && !bytes.is_empty()
                    && existed == retained
            })
            .expect("referenced generation log");
        std::fs::remove_file(store.session_dir().join(name)).unwrap();
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(&fresh, "missing referenced ledger generation");
    }
}

#[test]
fn retained_fallback_reads_agreeing_ledger_generations() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
    let expected = serde_json::to_vec(&store.committed_provider_turns().unwrap()).unwrap();
    compact(&dir, &mut loaded).unwrap();
    assert_eq!(
        artifact_inventory(store.session_dir())
            .iter()
            .filter(|(name, _)| {
                name.to_str().unwrap().starts_with("provider-turn-ledger")
                    && name.to_str().unwrap().ends_with(".log")
            })
            .count(),
        2
    );
    std::fs::write(
        store.session_dir().join(&loaded.manifest.current.snapshot),
        b"broken snapshot",
    )
    .unwrap();
    let before = artifact_inventory(store.session_dir());
    read_transcript(&session, root.path()).unwrap();
    assert_eq!(artifact_inventory(store.session_dir()), before);
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(
        serde_json::to_vec(&fresh.committed_provider_turns().unwrap()).unwrap(),
        expected
    );
}
