//! Mandatory-boundary and faithful request-projection tests.

use super::*;
use crate::agent::over_limit::request_total_bytes;
use crate::session::ToolCallRecord;

pub(super) fn admitted_round(store: &SessionStore, id: &str, text: &str) -> RoundRecord {
    let (projection, _) = store.compact_tool_result("read_file", text).unwrap();
    RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: format!("Observed {id}"),
        calls: vec![ToolCallRecord {
            id: id.into(),
            name: "read_file".into(),
            args: "{}".into(),
            ok: true,
            refused: false,
            result: projection.persisted,
            result_live: projection.live,
        }],
    }
}

pub(super) fn append_live(requests: &mut Vec<serdes_ai::core::ModelRequest>, round: &RoundRecord) {
    let start = requests.len();
    requests.extend(crate::adapter::persisted_round_requests(round));
    for (request, call) in requests[start + 1..].iter_mut().zip(&round.calls) {
        *request =
            crate::adapter::tool_return_request(&call.name, &call.id, call.ok, &call.result_live);
    }
}

#[test]
fn measured_request_shrinks_once_preserving_latest_multibyte_and_pairing() {
    let (cwd, store, reserved) = recovery_store("measured-current");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().to_path_buf(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let old = admitted_round(&store, "old", &"old evidence\n".repeat(1200));
    let latest = admitted_round(&store, "latest", &"最新 evidence\n".repeat(1200));
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    append_live(&mut requests, &old);
    append_live(&mut requests, &latest);
    requests.push(user_request("mandatory correction notice"));
    let tools = crate::tools::tool_specs(false);
    let original = request_total_bytes(&requests, &tools);
    let rounds = vec![old, latest];
    assert!(
        crate::agent::history::through_history(&mut requests, |h| turn
            .compact_provider_context(&store, &reserved, h, &rounds))
        .unwrap()
    );
    let after = request_total_bytes(&requests, &tools);
    println!("controlled source request bytes: before={original} after={after}");
    assert!(after < original - 10_000);
    let returns: Vec<_> = requests.iter().flat_map(|r| r.tool_returns()).collect();
    assert_eq!(returns.len(), 2);
    assert_eq!(returns[0].tool_call_id.as_deref(), Some("old"));
    assert_eq!(returns[1].tool_call_id.as_deref(), Some("latest"));
    assert_eq!(
        returns[0].content.as_text(),
        Some(rounds[0].calls[0].result.as_str())
    );
    assert_eq!(
        returns[1].content.as_text(),
        Some(rounds[1].calls[0].result_live.as_str())
    );
    let json = serde_json::to_string(&requests).unwrap();
    assert!(json.contains("mandatory correction notice"));
    assert!(json.contains("current prompt verbatim"));
    assert!(json.contains("CTXDIGEST v1"));
    assert!(
        !crate::agent::history::through_history(&mut requests, |h| turn
            .compact_provider_context(&store, &reserved, h, &rounds))
        .unwrap()
    );
    assert_eq!(request_total_bytes(&requests, &tools), after);
}

#[test]
fn latest_mandatory_mass_fails_without_dropping_new_calls() {
    let (cwd, store, reserved) = recovery_store("mandatory-mass");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().to_path_buf(),
        false,
    )
    .with_context_limit(Some(10_000));
    let turn = Turn::new(&agent).unwrap();
    let round = admitted_round(&store, "new-call", &"界".repeat(15_000));
    store
        .publish(&reserved, std::slice::from_ref(&round))
        .unwrap();
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    append_live(&mut requests, &round);
    let before = request_total_bytes(&requests, &crate::tools::tool_specs(false));
    let error = crate::agent::history::through_history(&mut requests, |h| {
        turn.recover_request_budget(
            &store,
            &reserved,
            h,
            &crate::tools::tool_specs(false),
            std::slice::from_ref(&round),
        )
    })
    .unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains(&format!("still {before} bytes")));
    assert_eq!(agent.model_calls(), 0);
    let result = requests
        .iter()
        .flat_map(|r| r.tool_returns())
        .next()
        .unwrap();
    assert_eq!(
        result.content.as_text(),
        Some(round.calls[0].result_live.as_str())
    );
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
    let archived_rounds = (0..state.branches[0].round_count)
        .map(|ordinal| {
            store
                .read_archived_round(&state.branches[0].branch_id, ordinal)
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert_eq!(archived_rounds[0].calls[0].id, "new-call");
    assert!(
        archived_rounds
            .iter()
            .all(|round| { round.calls.iter().all(|call| call.result_live.is_empty()) })
    );
}

#[test]
fn compacted_history_keeps_semantic_summary_and_tool_pairs() {
    let (cwd, store) = super::store_at("semantic-history");
    let prior = store
        .start_request(None, None, "prior routing", cwd.path())
        .unwrap();
    let round = admitted_round(&store, "prior-call", &"prior evidence\n".repeat(100));
    let summary = "Completed task and test status verbatim";
    let completed = super::completed_history_rounds(summary, &[round]);
    store.finish(&prior, summary, &completed).unwrap();
    let reserved = store
        .start_request(None, None, "current prompt verbatim", cwd.path())
        .unwrap();
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().to_path_buf(),
        false,
    );
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    assert!(crate::agent::over_limit::compact_history_narration(
        &store,
        &reserved,
        &mut requests
    ));
    let json = serde_json::to_string(&requests).unwrap();
    assert!(!json.contains("Observed prior-call"));
    assert!(json.contains("Completed task and test status verbatim"));
    assert!(json.contains("prior routing"));
    assert!(json.contains("prior-call"));
    assert!(json.contains("CTXDIGEST v1"));
    assert_eq!(requests.iter().flat_map(|r| r.tool_returns()).count(), 1);
}

