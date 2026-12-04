use super::*;
use crate::session::log::{Event, EventBatch};

fn pending_state() -> SessionState {
    let mut state = SessionState::empty("session");
    state.cwd = Some("/workspace".into());
    state.cwd_dev = 1;
    state.cwd_ino = 1;
    let branch = BranchRecord {
        branch_id: "b1".into(),
        turn: 1,
        attempt: 1,
        parent_branch: None,
        parent_turn: 0,
        parent_attempt: 0,
        prompt: "prompt".into(),
        digest: crate::limits::prompt_digest("prompt"),
        lifecycle: Lifecycle::Pending,
        rounds: Vec::new(),
        round_count: 0,
        tool_entry_count: 0,
        assistant_bytes: 0,
        argument_bytes: 0,
        result_bytes: 0,
        final_round_has_calls: false,
        final_round_assistant_digest: [0; 32],
        summary: String::new(),
        error: String::new(),
        owner: "writer".into(),
        reserved_at: 1,
        lease_expiry: 2,
        stream_retries: Vec::new(),
        telemetry: None,
    };
    let cwd = state.cwd.clone();
    let cwd_dev = state.cwd_dev;
    let cwd_ino = state.cwd_ino;
    crate::session::replay::apply_batch(
        &mut state,
        &EventBatch {
            txn_id: "reserve".into(),
            events: vec![Event::BranchReserved {
                cwd,
                cwd_dev,
                cwd_ino,
                branch: Box::new(branch),
                next_branch_seq: 1,
            }],
        },
    )
    .unwrap();
    state
}

fn apply_round_event(state: &mut SessionState, event: Event) -> Result<(), StoreError> {
    crate::session::replay::apply_batch(
        state,
        &EventBatch {
            txn_id: "rounds".into(),
            events: vec![event],
        },
    )
}

fn build_completed(rounds: Vec<RoundRecord>, summary: String) -> Result<SessionState, StoreError> {
    let mut state = pending_state();
    apply_round_event(
        &mut state,
        Event::BranchCompleted {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds,
            summary,
        },
    )?;
    Ok(state)
}

fn build_failed(rounds: Vec<RoundRecord>, error: String) -> Result<SessionState, StoreError> {
    let mut state = pending_state();
    apply_round_event(
        &mut state,
        Event::BranchFailed {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds,
            error,
        },
    )?;
    Ok(state)
}

fn valid_state() -> SessionState {
    build_completed(
        vec![
            RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: String::new(),
                calls: vec![ToolCallRecord {
                    id: "call-1".into(),
                    name: "read_file".into(),
                    args: "{}".into(),
                    ok: true,
                    result: String::new(),
                    result_live: String::new(),
                    refused: false,
                }],
            },
            RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "done".into(),
                calls: Vec::new(),
            },
        ],
        "done".into(),
    )
    .unwrap()
}

fn writer_state(state: &SessionState) -> Result<SessionState, StoreError> {
    let branch = state
        .branches
        .first()
        .ok_or_else(|| StoreError::Corrupt("missing test branch".into()))?;
    match branch.lifecycle {
        Lifecycle::Completed => build_completed(branch.rounds.clone(), branch.summary.clone()),
        Lifecycle::Failed => build_failed(branch.rounds.clone(), branch.error.clone()),
        Lifecycle::Pending => Err(StoreError::Corrupt(
            "pending test branch is not a terminal writer fixture".into(),
        )),
    }
}

fn writer_validate(state: &SessionState) -> Result<(), StoreError> {
    writer_state(state)?.validate()
}

fn corruption_message(state: &SessionState) -> String {
    if let Err(StoreError::Corrupt(message)) = state.validate() {
        return message;
    }
    match writer_state(state) {
        Err(StoreError::Corrupt(message)) => message,
        other => panic!("expected writer to reject corrupt round, got {other:?}"),
    }
}

#[test]
fn writer_updates_and_validation_checks_running_totals() {
    let mut state = pending_state();
    let first = RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: "working".into(),
        calls: vec![ToolCallRecord {
            id: "call-1".into(),
            name: "read_file".into(),
            args: "{}".into(),
            ok: false,
            result: "result".into(),
            result_live: "result".into(),
            refused: false,
        }],
    };
    apply_round_event(
        &mut state,
        Event::Checkpoint {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![first],
            lease_expiry: 3,
        },
    )
    .unwrap();
    apply_round_event(
        &mut state,
        Event::BranchCompleted {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "done".into(),
                calls: Vec::new(),
            }],
            summary: "done".into(),
        },
    )
    .unwrap();
    let branch = &state.branches[0];
    assert_eq!(state.tool_entry_count, 1);
    assert_eq!(branch.round_count, 2);
    assert_eq!(branch.tool_entry_count, 1);
    assert_eq!(branch.assistant_bytes, "working".len() + "done".len());
    assert_eq!(branch.argument_bytes, 2);
    assert_eq!(branch.result_bytes, "result".len());
    assert!(!branch.final_round_has_calls);
    state.validate().unwrap();

    let mut corrupt = state.clone();
    corrupt.tool_entry_count += 1;
    assert!(
        matches!(corrupt.validate(), Err(StoreError::Corrupt(message)) if message.contains("session tool entry total"))
    );
    let mut corrupt = state;
    corrupt.branches[0].tool_entry_count += 1;
    assert!(
        matches!(corrupt.validate(), Err(StoreError::Corrupt(message)) if message.contains("session tool entry total"))
    );
}

