//! Deterministic independent F1/F2 regressions; no wall-clock trial loop.
use super::effective_compaction::read_reply;
use super::*;
use crate::agent::over_limit::request_total_bytes;

#[test]
fn mandatory_history_rejection_calls_backend_exactly_once() {
    let (cwd, store) = store_at("mandatory-history-rejection");
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![Err(
        "context length exceeded".into()
    )]));
    let agent = CodingAgent::with_backend(Box::new(backend), cwd.path().into(), false);
    store.log().unwrap().system_message = Some(agent.system_message());
    let summary = "completed summary";
    let rounds = completed_history_rounds(summary, &[]);
    for _ in 0..100 {
        let prior = store
            .start_request(None, None, "prior routing", cwd.path())
            .unwrap();
        store.finish(&prior, summary, &rounds).unwrap();
    }
    let reserved = store
        .start_request(None, None, "current prompt verbatim", cwd.path())
        .unwrap();
    let turn = Turn::new(&agent).unwrap();
    let mut requests = turn
        .preflight_recovery(&store, &reserved)
        .unwrap()
        .requests()
        .unwrap()
        .clone();
    assert_eq!(requests.len(), 202);
    let error = crate::agent::history::through_history(&mut requests, |h| {
        turn.first_completion(&store, &reserved, h, &crate::tools::tool_specs(false))
    })
    .unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(agent.model_calls(), 1);
}

#[test]
fn forced_provider_rejection_below_local_guard_is_returned_after_admission() {
    let (cwd, store, reserved) = recovery_store("forced-provider-finding");
    std::fs::write(
        cwd.path().join("evidence.txt"),
        "evidence line\n".repeat(1000),
    )
    .unwrap();
    let mut empty = stop_reply();
    empty.text.clear();
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![
        Ok(read_reply("r1")),
        Ok(read_reply("r2")),
        Ok(read_reply("r3")),
        Ok(empty),
        Err("context length exceeded".into()),
    ]));
    let agent = CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().into(), false);
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(agent.model_calls(), 5);
    let captured = backend.requests.lock().unwrap();
    let tools = crate::tools::tool_specs(false);
    assert!(request_total_bytes(&captured[4], &tools) < materialization_budget(None));
    assert_eq!(
        store.snapshot().unwrap().branches[0].lifecycle,
        crate::session::Lifecycle::Failed
    );
}

#[test]
fn forced_provider_rejection_without_eligible_content_does_not_replay() {
    let (cwd, store, reserved) = recovery_store("forced-unchanged-finding");
    let mut empty = stop_reply();
    empty.text.clear();
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![
            Ok(empty),
            Err("context length exceeded".into()),
        ])),
        cwd.path().into(),
        false,
    );
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(agent.model_calls(), 2);
}
