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
    assert!(archived_rounds
        .iter()
        .all(|round| { round.calls.iter().all(|call| call.result_live.is_empty()) }));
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
        assert!(error.message.contains("must be kept do not fit"));
        assert_eq!(agent.model_calls(), 0);
    }
}

#[cfg(test)]
use crate::log_fixture::Fixture;