#[test]
fn writer_rejects_session_tool_entry_total_overflow() {
    let mut state = pending_state();
    let calls = (0..=MAX_TOOL_ENTRIES)
        .map(|index| ToolCallRecord {
            id: format!("call-{index}"),
            name: "read_file".into(),
            args: "{}".into(),
            ok: false,
            result: String::new(),
            result_live: String::new(),
            refused: false,
        })
        .collect();
    let error = apply_round_event(
        &mut state,
        Event::Checkpoint {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "working".into(),
                calls,
            }],
            lease_expiry: 3,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("too many tool entries"));
    assert_eq!(state.tool_entry_count, 0);
    assert_eq!(state.branches[0].round_count, 0);
}

#[test]
fn persisted_tool_call_id_and_name_caps_are_enforced() {
    let mut state = valid_state();
    state.branches[0].rounds[0].calls[0].id = "i".repeat(crate::limits::MAX_TOOL_CALL_ID_BYTES + 1);
    assert!(corruption_message(&state).contains("tool call id exceeds its byte cap"));

    let mut state = valid_state();
    state.branches[0].rounds[0].calls[0].name = "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES + 1);
    assert!(corruption_message(&state).contains("tool name exceeds its byte cap"));
}

#[test]
fn persisted_mapped_response_aggregate_cap_is_enforced() {
    let mut state = valid_state();
    let call_bytes = state.branches[0].rounds[0].calls[0].id.len()
        + state.branches[0].rounds[0].calls[0].name.len()
        + state.branches[0].rounds[0].calls[0].args.len();
    state.branches[0].rounds[0].assistant =
        "a".repeat(crate::limits::MAX_RESPONSE_BYTES - call_bytes + 1);
    assert!(
        corruption_message(&state).contains("mapped response exceeds the model response byte cap")
    );
}

#[test]
fn unknown_tools_and_impossible_completed_transcripts_are_rejected() {
    let mut state = valid_state();
    state.branches[0].rounds[0].calls[0].name = "unknown".into();
    assert!(corruption_message(&state).contains("unknown tool name"));

    let mut state = valid_state();
    state.branches[0].summary = "different".into();
    assert!(corruption_message(&state).contains("final no-tool round"));

    let mut state = valid_state();
    state.branches[0].rounds.pop();
    assert!(corruption_message(&state).contains("final no-tool round"));

    let mut state = valid_state();
    state.branches[0].rounds.insert(
        1,
        RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: "impossible early stop".into(),
            calls: Vec::new(),
        },
    );
    assert!(corruption_message(&state).contains("only a completed branch"));
}

#[test]
fn refused_calls_never_count_as_executed() {
    let mut state = valid_state();
    let template = state.branches[0].rounds[0].calls[0].clone();
    state.branches[0].rounds[0].calls = (0..16)
        .map(|index| ToolCallRecord {
            id: format!("call-{index}"),
            ..template.clone()
        })
        .collect();
    state.branches[0].rounds[0].calls.push(ToolCallRecord {
        id: "call-refused".into(),
        refused: true,
        ..template.clone()
    });
    // Refused entries are persisted and included in the total, but do not
    // make this valid bounded history look like a corrupt transcript.
    writer_validate(&state).unwrap();

    let mut state = valid_state();
    state.branches[0].lifecycle = Lifecycle::Failed;
    state.branches[0].summary.clear();
    state.branches[0].error = "failed".into();
    // Long histories remain policy, not corruption; the writer maintains the
    // totals without imposing a round-count limit.
    state.branches[0].rounds = (0..64)
        .map(|index| RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: String::new(),
            calls: vec![ToolCallRecord {
                id: format!("round-{index}"),
                name: "read_file".into(),
                args: "{}".into(),
                ok: false,
                refused: false,
                result: String::new(),
                result_live: String::new(),
            }],
        })
        .collect();
    writer_validate(&state).unwrap();

    let mut state = valid_state();
    state.branches[0].rounds[0].calls[0].result = "r".repeat(crate::limits::MAX_TURN_OUTPUT_BYTES);
    writer_validate(&state).unwrap();
    state.branches[0].rounds[0].calls[0].result.push('r');
    assert!(corruption_message(&state).contains("tool results exceed"));

    let mut state = valid_state();
    let args_overhead = r#"{"x":""}"#.len();
    state.branches[0].rounds[0].calls[0].args = format!(
        "{{\"x\":\"{}\"}}",
        "a".repeat(crate::limits::MAX_TURN_ARGS_BYTES - args_overhead)
    );
    writer_validate(&state).unwrap();
    let insert_at = state.branches[0].rounds[0].calls[0].args.len() - 2;
    state.branches[0].rounds[0].calls[0]
        .args
        .insert(insert_at, 'a');
    assert!(corruption_message(&state).contains("tool arguments exceed"));
}

