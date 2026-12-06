//! Epoch-cache acceptance through the production send/store path.
use super::*;
use crate::context_policy::cache::CutTrigger;
use serdes_ai::core::ModelRequest;

fn epochs(store: &SessionStore) -> crate::context_policy::cache::EpochCache {
    store
        .context
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .policy
        .epoch_cache()
        .clone()
}

#[test]
fn sent_prefix_cannot_change_without_a_checkpoint_and_survives_restart() {
    let (cwd, store, reserved) = recovery_store("epoch-prefix-restart");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let original = agent.materialize_requests(&store, &reserved).unwrap();
    let epoch = store
        .record_request_prefix(&reserved, &original, None)
        .unwrap();
    let mut appended = original.clone();
    appended.push(crate::adapter::user_request("append"));
    assert_eq!(
        store
            .record_request_prefix(&reserved, &appended, None)
            .unwrap(),
        epoch
    );
    let before = epochs(&store);
    assert_eq!(before.records().len(), 1);
    assert_eq!(before.records()[0].invalidations, 0);
    assert!(store
        .record_request_prefix(&reserved, &original, None)
        .unwrap_err()
        .to_string()
        .contains("without a checkpoint"));
    assert_eq!(before, epochs(&store));
    drop(store);
    let reopened = SessionStore::load(&SessionId::parse("epoch-prefix-restart").unwrap()).unwrap();
    assert_eq!(
        reopened
            .record_request_prefix(&reserved, &appended, None)
            .unwrap(),
        epoch
    );
    assert_eq!(before, epochs(&reopened));
    assert!(reopened
        .record_request_prefix(&reserved, &original, None)
        .is_err());
    assert_eq!(
        reopened
            .record_request_prefix(&reserved, &original, Some(CutTrigger::ExplicitRequest))
            .unwrap(),
        epoch + 1
    );
    let after = epochs(&reopened);
    assert_eq!(after.records()[1].invalidations, 1);
    assert_eq!(
        after.records()[1].trigger,
        Some(CutTrigger::ExplicitRequest)
    );
}

#[test]
fn resume_request_prefix_evaluates_only_the_selected_source() {
    use crate::session::HistoryTurn;
    use std::cell::Cell;

    let (cwd, store, reserved) = recovery_store("epoch-prefix-lazy-fallback");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let original = agent.materialize_requests(&store, &reserved).unwrap();
    store
        .record_request_prefix(&reserved, &original, None)
        .unwrap();

    let mut child = reserved.clone();
    child.branch_id = "child-prefix-lazy-fallback".into();
    child.history.push(HistoryTurn {
        turn: 0,
        attempt: 1,
        branch_id: reserved.branch_id.clone(),
        prompt: "parent prompt".into(),
        round_count: 0,
        assistant_bytes: 0,
        argument_bytes: 0,
        result_bytes: 0,
        summary: String::new(),
    });
    let tail = vec![crate::adapter::user_request("next prompt")];
    let resumed = store
        .resume_request_prefix(
            &child,
            || panic!("stored prefix must bypass fallback"),
            |_| Ok(tail.clone()),
        )
        .unwrap();
    assert_eq!(&resumed[..original.len()], original.as_slice());
    assert_eq!(&resumed[original.len()..], tail.as_slice());

    let (_cwd, reconstructed_store, mut reconstructed) =
        recovery_store("epoch-prefix-lazy-reconstruct");
    reconstructed.history.push(HistoryTurn {
        turn: 0,
        attempt: 1,
        branch_id: "missing-parent-prefix".into(),
        prompt: "parent prompt".into(),
        round_count: 0,
        assistant_bytes: 0,
        argument_bytes: 0,
        result_bytes: 0,
        summary: String::new(),
    });
    let called = Cell::new(false);
    let expected = vec![crate::adapter::user_request("reconstructed history")];
    let recovered = reconstructed_store
        .resume_request_prefix(
            &reconstructed,
            || {
                called.set(true);
                Ok(expected.clone())
            },
            |_| Ok(Vec::new()),
        )
        .unwrap();
    assert!(called.get());
    assert_eq!(recovered, expected);
}

