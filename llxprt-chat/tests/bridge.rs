use llxprt_chat::bridge::{
    self, BoundedSink, ProcessOutcome, ToolsPolicy, TurnRequest, UiReply, WorkerEvent,
};
use llxprt_chat::chat::plugins::chat_registry;
use llxprt_chat::chat::reducer::{reduce, Action};
use llxprt_chat::chat::state::Effect;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

#[test]
fn registry_registers_only_implemented_actions() {
    let registry = chat_registry().expect("registry validates");
    for id in [
        "sessions",
        "inspect-last-prompt",
        "cancel-turn",
        "shortcuts",
        "jump-top",
        "jump-latest",
        "thinking",
        "queue-show",
        "queue-pause",
        "configure-status",
        "worktrees",
    ] {
        let action = registry
            .action(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert!(action.available, "{id} should be available");
    }
    for id in [
        "providers",
        "authentication",
        "profiles",
        "configure-model",
        "new-connection",
        "list-models",
    ] {
        let action = registry
            .action(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert!(action.available, "{id} should be available");
    }
    assert!(registry.action("switch-profile").is_none());
}

#[test]
fn submit_while_running_queues_and_completion_dispatches_head() {
    let registry = chat_registry().expect("registry");
    let mut state = llxprt_chat::chat::plugins::build_app_state(&registry, "glimmer-mi300x");
    let effects = reduce(
        &mut state,
        &registry,
        Action::TurnStarted {
            request_id: "r1".to_string(),
            prompt: "first".to_string(),
        },
    );
    assert!(effects.is_empty());
    state.chat.editor.insert("second");
    let effects = reduce(&mut state, &registry, Action::Submit);
    assert!(
        effects.is_empty(),
        "submit while running queues, no dispatch"
    );
    assert_eq!(state.chat.queue.len(), 1);
    assert_eq!(state.chat.queue[0].text, "second");
    let effects = reduce(
        &mut state,
        &registry,
        Action::TurnCompleted {
            request_id: "r1".to_string(),
            summary: "done".to_string(),
            session_id: Some("chat1".to_string()),
            branch_id: Some("b1".to_string()),
            turn: Some(1),
            attempt: Some(1),
            replayed: false,
        },
    );
    assert_eq!(state.chat.session_id.as_deref(), Some("chat1"));
    assert_eq!(state.chat.branch_id.as_deref(), Some("b1"));
    let saved = state.chat.reader.doc.window.back().expect("saved turn");
    assert_eq!(saved.branch, "b1");
    assert!(state.chat.queue.is_empty());
    assert_eq!(effects.len(), 1);
    match &effects[0] {
        Effect::DispatchTurn { prompt, .. } => assert_eq!(prompt, "second"),
        other => panic!("expected DispatchTurn, got {other:?}"),
    }
}

#[test]
fn turn_failed_preserves_prompt_for_explicit_recovery() {
    let registry = chat_registry().expect("registry");
    let mut state = llxprt_chat::chat::plugins::build_app_state(&registry, "glimmer-mi300x");
    let _ = reduce(
        &mut state,
        &registry,
        Action::TurnStarted {
            request_id: "r1".to_string(),
            prompt: "keep me".to_string(),
        },
    );
    let effects = reduce(
        &mut state,
        &registry,
        Action::TurnFailed {
            request_id: "r1".to_string(),
            code: "model".to_string(),
            message: "boom".to_string(),
            exit: 5,
        },
    );
    assert!(state.chat.running.is_none());
    assert!(state.chat.editor.text.is_empty());
    assert_eq!(state.chat.failed_prompt.as_deref(), Some("keep me"));
    assert!(matches!(effects.first(), Some(Effect::ShowError(_))));
}

#[test]
fn worker_events_accumulate_live_text_and_tools() {
    let registry = chat_registry().expect("registry");
    let mut state = llxprt_chat::chat::plugins::build_app_state(&registry, "glimmer-mi300x");
    let _ = reduce(
        &mut state,
        &registry,
        Action::TurnStarted {
            request_id: "r1".to_string(),
            prompt: "q".to_string(),
        },
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::WorkerEvent {
            request_id: "r1".to_string(),
            event: WorkerEvent::AssistantText {
                turn: 1,
                round: 1,
                text: "Hello".to_string(),
            },
        },
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::WorkerEvent {
            request_id: "r1".to_string(),
            event: WorkerEvent::ToolCall {
                turn: 1,
                round: 1,
                id: "c1".to_string(),
                name: "write_file".to_string(),
                args: "{}".to_string(),
            },
        },
    );
    let _ = reduce(
        &mut state,
        &registry,
        Action::WorkerEvent {
            request_id: "r9".to_string(),
            event: WorkerEvent::AssistantText {
                turn: 1,
                round: 1,
                text: "stale".to_string(),
            },
        },
    );
    let live = state.chat.reader.doc.live.as_ref().expect("live turn");
    assert_eq!(live.rounds[0].assistant.text, "Hello");
    assert_eq!(live.rounds[0].calls[0].name.as_deref(), Some("write_file"));
}

#[test]
fn parse_event_covers_all_transcript_shapes() {
    let e = bridge::parse_event(r#"{"type":"thinking","turn":2,"round":1,"text":"t"}"#);
    assert!(matches!(e, WorkerEvent::Thinking { .. }));
    let e = bridge::parse_event(
        r#"{"type":"tool_result","turn":2,"round":1,"id":"c1","ok":false,"refused":true,"result":"refused"}"#,
    );
    assert!(matches!(e, WorkerEvent::ToolResult { refused: true, .. }));
    let e = bridge::parse_event("not json");
    assert!(matches!(e, WorkerEvent::Warning(_)));
    let e = bridge::parse_event(r#"{"type":"mystery","turn":1}"#);
    assert!(matches!(e, WorkerEvent::Warning(_)));
}

#[test]
fn bounded_sink_keeps_tail_and_counts_drops() {
    let mut sink = BoundedSink::new(16);
    sink.push_line(b"0123456789abcdef");
    sink.push_line(b"fedcba9876543210");
    assert!(sink.dropped() > 0);
    let bytes = sink.into_bytes();
    assert!(bytes.len() <= 16);
}

#[test]
fn turn_request_serializes_tools_none_and_branch() {
    let request = TurnRequest::new(
        "r1".to_string(),
        "glimmer-mi300x".to_string(),
        PathBuf::from("/work"),
        "hi".to_string(),
        Some("chat1".to_string()),
        Some("b1".to_string()),
        false,
    );
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["op"], "turn.run");
    assert_eq!(value["tools"], "none");
    assert_eq!(value["branch"], "b1");
    assert!(value.get("localoauth").is_none());
    let mut native = request;
    native.tools = ToolsPolicy::Native;
    assert_eq!(serde_json::to_value(native).unwrap()["tools"], "native");
    let mut yolo = TurnRequest::new(
        "r2".into(),
        "p".into(),
        PathBuf::from("/work"),
        "hi".into(),
        None,
        None,
        false,
    );
    yolo.tools = ToolsPolicy::Yolo;
    assert_eq!(serde_json::to_value(yolo).unwrap()["tools"], "yolo");
}

#[test]
fn ui_reply_turn_result_decodes_envelope() {
    let reply: UiReply = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "r1", "ok": true,
        "data": {
            "session_id": "chat1", "turn": 3, "attempt": 1, "branch_id": "b2",
            "branch": true, "replayed": false, "summary": "answer",
            "tool_calls": 0, "declared_tool_calls": 0,
            "budget_exhausted": true, "retry_attempts": 0
        }
    }))
    .unwrap();
    let result = reply.turn_result().unwrap();
    assert_eq!(result.summary, "answer");
    assert_eq!(result.turn, Some(3));
    assert!(result.budget_exhausted);
}

