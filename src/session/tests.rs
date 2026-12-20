#[test]
fn fresh_session_ids_are_distinct_and_valid() {
    let first = super::SessionId::fresh();
    let second = super::SessionId::fresh();
    assert_ne!(first.id, second.id);
    assert_eq!(super::SessionId::parse(&first.id).unwrap().id, first.id);
    assert_eq!(super::SessionId::parse(&second.id).unwrap().id, second.id);
}

use super::*;

#[test]
fn session_entries_reject_symlinks_and_special_files_without_blocking() {
    use std::os::unix::ffi::OsStrExt as _;

    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    std::fs::write(root.path().join("regular"), "value").unwrap();
    std::os::unix::fs::symlink("regular", root.path().join("link")).unwrap();
    assert!(open_regular_at(&dir, "link", libc::O_RDONLY, 0).is_err());

    let fifo = root.path().join("fifo");
    let name = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    assert!(open_regular_at(&dir, "fifo", libc::O_RDONLY, 0).is_err());
    assert!(open_regular_at(&dir, ".", libc::O_RDONLY, 0).is_err());
}

#[test]
fn tool_call_record_durable_form_omits_result_live() {
    let record = ToolCallRecord {
        id: "call-1".to_string(),
        name: "read_file".to_string(),
        args: "{}".to_string(),
        ok: true,
        refused: false,
        result: "persisted-result".to_string(),
        result_live: "live-bytes".to_string(),
    };

    let json = serde_json::to_string(&record).unwrap();
    assert!(!json.contains("result_live"));
    assert!(json.contains("persisted-result"));

    let reloaded: ToolCallRecord = serde_json::from_str(&json).unwrap();
    assert_eq!(reloaded.result, "persisted-result");
    assert_eq!(reloaded.result_live, "");
}

#[test]
fn tool_call_record_debug_omits_live_payload_in_embedded_round() {
    let live_secret = "live-payload-must-not-appear";
    let round = RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: "assistant".to_string(),
        calls: vec![ToolCallRecord {
            id: "call-1".to_string(),
            name: "read_file".to_string(),
            args: "{}".to_string(),
            ok: true,
            refused: false,
            result: "CTXDIGEST v1 tool=read_file".to_string(),
            result_live: live_secret.to_string(),
        }],
    };

    let call_debug = format!("{:?}", round.calls[0]);
    let embedded_debug = format!("{round:?}");
    for debug in [&call_debug, &embedded_debug] {
        assert!(
            !debug.contains(live_secret),
            "Debug must not expose a live provider payload: {debug}"
        );
        assert!(debug.contains("result_live_len"));
        assert!(debug.contains("CTXDIGEST v1"));
    }
}

mod telemetry_roundtrip;

fn completed_view() -> SessionState {
    use crate::log_fixture::Fixture;
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
    let request = store
        .start_request(None, None, "inspect", root.path())
        .unwrap();
    let answer = RoundRecord {
        thinking: String::new(),
        continuation: None,
        assistant: "done".into(),
        calls: Vec::new(),
    };
    store.finish(&request, "done", &[answer]).unwrap();
    let state = store.snapshot().unwrap();
    state.validate().unwrap();
    state
}

#[test]
fn maximum_depth_chain_validates_but_cycles_and_duplicate_ids_do_not() {
    let mut state = completed_view();
    let base = state.branches.remove(0);
    state.next_branch_seq = MAX_BRANCHES as u64;
    state.round_count_total = MAX_BRANCHES;
    for index in 0..MAX_BRANCHES {
        state.branches.push(BranchRecord {
            branch_id: format!("b{}", index + 1),
            turn: index as u32 + 1,
            parent_branch: (index != 0).then(|| format!("b{index}")),
            parent_turn: index as u32,
            parent_attempt: u32::from(index != 0),
            ..base.clone()
        });
    }
    state.validate().unwrap();
    state.branches[0].parent_branch = Some(format!("b{MAX_BRANCHES}"));
    assert!(matches!(state.validate(), Err(StoreError::Corrupt(_))));
    state.branches[0] = base.clone();
    state.branches.push(base.clone());
    assert!(state
        .validate()
        .unwrap_err()
        .to_string()
        .contains("too many branches"));
    state.branches.remove(MAX_BRANCHES - 1);
    assert!(state
        .validate()
        .unwrap_err()
        .to_string()
        .contains("duplicate"));
}

#[test]
fn inspection_rejects_inconsistent_totals_bounds_and_lifecycle_fields() {
    let view = completed_view();
    let reject = |change: fn(&mut BranchRecord)| {
        let mut state = view.clone();
        change(&mut state.branches[0]);
        assert!(matches!(state.validate(), Err(StoreError::Corrupt(_))));
    };
    reject(|b| b.tool_entry_count = 1);
    reject(|b| b.tool_entry_count = MAX_TOOL_ENTRIES + 1);
    reject(|b| b.round_count += 1);
    reject(|b| b.attempt = 0);
    reject(|b| b.turn = 0);
    reject(|b| b.prompt.push('!'));
    reject(|b| {
        b.prompt = "p".repeat(MAX_PROMPT_BYTES + 1);
        b.digest = crate::limits::prompt_digest(&b.prompt);
    });
    reject(|b| b.argument_bytes = crate::limits::MAX_TURN_ARGS_BYTES + 1);
    reject(|b| b.assistant_bytes = crate::limits::MAX_TURN_ASSISTANT_BYTES + 1);
    reject(|b| b.result_bytes = crate::limits::MAX_TURN_OUTPUT_BYTES + 1);
    reject(|b| b.final_round_has_calls = true);
    reject(|b| b.summary.push('!'));
    reject(|b| b.error = "failed".into());
    reject(|b| b.lifecycle = Lifecycle::Pending);
    reject(|b| b.lifecycle = Lifecycle::Interrupted);
    reject(|b| b.lifecycle = Lifecycle::Failed);
    reject(|b| {
        b.lifecycle = Lifecycle::Failed;
        b.summary.clear();
        b.error = "e".repeat(crate::redact::MAX_ERROR_TEXT_BYTES + 1);
    });
}

#[test]
fn stream_retry_records_reject_invalid_shape_and_prior_store_version() {
    for (round_index, retry, delay_ms) in [(0, 1, 250), (1, 0, 250), (1, 4, 2000), (1, 1, 251)] {
        let mut state = completed_view();
        state.branches[0].stream_retries.push(StreamRetryRecord {
            round: round_index,
            retry,
            delay_ms,
            events: 0,
        });
        assert!(state.validate().is_err());
    }
    let mut state = completed_view();
    state.version = 2;
    assert!(state.validate().is_err());
    let mut serialized = serde_json::to_value(completed_view()).unwrap();
    serialized["branches"][0]
        .as_object_mut()
        .unwrap()
        .remove("stream_retries");
    assert!(serde_json::from_value::<SessionState>(serialized).is_err());
}
