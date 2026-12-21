//! Deterministic independent F1/F2 regressions; no wall-clock trial loop.
use super::effective_compaction::read_reply;
use super::*;
use crate::agent::over_limit::request_total_bytes;
use serdes_ai::core::{ModelRequest, ModelRequestPart};

fn timestamps(requests: &mut [ModelRequest], stamp: &str) {
    for part in requests.iter_mut().flat_map(|r| &mut r.parts) {
        match part {
            ModelRequestPart::SystemPrompt(p) => p.timestamp = stamp.parse().unwrap(),
            ModelRequestPart::UserPrompt(p) => p.timestamp = stamp.parse().unwrap(),
            ModelRequestPart::ToolReturn(p) => p.timestamp = stamp.parse().unwrap(),
            ModelRequestPart::RetryPrompt(p) => p.timestamp = stamp.parse().unwrap(),
            ModelRequestPart::BuiltinToolReturn(p) => p.timestamp = stamp.parse().unwrap(),
            ModelRequestPart::ModelResponse(p) => p.timestamp = stamp.parse().unwrap(),
        }
    }
}

#[test]
fn timestamps_alone_are_never_content_recovery() {
    let mut full = vec![user_request("mandatory"), assistant_request(&stop_reply())];
    timestamps(&mut full, "2026-10-04T03:12:08.269228001Z");
    let mut short = full.clone();
    timestamps(&mut short, "2026-10-04T03:12:08Z");
    assert!(estimate_request_bytes(&short) < estimate_request_bytes(&full));
    assert!(!over_limit::content::content_shrank(&full, &short));
    assert!(!over_limit::content::content_shrank(&short, &full));
}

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
    timestamps(&mut requests, "2026-10-04T03:12:08.269228001Z");
    let mut before = requests.clone();
    // The 98 oldest identical prompts now fold. The shell, initial prompt,
    // both recent turns and the current prompt retain their exact metadata.
    let compact = |requests: &mut Vec<ModelRequest>| {
        crate::agent::history::through_history(requests, |h| {
            turn.compact_provider_context(&store, &reserved, h, &[])
        })
        .unwrap()
    };
    assert!(compact(&mut requests));
    assert_eq!(requests.len(), 8);
    assert_eq!(requests[..2], before[..2]);
    assert_eq!(requests[3..], before[197..]);
    let reduced = requests.clone();
    assert!(!compact(&mut requests));
    assert_eq!(
        requests, reduced,
        "unaffected creation metadata stays exact"
    );
    // The probe above did not publish a seed. Send the actual pinned prefix.
    let turn = Turn::new(&agent).unwrap();
    let error = crate::agent::history::through_history(&mut before, |h| {
        turn.first_completion(&store, &reserved, h, &crate::tools::tool_specs(false))
    })
    .unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(agent.model_calls(), 1);
}

#[test]
fn genuine_history_shrink_retains_unaffected_metadata_and_is_idempotent() {
    let (cwd, store, reserved) = recovery_store_with_prior(
        "history-metadata",
        "current prompt verbatim",
        "Full completed summary retained",
        &[super::compactable_round()],
    );
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    timestamps(&mut requests, "2026-10-04T03:12:08.269228001Z");
    let before = requests.clone();
    assert!(
        crate::agent::history::through_history(&mut requests, |h| turn.compact_provider_context(
            &store,
            &reserved,
            h,
            &[]
        ))
        .unwrap()
    );
    assert_eq!(requests[0], before[0]);
    assert_eq!(requests[1], before[1]);
    assert_eq!(requests.last(), before.last());
    let reduced = requests.clone();
    assert!(
        !crate::agent::history::through_history(&mut requests, |h| turn.compact_provider_context(
            &store,
            &reserved,
            h,
            &[]
        ))
        .unwrap()
    );
    assert_eq!(requests, reduced);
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
