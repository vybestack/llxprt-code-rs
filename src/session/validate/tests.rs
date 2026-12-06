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

fn call(id: &str) -> ToolCallRecord {
    ToolCallRecord {
        id: id.into(),
        name: "read_file".into(),
        args: "{}".into(),
        ok: true,
        result: String::new(),
        result_live: String::new(),
        refused: false,
    }
}

fn round(assistant: &str, calls: Vec<ToolCallRecord>) -> RoundRecord {
    RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: assistant.into(),
        calls,
    }
}

fn completed(rounds: Vec<RoundRecord>, summary: &str) -> Result<SessionState, StoreError> {
    let mut state = pending_state();
    apply_round_event(
        &mut state,
        Event::BranchCompleted {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds,
            summary: summary.into(),
        },
    )?;
    Ok(state)
}

fn reject_completed(rounds: Vec<RoundRecord>, summary: &str, expected: &str) {
    let mut state = pending_state();
    match apply_round_event(
        &mut state,
        Event::BranchCompleted {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds,
            summary: summary.into(),
        },
    ) {
        Err(StoreError::Corrupt(message)) => assert!(message.contains(expected), "{message}"),
        other => panic!("expected corrupt state, got {other:?}"),
    }
    assert_eq!(state.branches[0].round_count, 0, "rejection is atomic");
    assert_eq!(state.branches[0].lifecycle, Lifecycle::Pending);
}

fn valid_rounds() -> Vec<RoundRecord> {
    vec![
        round("working", vec![call("call-1")]),
        round("done", vec![]),
    ]
}

#[test]
fn metadata_only_maximum_depth_branch_chain_validates_and_cycle_is_corrupt() {
    let mut state = SessionState::empty("max-depth");
    state.next_branch_seq = crate::session::MAX_BRANCHES as u64;
    state.round_count_total = crate::session::MAX_BRANCHES;
    let mut base = pending_state().branches.remove(0);
    base.lifecycle = Lifecycle::Completed;
    base.owner.clear();
    base.reserved_at = 0;
    base.lease_expiry = 0;
    base.round_count = 1;
    base.summary = "done".into();
    base.final_round_assistant_digest = Sha256::digest(b"done").into();
    state.branches = (0..crate::session::MAX_BRANCHES)
        .map(|index| {
            let mut branch = base.clone();
            branch.branch_id = format!("b{}", index + 1);
            branch.turn = (index as u32) + 1;
            branch.parent_branch = index
                .checked_sub(1)
                .map(|parent| format!("b{}", parent + 1));
            branch.parent_turn = index as u32;
            branch.parent_attempt = u32::from(index != 0);
            branch
        })
        .collect();
    state.validate().unwrap();

    let mut cycle = state.clone();
    cycle.branches[crate::session::MAX_BRANCHES - 1].parent_branch = Some("b1".into());
    assert!(matches!(cycle.validate(), Err(StoreError::Corrupt(_))));

    let mut over = state;
    let mut extra = base;
    extra.branch_id = format!("b{}", crate::session::MAX_BRANCHES + 1);
    extra.lifecycle = Lifecycle::Failed;
    extra.round_count = 0;
    extra.summary.clear();
    extra.error = "fixture failure".into();
    over.branches.push(extra);
    let too_many_branches = match over.validate() {
        Err(StoreError::Corrupt(message)) => message.contains("too many branches"),
        _ => false,
    };
    assert!(too_many_branches);
}

#[test]
fn writer_updates_and_validation_checks_running_totals() {
    fn has_total_error(result: Result<(), StoreError>) -> bool {
        match result {
            Err(StoreError::Corrupt(message)) => message.contains("session tool entry total"),
            _ => false,
        }
    }

    let mut state = pending_state();
    let mut first = round("working", vec![call("call-1")]);
    first.calls[0].ok = false;
    first.calls[0].result = "result".into();
    first.calls[0].result_live = "result".into();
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
            rounds: vec![round("done", vec![])],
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
    assert!(has_total_error(corrupt.validate()));
    let mut corrupt = state;
    corrupt.branches[0].tool_entry_count += 1;
    assert!(has_total_error(corrupt.validate()));
}