fn script_worker(script: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "llxprt-script-worker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("script-worker");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

#[test]
fn run_process_drains_both_pipes_and_returns_reply() {
    let script = r#"#!/bin/sh
cat > /dev/null
printf '%s\n' '{"type":"thinking","turn":1,"round":1,"text":"hmm"}' >&2
printf '%s\n' '{"v":1,"id":"cap","ok":true,"data":{"ops":["capabilities","turn.run"]}}'
"#;
    let worker = script_worker(script);
    let outcome = bridge::run_process(
        &worker,
        &serde_json::json!({"v": 1, "id": "cap", "op": "capabilities"}),
    )
    .unwrap();
    assert_eq!(
        outcome.exit_code(),
        0,
        "stderr was {:?}",
        String::from_utf8_lossy(&outcome.stderr_bytes)
    );
    let reply = outcome.reply.unwrap();
    assert!(reply.ok);
    assert!(
        String::from_utf8_lossy(&outcome.stderr_bytes).contains("thinking"),
        "stderr_bytes was {:?}",
        String::from_utf8_lossy(&outcome.stderr_bytes)
    );
}

#[test]
fn run_process_bounds_oversized_stdout_and_reports_drops() {
    // One 2 MiB stray line exceeds FINAL_CAP; the sink keeps a
    // bounded tail and still leaves room for the reply line.
    let script = r#"#!/bin/sh
cat > /dev/null
python3 -c 'print("x" * 2097152)'
printf '%s\n' '{"v":1,"id":"cap","ok":true,"data":{}}'
"#;
    let worker = script_worker(script);
    let outcome = bridge::run_process(
        &worker,
        &serde_json::json!({"v": 1, "id": "cap", "op": "capabilities"}),
    )
    .unwrap();
    assert!(
        outcome.stdout_dropped > 0,
        "oversized stdout should drop bytes"
    );
    // Reply is the last line, still decodable.
    assert!(outcome.reply.unwrap().ok);
}

#[test]
fn spawn_turn_streams_events_and_cancels() {
    // `exec sleep` makes the killed pid the sleeper itself; a shell
    // wrapper would leave `sleep` holding the pipes after kill.
    let script = r#"#!/bin/sh
cat > /dev/null
printf '%s\n' '{"type":"assistant_text","turn":1,"round":1,"text":"partial"}' >&2
exec sleep 30
"#;
    let worker = script_worker(script);
    let (tx, rx) = std::sync::mpsc::channel();
    let handles: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<String, std::sync::Arc<bridge::TurnHandle>>>,
    > = std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
    let request = TurnRequest::new(
        "r1".to_string(),
        "glimmer-mi300x".to_string(),
        std::env::temp_dir(),
        "hi".to_string(),
        None,
        None,
        false,
    );
    bridge::spawn_turn(worker, request, tx, handles.clone()).unwrap();
    let first = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("event arrives before Done");
    assert!(matches!(
        first,
        bridge::BridgeMsg::Event {
            event: WorkerEvent::AssistantText { .. },
            ..
        }
    ));
    let handle = handles.lock().unwrap().get("r1").unwrap().clone();
    handle.cancel();
    let done = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("Done after cancel");
    assert!(matches!(done, bridge::BridgeMsg::Done { .. }));
}

#[test]
fn missing_profile_is_rejected_before_terminal() {
    // parse_args is private; the binary itself must exit 2 without a
    // PTY when --profile/--cwd are absent.
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-chat"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("--profile"));
}

#[test]
fn confirm_turn_rejects_exit_reply_and_identity_disagreements() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    let mk = |code: i32, reply: Option<UiReply>| ProcessOutcome {
        status: ExitStatus::from_raw(code << 8),
        reply,
        stderr_bytes: Vec::new(),
        stderr_dropped: 0,
        stdout_dropped: 0,
        stdout_error: None,
    };
    let good: UiReply = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "r1", "ok": true,
        "data": {"session_id": "s1", "branch_id": "b1", "summary": "ok", "turn": 1,
                 "attempt": 1, "tool_calls": 0, "declared_tool_calls": 0,
                 "budget_exhausted": false, "retry_attempts": 0}
    }))
    .unwrap();
    assert!(matches!(
        bridge::confirm_turn("r1", Some("s1"), &mk(0, Some(good.clone()))),
        bridge::TurnOutcome::Completed(_)
    ));
    assert!(matches!(
        bridge::confirm_turn("r1", Some("s1"), &mk(1, Some(good.clone()))),
        bridge::TurnOutcome::Uncertain { code, .. } if code == "exit_mismatch"
    ));
    assert!(matches!(
        bridge::confirm_turn("r2", Some("s1"), &mk(0, Some(good.clone()))),
        bridge::TurnOutcome::Uncertain { code, .. } if code == "id_mismatch"
    ));
    assert!(matches!(
        bridge::confirm_turn("r1", Some("other"), &mk(0, Some(good))),
        bridge::TurnOutcome::Uncertain { code, .. } if code == "session_mismatch"
    ));
    let rejected: UiReply = serde_json::from_value(serde_json::json!({
        "v": 1, "id": "r1", "ok": false,
        "error": {"code": "model", "message": "boom", "retryable": false, "exit": 5}
    }))
    .unwrap();
    assert!(matches!(
        bridge::confirm_turn("r1", None, &mk(5, Some(rejected))),
        bridge::TurnOutcome::Rejected { code, .. } if code == "model"
    ));
    assert!(matches!(
        bridge::confirm_turn("r1", None, &mk(0, None)),
        bridge::TurnOutcome::Uncertain { code, .. } if code == "no_reply"
    ));
}