#[test]
fn actual_pressure_cut_is_one_invalidation_then_only_appends_across_turns() {
    let (cwd, store, reserved) = recovery_store("epoch-live-cut");
    std::fs::write(
        cwd.path().join("evidence.txt"),
        "evidence line\n".repeat(1000),
    )
    .unwrap();
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![
        Ok(super::effective_compaction::read_reply("e1")),
        Ok(super::effective_compaction::read_reply("e2")),
        Ok(super::effective_compaction::read_reply("e3")),
        Ok(stop_reply()),
    ]));
    let agent = CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().into(), false)
        .with_context_limit(Some(16_000));
    agent.run(&store, &reserved).unwrap();
    let before = epochs(&store);
    assert_eq!(before.records().len(), 2);
    assert_eq!(before.records()[0].invalidations, 0);
    assert_eq!(before.records()[1].invalidations, 1);
    assert_eq!(
        before.records()[1].trigger,
        Some(CutTrigger::BudgetPressure)
    );
    assert!(before.records()[1].bytes_reclaimed > 0);
    let last: Vec<ModelRequest> = backend.requests.lock().unwrap().last().unwrap().clone();
    assert!(serde_json::to_string(&last)
        .unwrap()
        .contains("context-checkpoint"));
    drop(store);
    let reopened = SessionStore::load(&SessionId::parse("epoch-live-cut").unwrap()).unwrap();
    let next = reopened
        .start_request(None, None, "next turn", cwd.path())
        .unwrap();
    let next_backend = std::sync::Arc::new(RecoveryBackend::new(vec![Ok(stop_reply())]));
    CodingAgent::with_backend(Box::new(next_backend.clone()), cwd.path().into(), false)
        .run(&reopened, &next)
        .unwrap();
    let sent = next_backend.requests.lock().unwrap();
    assert!(
        sent[0].starts_with(&last),
        "checkpoint head must be restored, not reconstructed"
    );
    let after = epochs(&reopened);
    assert_eq!(after.records().len(), 2);
    assert_eq!(
        before.records()[1].head_digest,
        after.records()[1].head_digest
    );
    assert_eq!(after.records()[1].invalidations, 1);
}

#[test]
fn explicit_request_uses_existing_compactor_but_idle_turn_does_not_cut() {
    let (cwd, store, reserved) = recovery_store_with_prior(
        "epoch-explicit",
        "current prompt verbatim",
        "Full completed summary retained",
        &[super::compactable_round()],
    );
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![Ok(stop_reply())]));
    CodingAgent::with_backend(Box::new(backend), cwd.path().into(), false)
        .with_checkpoint_request()
        .run(&store, &reserved)
        .unwrap();
    let cache = epochs(&store);
    assert_eq!(cache.records().len(), 1);
    assert_eq!(
        cache.records()[0].trigger,
        Some(CutTrigger::ExplicitRequest)
    );
    assert_eq!(cache.records()[0].invalidations, 1);
    let (cwd, store, reserved) = recovery_store("epoch-explicit-idle");
    CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![Ok(stop_reply())])),
        cwd.path().into(),
        false,
    )
    .with_checkpoint_request()
    .run(&store, &reserved)
    .unwrap();
    assert_eq!(epochs(&store).records()[0].invalidations, 0);
}

#[test]
fn missing_or_corrupt_epoch_artifact_is_a_recovery_error_not_a_reset() {
    for name in ["epochs.json", "request-prefixes.json"] {
        let (cwd, store, reserved) =
            recovery_store(&format!("epoch-corrupt-{}", name.replace('.', "-")));
        let agent = CodingAgent::with_backend(
            Box::new(RecoveryBackend::new(vec![Ok(stop_reply())])),
            cwd.path().into(),
            false,
        );
        agent.run(&store, &reserved).unwrap();
        let path = store.session_dir.join("context/committed").join(name);
        std::fs::write(&path, b"not json").unwrap();
        let id = store.session_id.clone();
        drop(store);
        let reopened = SessionStore::load(&SessionId::parse(&id).unwrap()).unwrap();
        let next = reopened
            .start_request(None, None, "next", cwd.path())
            .unwrap();
        let before = std::fs::read(&path).unwrap();
        let error = agent.run(&reopened, &next).unwrap_err();
        assert_eq!(error.key, "session");
        assert!(error.message.contains("corrupt"));
        assert_eq!(before, std::fs::read(path).unwrap());
    }
}