#[test]
fn persisted_tool_call_id_and_name_caps_are_enforced_while_replaying() {
    let mut oversized_id = call("ok");
    oversized_id.id = "i".repeat(crate::limits::MAX_TOOL_CALL_ID_BYTES + 1);
    reject_completed(
        vec![round("", vec![oversized_id]), round("done", vec![])],
        "done",
        "tool call id exceeds its byte cap",
    );

    let mut oversized_name = call("ok");
    oversized_name.name = "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES + 1);
    reject_completed(
        vec![round("", vec![oversized_name]), round("done", vec![])],
        "done",
        "tool name exceeds its byte cap",
    );
}

#[test]
fn mapped_response_aggregate_cap_is_enforced_while_replaying() {
    let call = call("call");
    let call_bytes = call.id.len() + call.name.len() + call.args.len();
    let too_large = round(
        &"a".repeat(crate::limits::MAX_RESPONSE_BYTES - call_bytes + 1),
        vec![call],
    );
    reject_completed(
        vec![too_large, round("done", vec![])],
        "done",
        "mapped response exceeds the model response byte cap",
    );
}

#[test]
fn unknown_tools_and_impossible_completed_transcripts_are_rejected() {
    let mut unknown = call("unknown-call");
    unknown.name = "unknown".into();
    reject_completed(
        vec![round("", vec![unknown]), round("done", vec![])],
        "done",
        "unknown tool name",
    );

    reject_completed(
        vec![round("working", vec![call("call-1")])],
        "working",
        "final no-tool round",
    );

    reject_completed(
        vec![
            round("working", vec![call("call-1")]),
            round("done", vec![]),
        ],
        "different",
        "final no-tool round",
    );

    reject_completed(
        vec![
            round("working", vec![call("call-1")]),
            round("impossible early stop", vec![]),
            round("done", vec![]),
        ],
        "done",
        "only a completed branch",
    );
}

#[test]
fn duplicate_tool_call_ids_within_a_replayed_batch_are_rejected() {
    reject_completed(
        vec![
            round("", vec![call("duplicate")]),
            round("", vec![call("duplicate")]),
            round("done", vec![]),
        ],
        "done",
        "duplicate tool call id",
    );
}

#[test]
fn refused_calls_never_count_as_executed_and_long_histories_are_allowed() {
    let mut calls: Vec<_> = (0..16)
        .map(|index| call(&format!("call-{index}")))
        .collect();
    for call in &mut calls {
        call.ok = false;
        call.refused = true;
        call.result.clear();
        call.result_live.clear();
    }
    let mut rounds = vec![round("", calls), round("done", vec![])];
    let state = completed(rounds.clone(), "done").unwrap();
    assert_eq!(state.tool_entry_count, 16);

    rounds = (0..64)
        .map(|index| {
            round(
                &format!("narration-{index}"),
                vec![call(&format!("id-{index}"))],
            )
        })
        .collect();
    rounds.push(round("done", vec![]));
    let state = completed(rounds, "done").unwrap();
    assert_eq!(state.branches[0].round_count, 65);
}

#[test]
fn tool_result_argument_and_assistant_totals_are_bounded() {
    let mut output = call("output");
    output.result = "r".repeat(crate::limits::MAX_TURN_OUTPUT_BYTES + 1);
    output.result_live = output.result.clone();
    reject_completed(
        vec![round("", vec![output]), round("done", vec![])],
        "done",
        "tool results exceed",
    );

    let mut args = call("args");
    let overhead = r#"{"x":""}"#.len();
    args.args = format!(
        "{{\"x\":\"{}\"}}",
        "a".repeat(crate::limits::MAX_TURN_ARGS_BYTES - overhead + 1)
    );
    reject_completed(
        vec![round("", vec![args]), round("done", vec![])],
        "done",
        "tool arguments exceed",
    );

    reject_completed(
        vec![
            round(
                &"a".repeat(crate::limits::MAX_TURN_ASSISTANT_BYTES + 1),
                vec![],
            ),
            round("done", vec![]),
        ],
        "done",
        "assistant text exceeds",
    );
}

#[test]
fn valid_history_and_failed_terminal_events_update_only_aggregate_metadata() {
    let state = completed(valid_rounds(), "done").unwrap();
    assert_eq!(state.branches[0].round_count, 2);
    assert_ne!(state.branches[0].final_round_assistant_digest, [0; 32]);
    assert!(state.branches[0].summary == "done");

    let mut state = pending_state();
    apply_round_event(
        &mut state,
        Event::BranchFailed {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![round("last", vec![call("call")])],
            error: "failed".into(),
        },
    )
    .unwrap();
    assert_eq!(state.branches[0].lifecycle, Lifecycle::Failed);
    assert_eq!(state.branches[0].round_count, 1);
    assert_eq!(state.tool_entry_count, 1);
}

