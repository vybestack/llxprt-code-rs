//! Measured one-shot context recovery diagnostics and retained-size accounting.

use super::*;
use crate::agent::over_limit::request_total_bytes;

fn reported_bytes(message: &str, prefix: &str, suffix: &str) -> usize {
    message
        .split_once(prefix)
        .expect("diagnostic must name the measured quantity")
        .1
        .split_once(suffix)
        .expect("diagnostic must name the byte unit")
        .0
        .parse()
        .expect("diagnostic must report an integer byte count")
}

// Materialization creates timestamps whose serialized lengths can vary. Read the
// agent's own totals, then check every excess/reduction against those exact values.
pub(super) fn reported_estimates(message: &str) -> (usize, usize) {
    (
        reported_bytes(message, "estimated request would be ", " bytes"),
        reported_bytes(message, "after one compaction attempt, still ", " bytes"),
    )
}

pub(super) fn assert_measurements(message: &str, before: usize, after: usize, budget: usize) {
    assert!(before >= after);
    assert!(after > budget);
    assert!(message.contains(&format!("estimated request would be {before} bytes")));
    assert!(message.contains(&format!(
        "{} bytes over the {budget}-byte heuristic guard",
        before - budget
    )));
    assert!(message.contains(&format!(
        "still {after} bytes ({} bytes over guard)",
        after - budget
    )));
    assert!(message.contains(&format!("reduced by {} bytes", before - after)));
    assert!(message.contains("retained estimated bytes: system/instructions="));
    assert!(message.contains("prompts/notices="));
    assert!(message.contains("tool results="));
    assert!(message.contains("tool schemas="));
    assert!(message.contains("no request sent"));
    let retained: usize = [
        "system/instructions=",
        "prompts/notices=",
        "tool results=",
        "assistant/call framing=",
        "fixed/request/part overhead=",
        "tool schemas=",
    ]
    .iter()
    .map(|prefix| {
        reported_bytes(
            message,
            prefix,
            if *prefix == "tool schemas=" { ";" } else { "," },
        )
    })
    .sum();
    assert_eq!(retained, after);
}

#[test]
fn measurement_assertions_reject_inconsistent_reported_numbers() {
    let message = "estimated request would be 40000 bytes (10000 bytes over the 30000-byte heuristic guard); after one compaction attempt, still 35000 bytes (5000 bytes over guard); reduced by 5000 bytes; retained estimated bytes: system/instructions=1000, prompts/notices=30000, tool results=0, assistant/call framing=1000, fixed/request/part overhead=1000, tool schemas=2000; no request sent";
    let check = |message: &str| {
        let (before, after) = reported_estimates(message);
        assert_measurements(message, before, after, 30_000);
    };
    check(message);
    for (old, new) in [
        ("would be 40000", "would be 40001"),
        ("still 35000", "still 35001"),
        ("(10000 bytes over", "(10001 bytes over"),
        ("(5000 bytes over", "(5001 bytes over"),
        ("reduced by 5000", "reduced by 4999"),
        ("tool schemas=2000", "tool schemas=2001"),
    ] {
        let corrupted = message.replace(old, new);
        assert_ne!(corrupted, message);
        assert!(std::panic::catch_unwind(|| check(&corrupted)).is_err());
    }
}

#[test]
fn no_eligible_history_reports_actual_excess_and_retained_prompt() {
    let prompt = "界".repeat(25_000);
    let (cwd, store, reserved) = recovery_store_with_prompt("diagnostic-prompt", &prompt);
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    )
    .with_context_limit(Some(10_000));
    let error = agent.run(&store, &reserved).unwrap_err();
    let (before, after) = reported_estimates(&error.message);
    assert_eq!(before, after);
    assert!(after > prompt.len());
    assert_eq!(error.key, "context-limit");
    assert_measurements(&error.message, before, after, 30_000);
    assert!(
        error
            .message
            .contains("no eligible history or observed tool results could be removed")
    );
    assert!(!error.message.contains(&prompt));
    assert_eq!(agent.model_calls(), 0);
}

#[test]
fn reduced_but_oversized_preflight_names_both_estimates() {
    let (cwd, store, reserved) = recovery_store_with_prior(
        "diagnostic-reduced",
        &"x".repeat(60_000),
        "Full completed summary retained",
        &[super::compactable_round()],
    );
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    )
    .with_context_limit(Some(10_000));
    let turn = Turn::new(&agent).unwrap();
    let Err(error) = turn.preflight_recovery(&store, &reserved) else {
        panic!("the history stays over the limit after compaction");
    };
    let (before, after) = reported_estimates(&error.message);
    assert!(after < before);
    assert!(after > reserved.prompt.len());
    assert_eq!(error.key, "context-limit");
    assert_measurements(&error.message, before, after, 30_000);
    assert!(
        error.message.contains(
            "compaction reduced the request but retained content still exceeds the guard"
        )
    );
    assert!(!error.message.contains("no eligible history"));
    assert_eq!(agent.model_calls(), 0);
}

#[test]
fn reduced_but_oversized_live_request_keeps_latest_result_and_checkpoint() {
    let (cwd, store, reserved) = recovery_store("diagnostic-live");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    )
    .with_context_limit(Some(10_000));
    let old = boundaries::admitted_round(&store, "observed", &"old evidence\n".repeat(1200));
    let latest = boundaries::admitted_round(&store, "latest", &"界".repeat(15_000));
    let rounds = vec![old, latest];
    store.publish(&reserved, &rounds).unwrap();
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    for round in &rounds {
        boundaries::append_live(&mut requests, round);
    }
    let tools = crate::tools::tool_specs(false);
    let before = request_total_bytes(&requests, &tools);
    let error = crate::agent::history::through_history(&mut requests, |h| {
        Turn::new(&agent)
            .unwrap()
            .recover_request_budget(&store, &reserved, h, &tools, &rounds)
    })
    .unwrap_err();
    let after = request_total_bytes(&requests, &tools);
    assert!(after < before);
    assert_measurements(&error.message, before, after, 30_000);
    assert!(
        error.message.contains(
            "compaction reduced the request but retained content still exceeds the guard"
        )
    );
    let returns: Vec<_> = requests.iter().flat_map(|r| r.tool_returns()).collect();
    assert_eq!(
        returns[0].content.as_text(),
        Some(rounds[0].calls[0].result.as_str())
    );
    assert_eq!(
        returns[1].content.as_text(),
        Some(rounds[1].calls[0].result_live.as_str())
    );
    assert_eq!(agent.model_calls(), 0);
    // The turn owner commits failure together with terminal telemetry.
    assert_eq!(store.generation(), 0);
    let closed = agent
        .close_run(&store, &reserved, Err(error), Default::default(), None)
        .unwrap_err();
    assert_eq!(closed.key, "context-limit");
    let state = store.snapshot().unwrap();
    assert_eq!(
        state.branches[0].lifecycle,
        crate::session::Lifecycle::Failed
    );
    assert_eq!(state.branches[0].round_count, 2);
    assert_eq!(
        store
            .read_archived_round(&state.branches[0].branch_id, 1)
            .unwrap()
            .calls[0]
            .id,
        "latest"
    );
}

#[cfg(test)]
use crate::log_fixture::Fixture;