fn prefix_state(
    store: &SessionStore,
    branch: &str,
) -> (crate::session::request_epoch::RequestPrefix, usize, usize) {
    let guard = store.context.lock().unwrap();
    let state = guard.as_ref().unwrap();
    let snapshot = state.store.vault_snapshot();
    let live: Vec<_> = snapshot.slots.iter().filter(|slot| !slot.erased).collect();
    let bytes = live.iter().map(|slot| slot.ciphertext.len() / 2).sum();
    (
        state.request_prefixes.get(branch).unwrap().clone(),
        live.len(),
        bytes,
    )
}

#[test]
fn appended_prefixes_share_sealed_segments_and_reload_exactly() {
    let (cwd, store, reserved) = recovery_store("epoch-prefix-segments");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    store
        .record_request_prefix(&reserved, &requests, None)
        .unwrap();
    let payload = "x".repeat(16 * 1024);
    for round in 0..12 {
        requests.push(crate::adapter::user_request(&format!("{round}:{payload}")));
        store
            .record_request_prefix(&reserved, &requests, None)
            .unwrap();
    }
    let (prefix, live, sealed) = prefix_state(&store, &reserved.branch_id);
    assert_eq!(prefix.requests, requests.len());
    assert_eq!(prefix.segments.len(), 13, "one shared segment per append");
    assert_eq!(live, 13, "earlier segments are shared, not copied");
    let encoded = serde_json::to_vec(&requests).unwrap().len();
    // AEAD adds 16 bytes per segment; storage is the conversation once.
    assert!(
        sealed <= encoded + 13 * 64,
        "sealed {sealed} vs encoded {encoded}"
    );

    // A recovered process validates the chain and reloads the exact list.
    drop(store);
    let reopened = SessionStore::load(&SessionId::parse("epoch-prefix-segments").unwrap()).unwrap();
    requests.push(crate::adapter::user_request("after restart"));
    reopened
        .record_request_prefix(&reserved, &requests, None)
        .unwrap();
    let (prefix, _, _) = prefix_state(&reopened, &reserved.branch_id);
    assert_eq!(prefix.segments.len(), 14);

    // A changed earlier request is not an append, and a checkpoint starts a
    // new chain and erases segments no branch names any more.
    let mut changed = requests.clone();
    changed[1] = crate::adapter::user_request("rewritten");
    assert!(reopened
        .record_request_prefix(&reserved, &changed, None)
        .is_err());
    reopened
        .record_request_prefix(&reserved, &changed, Some(CutTrigger::ExplicitRequest))
        .unwrap();
    let (prefix, live, _) = prefix_state(&reopened, &reserved.branch_id);
    assert_eq!(prefix.segments.len(), 1);
    assert_eq!(live, 1, "the replaced chain is erased");
}

#[test]
fn a_tampered_prefix_segment_fails_recovery() {
    let (cwd, store, reserved) = recovery_store("epoch-prefix-tamper");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    store
        .record_request_prefix(&reserved, &requests, None)
        .unwrap();
    requests.push(crate::adapter::user_request("second"));
    store
        .record_request_prefix(&reserved, &requests, None)
        .unwrap();
    let path = store
        .session_dir
        .join("context/committed/request-prefixes.json");
    let mut prefixes: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let digest = &mut prefixes[&reserved.branch_id]["segments"][1]["digest"];
    *digest = serde_json::json!("0".repeat(64));
    std::fs::write(&path, serde_json::to_vec(&prefixes).unwrap()).unwrap();
    drop(store);
    let reopened = SessionStore::load(&SessionId::parse("epoch-prefix-tamper").unwrap()).unwrap();
    let error = reopened
        .record_request_prefix(&reserved, &requests, None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("digest mismatch"), "{error}");
}