#[test]
fn branch_metadata_invariants_remain_checked_without_resident_rounds() {
    let mut state = completed(valid_rounds(), "done").unwrap();
    state.branches[0].owner = "o".repeat(MAX_RENDERED_FIELD_BYTES + 1);
    let invalid_owner = match state.validate() {
        Err(StoreError::Corrupt(message)) => message.contains("owner"),
        _ => false,
    };
    assert!(invalid_owner);

    let mut state = completed(valid_rounds(), "done").unwrap();
    state.branches[0].round_count += 1;
    let invalid_round_total = match state.validate() {
        Err(StoreError::Corrupt(message)) => message.contains("round total"),
        _ => false,
    };
    assert!(invalid_round_total);
}

#[test]
fn checkpoint_rejects_invalid_intermediate_round_without_mutating_state() {
    let mut state = pending_state();
    let error = apply_round_event(
        &mut state,
        Event::Checkpoint {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![round("narration without calls", vec![])],
            lease_expiry: 3,
        },
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("only a completed branch may have a final no-tool round"));
    assert_eq!(state.branches[0].round_count, 0);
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
            rounds: vec![round("working", calls)],
            lease_expiry: 3,
        },
    )
    .unwrap_err();
    assert!(error.to_string().contains("too many tool entries"));
    assert_eq!(state.tool_entry_count, 0);
    assert_eq!(state.branches[0].round_count, 0);
}

#[test]
fn refused_calls_never_count_as_executed() {
    let mut calls = (0..16)
        .map(|index| call(&format!("call-{index}")))
        .collect::<Vec<_>>();
    let mut refused = call("call-refused");
    refused.refused = true;
    calls.push(refused);
    // Refused entries are persisted and included in the total, but do not
    // make this valid bounded history look like a corrupt transcript.
    completed(vec![round("working", calls), round("done", vec![])], "done").unwrap();

    let mut state = pending_state();
    let rounds = (0..64)
        .map(|index| {
            let mut tool_call = call(&format!("round-{index}"));
            tool_call.ok = false;
            round("", vec![tool_call])
        })
        .collect();
    apply_round_event(
        &mut state,
        Event::BranchFailed {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds,
            error: "failed".into(),
        },
    )
    .unwrap();

    let mut max_result = call("call-1");
    max_result.result = "r".repeat(crate::limits::MAX_TURN_OUTPUT_BYTES);
    completed(
        vec![
            round("working", vec![max_result.clone()]),
            round("done", vec![]),
        ],
        "done",
    )
    .unwrap();
    max_result.result.push('r');
    reject_completed(
        vec![round("working", vec![max_result]), round("done", vec![])],
        "done",
        "tool results exceed",
    );

    let args_overhead = r#"{"x":""}"#.len();
    let mut max_args = call("call-1");
    max_args.args = format!(
        "{{\"x\":\"{}\"}}",
        "a".repeat(crate::limits::MAX_TURN_ARGS_BYTES - args_overhead)
    );
    completed(
        vec![
            round("working", vec![max_args.clone()]),
            round("done", vec![]),
        ],
        "done",
    )
    .unwrap();
    let insert_at = max_args.args.len() - 2;
    max_args.args.insert(insert_at, 'a');
    reject_completed(
        vec![round("working", vec![max_args]), round("done", vec![])],
        "done",
        "tool arguments exceed",
    );
}