#[test]
fn prompt_summary_error_lease_and_lifecycle_fields_are_enforced() {
    let mut state = valid_state();
    state.branches[0].prompt = "p".repeat(MAX_PROMPT_BYTES + 1);
    state.branches[0].digest = crate::limits::prompt_digest(&state.branches[0].prompt);
    assert!(corruption_message(&state).contains("prompt exceeds"));

    let mut state = valid_state();
    state.branches[0].reserved_at = 2;
    state.branches[0].lease_expiry = 2;
    assert!(corruption_message(&state).contains("reservation lease"));

    // A terminal branch must not retain a live lease.
    let mut state = valid_state();
    state.branches[0].reserved_at = 1;
    state.branches[0].lease_expiry = 2;
    assert!(corruption_message(&state).contains("terminal branch retains"));

    // A pending branch must carry a live lease.
    let mut state = valid_state();
    state.branches[0].lifecycle = Lifecycle::Pending;
    state.branches[0].summary.clear();
    state.branches[0].rounds.clear();
    state.branches[0].owner = "owner".to_string();
    state.branches[0].reserved_at = 0;
    state.branches[0].lease_expiry = 0;
    assert!(corruption_message(&state).contains("invalid reservation lease"));

    let mut state = valid_state();
    state.branches[0].lifecycle = Lifecycle::Pending;
    state.branches[0].summary.clear();
    state.branches[0].rounds.clear();
    state.branches[0].owner = "o".repeat(MAX_RENDERED_FIELD_BYTES + 1);
    state.branches[0].reserved_at = 1;
    state.branches[0].lease_expiry = 2;
    assert!(corruption_message(&state).contains("owner token exceeds"));

    let mut state = valid_state();
    state.branches[0].lifecycle = Lifecycle::Failed;
    state.branches[0].summary.clear();
    state.branches[0].rounds.clear();
    state.branches[0].reserved_at = 0;
    state.branches[0].lease_expiry = 0;
    state.branches[0].error = "e".repeat(crate::redact::MAX_ERROR_TEXT_BYTES + 1);
    assert!(corruption_message(&state).contains("error exceeds"));
}

#[test]
fn validator_accepts_refused_unknown_tool_record() {
    let mut state = valid_state();
    let call = &mut state.branches[0].rounds[0].calls[0];
    call.name = "search_file_command".into();
    call.ok = false;
    call.refused = true;
    writer_validate(&state).unwrap();
}

#[test]
fn validator_accepts_charged_unknown_tool_failure() {
    let mut state = valid_state();
    let call = &mut state.branches[0].rounds[0].calls[0];
    call.name = "search_file_command".into();
    call.ok = false;
    call.refused = false;
    writer_validate(&state).unwrap();
}

fn reject_charged_tool_name(name: &str) {
    let mut state = valid_state();
    let call = &mut state.branches[0].rounds[0].calls[0];
    call.name = name.into();
    call.ok = false;
    call.refused = false;
    assert!(corruption_message(&state).contains("invalid tool name identifier"));
}

#[test]
fn persisted_charged_empty_tool_name_is_rejected() {
    reject_charged_tool_name("");
}

#[test]
fn persisted_charged_invocation_tool_name_is_rejected() {
    reject_charged_tool_name("<invoke name=run_shell_command>");
}

#[test]
fn persisted_charged_command_tool_name_is_rejected() {
    reject_charged_tool_name("run_shell_command;touch bypass");
}

#[test]
fn persisted_tool_name_grammar_applies_to_charged_and_refused_failures() {
    for refused in [false, true] {
        for name in ["", "tool name", "tool/name", "töol", "tool\n", "tool\0"] {
            let mut state = valid_state();
            let call = &mut state.branches[0].rounds[0].calls[0];
            call.name = name.into();
            call.ok = false;
            call.refused = refused;
            assert!(corruption_message(&state).contains("invalid tool name identifier"));
        }
        for name in [
            "Unknown-tool_09".into(),
            "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES),
        ] {
            let mut state = valid_state();
            let call = &mut state.branches[0].rounds[0].calls[0];
            call.name = name;
            call.ok = false;
            call.refused = refused;
            writer_validate(&state).unwrap();
            state.branches[0].rounds[0].calls[0].name =
                "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES + 1);
            assert!(corruption_message(&state).contains("tool name exceeds its byte cap"));
        }
    }
}

#[test]
fn stream_retry_records_reject_invalid_shape_and_prior_store_version() {
    for (round, retry, delay_ms) in [(0, 1, 250), (1, 0, 250), (1, 4, 2000), (1, 1, 251)] {
        let mut state = valid_state();
        state.branches[0].stream_retries.push(StreamRetryRecord {
            round,
            retry,
            delay_ms,
            events: 0,
        });
        assert!(state.validate().is_err());
    }
    let mut state = valid_state();
    state.version = 2;
    assert!(state.validate().is_err());
    let mut serialized = serde_json::to_value(valid_state()).unwrap();
    serialized["branches"][0]
        .as_object_mut()
        .unwrap()
        .remove("stream_retries");
    assert!(serde_json::from_value::<SessionState>(serialized).is_err());
}
