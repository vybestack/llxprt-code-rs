//! Epoch-cache acceptance through the production send/store path.
use super::*;
use crate::context_policy::cache::CutTrigger;
use serdes_ai::core::ModelRequest;

fn epochs(store: &SessionStore) -> crate::context_policy::cache::EpochCache {
    store.epoch_cache().unwrap()
}

#[test]
fn tool_policy_switch_checkpoints_only_the_system_head() {
    let (cwd, store) = store_at("epoch-tool-switch");
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![
        Ok(stop_reply()),
        Ok(stop_reply()),
        Ok(stop_reply()),
        Ok(stop_reply()),
    ]));
    for (prompt, disabled, shell, count) in [
        ("list files", true, false, 1),
        ("try again", false, true, 2),
        ("once more", false, true, 2),
        ("discussion only", true, false, 3),
    ] {
        let reserved = store.start_request(None, None, prompt, cwd.path()).unwrap();
        CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().into(), shell)
            .with_tools_disabled(disabled)
            .with_max_tool_calls(Some(9))
            .run(&store, &reserved)
            .unwrap();
        let sent = backend.requests.lock().unwrap();
        let current = sent.last().unwrap();
        let budget = if disabled { 0 } else { 9 };
        let system = coding_system_prompt(cwd.path(), "", shell, Some(budget));
        let [serdes_ai::core::ModelRequestPart::SystemPrompt(head)] = &current[0].parts[..] else {
            panic!("missing system prompt");
        };
        assert_eq!(head.content, system, "{prompt}");
        if sent.len() > 1 {
            let prior = &sent[sent.len() - 2];
            assert!(current[1..].starts_with(&prior[1..]));
        }
        assert_eq!(epochs(&store).records().len(), count);
    }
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
        .with_context_limit(Some(20_000));
    agent.run(&store, &reserved).unwrap();
    // The cut publishes a child journal; the source keeps only its uncut epoch.
    let old = store.log().unwrap().previous_store().unwrap();
    let source = old.epoch_cache().unwrap();
    assert_eq!(source.records().len(), 1);
    assert_eq!(source.records()[0].invalidations, 0);
    let child = &store;
    assert_eq!(child.generation(), 1);
    assert_ne!(child.journal_id(), old.journal_id());
    let child_id = child.journal_id().to_owned();
    let before = epochs(child);
    assert_eq!(before.records().len(), 1);
    assert_eq!(before.records()[0].invalidations, 1);
    assert_eq!(
        before.records()[0].trigger,
        Some(CutTrigger::BudgetPressure)
    );
    assert!(before.records()[0].bytes_reclaimed > 0);
    drop(old);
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
    assert_eq!(reopened.journal_id(), child_id);
    let after = epochs(&reopened);
    assert_eq!(after.records().len(), 1);
    assert_eq!(
        before.records()[0].head_digest,
        after.records()[0].head_digest
    );
    assert_eq!(after.records()[0].invalidations, 1);
}

#[test]
fn explicit_request_compresses_but_idle_turn_does_not_cut() {
    let (cwd, store) = super::summaries::open("epoch-explicit");
    super::summaries::four_turns(&cwd, &store);
    let reserved = store
        .start_request(None, None, "current prompt verbatim", cwd.path())
        .unwrap();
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
fn a_tampered_prefix_record_fails_recovery() {
    use crate::session::StoreError;

    let (cwd, store, reserved) = recovery_store("damaged-message");
    let id = SessionId::parse(&store.session_id).unwrap();
    let pos = store
        .log()
        .unwrap()
        .history(&reserved.request)
        .unwrap()
        .offsets()[0]
        .get();
    let path = store.session_dir.with_extension("0001.log");
    drop(store);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[pos as usize + 28] ^= 1;
    std::fs::write(path, bytes).unwrap();

    let config = shared_config_home();
    assert!(matches!(
        SessionStore::load(&id),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        SessionStore::open_in(&id, &config, Some(cwd.path()), true),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        SessionStore::read_transcript_at(&id, &config),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        SessionStore::verify_at(&id, &config),
        Err(StoreError::Corrupt(_))
    ));
}