#[test]
fn prompt_summary_error_lease_and_lifecycle_fields_are_enforced() {
    fn has_corrupt_message(result: Result<(), StoreError>, expected: &str) -> bool {
        match result {
            Err(StoreError::Corrupt(message)) => message.contains(expected),
            _ => false,
        }
    }

    let mut state = completed(valid_rounds(), "done").unwrap();
    state.branches[0].prompt = "p".repeat(MAX_PROMPT_BYTES + 1);
    state.branches[0].digest = crate::limits::prompt_digest(&state.branches[0].prompt);
    assert!(has_corrupt_message(state.validate(), "prompt exceeds"));

    let mut state = completed(valid_rounds(), "done").unwrap();
    state.branches[0].reserved_at = 2;
    state.branches[0].lease_expiry = 2;
    assert!(has_corrupt_message(state.validate(), "reservation lease"));

    // A terminal branch must not retain a live lease.
    let mut state = completed(valid_rounds(), "done").unwrap();
    state.branches[0].reserved_at = 1;
    state.branches[0].lease_expiry = 2;
    assert!(has_corrupt_message(
        state.validate(),
        "terminal branch retains"
    ));

    // A pending branch must carry a live lease.
    let mut state = pending_state();
    state.branches[0].reserved_at = 0;
    state.branches[0].lease_expiry = 0;
    assert!(has_corrupt_message(
        state.validate(),
        "invalid reservation lease"
    ));

    let mut state = pending_state();
    state.branches[0].owner = "o".repeat(MAX_RENDERED_FIELD_BYTES + 1);
    assert!(has_corrupt_message(state.validate(), "owner token exceeds"));

    let mut state = pending_state();
    match apply_round_event(
        &mut state,
        Event::BranchFailed {
            branch_id: "b1".into(),
            owner: "writer".into(),
            rounds: vec![],
            error: "e".repeat(crate::redact::MAX_ERROR_TEXT_BYTES + 1),
        },
    ) {
        Err(StoreError::Corrupt(message)) => assert!(message.contains("error exceeds")),
        other => panic!("expected corrupt state, got {other:?}"),
    }
}

#[test]
fn validator_accepts_refused_unknown_tool_record() {
    let mut unknown = call("call-1");
    unknown.name = "search_file_command".into();
    unknown.ok = false;
    unknown.refused = true;
    completed(
        vec![round("working", vec![unknown]), round("done", vec![])],
        "done",
    )
    .unwrap();
}

#[test]
fn validator_accepts_charged_unknown_tool_failure() {
    let mut unknown = call("call-1");
    unknown.name = "search_file_command".into();
    unknown.ok = false;
    unknown.refused = false;
    completed(
        vec![round("working", vec![unknown]), round("done", vec![])],
        "done",
    )
    .unwrap();
}

fn reject_charged_tool_name(name: &str) {
    let mut tool_call = call("call-1");
    tool_call.name = name.into();
    tool_call.ok = false;
    tool_call.refused = false;
    reject_completed(
        vec![round("working", vec![tool_call]), round("done", vec![])],
        "done",
        "invalid tool name identifier",
    );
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
            let mut tool_call = call("call-1");
            tool_call.name = name.into();
            tool_call.ok = false;
            tool_call.refused = refused;
            reject_completed(
                vec![round("working", vec![tool_call]), round("done", vec![])],
                "done",
                "invalid tool name identifier",
            );
        }
        for name in [
            "Unknown-tool_09".into(),
            "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES),
        ] {
            let mut tool_call = call("call-1");
            tool_call.name = name;
            tool_call.ok = false;
            tool_call.refused = refused;
            completed(
                vec![round("working", vec![tool_call]), round("done", vec![])],
                "done",
            )
            .unwrap();
            let mut too_long = call("call-1");
            too_long.name = "n".repeat(crate::limits::MAX_TOOL_NAME_BYTES + 1);
            too_long.ok = false;
            too_long.refused = refused;
            reject_completed(
                vec![round("working", vec![too_long]), round("done", vec![])],
                "done",
                "tool name exceeds its byte cap",
            );
        }
    }
}

#[test]
fn stream_retry_records_reject_invalid_shape_and_prior_store_version() {
    for (round_index, retry, delay_ms) in [(0, 1, 250), (1, 0, 250), (1, 4, 2000), (1, 1, 251)] {
        let mut state = completed(valid_rounds(), "done").unwrap();
        state.branches[0].stream_retries.push(StreamRetryRecord {
            round: round_index,
            retry,
            delay_ms,
            events: 0,
        });
        assert!(state.validate().is_err());
    }
    let mut state = completed(valid_rounds(), "done").unwrap();
    state.version = 2;
    assert!(state.validate().is_err());
    let mut serialized = serde_json::to_value(completed(valid_rounds(), "done").unwrap()).unwrap();
    serialized["branches"][0]
        .as_object_mut()
        .unwrap()
        .remove("stream_retries");
    assert!(serde_json::from_value::<SessionState>(serialized).is_err());
}