#[test]
fn multibyte_prompt_and_system_mass_are_noncompactable() {
    let mass = "界".repeat(25_000);
    for system in [false, true] {
        let (cwd, store, reserved) = recovery_store_with_prompt(
            if system { "system-mass" } else { "prompt-mass" },
            if system {
                "mandatory prompt"
            } else {
                mass.as_str()
            },
        );
        let mut agent = CodingAgent::with_backend(
            Box::new(RecoveryBackend::new(vec![])),
            cwd.path().to_path_buf(),
            false,
        )
        .with_context_limit(Some(10_000));
        if system {
            agent.prompt_notes = Some("界".repeat(25_000));
        }
        let error = agent.run(&store, &reserved).unwrap_err();
        let (before, after) = diagnostics::reported_estimates(&error.message);
        assert_eq!(before, after);
        assert!(after > mass.len());
        diagnostics::assert_measurements(&error.message, before, after, 30_000);
        assert_eq!(error.key, "context-limit");
        assert!(error.message.contains("no eligible history"));
        assert_eq!(agent.model_calls(), 0);
    }
}

#[test]
fn marginal_narration_savings_do_not_buy_a_checkpoint() {
    // Clearing 19 bytes of narration does not pay for a checkpoint head, so the
    // compactor declines and the request is sent unchanged, as on main.
    let (cwd, store) = super::store_at("marginal-narration");
    let round = admitted_round(&store, "prior-call", "short evidence\n");
    let reserved = super::reserve_after_prior(
        &cwd,
        &store,
        "prior routing",
        "current prompt verbatim",
        "Completed task and test status verbatim",
        &[round],
    );
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().to_path_buf(),
        false,
    );
    let mut requests = agent.materialize_requests(&store, &reserved).unwrap();
    let before = serde_json::to_vec(&requests).unwrap();
    let turn = Turn::new(&agent).unwrap();
    assert!(
        !crate::agent::history::through_history(&mut requests, |h| turn.compact_provider_context(
            &store,
            &reserved,
            h,
            &[]
        ))
        .unwrap()
    );
    assert_eq!(serde_json::to_vec(&requests).unwrap(), before);
    assert!(turn.checkpoint_pending.get().is_none());
}

#[cfg(test)]
use crate::log_fixture::Fixture;
