//! Launch and picker behavior at the real terminal/worker boundary.
#![cfg(unix)]
mod pty;
use pty::{Launch, Pty};

#[test]
fn fresh_id_is_stable_per_launch_and_continue_handles_empty_workspace() {
    let mut first = Pty::start(Launch::default());
    first.send(b"one\r");
    first.shows("short reply");
    first.send(b"two\r");
    first.wait_prompts(2);
    let ids = first.turn_sessions();
    assert!(ids[0].starts_with("chat-"));
    assert_eq!(ids[0], ids[1]);
    first.settle();
    first.quit();
    let mut next = Pty::start(Launch {
        args: vec!["--continue".into()],
        ..Launch::default()
    });
    next.shows("No session here");
    next.send(b"three\r");
    next.shows("short reply");
    assert_ne!(next.turn_sessions()[0], ids[0]);
    next.quit();
}

#[test]
fn continue_selects_local_and_foreign_picker_choice_does_not_switch() {
    let items = serde_json::json!([
        {"id":"default","matches_workspace":true,"branch_heads":[]},
        {"id":"other","matches_workspace":false,"branch_heads":[],"workspace_error":"Pinned to /elsewhere. Choose New chat."}
    ]);
    let mut t = Pty::start(Launch {
        args: vec!["--continue".into()],
        env: vec![("TEST_SESSIONS".into(), items.to_string())],
        ..Launch::default()
    });
    t.send(b"\x0bsessions\r");
    t.shows("Show other sessions");
    assert!(!t.screen().text().contains("/elsewhere"));
    t.send(b"show other\r");
    t.shows("/elsewhere");
    t.send(b"other\r");
    t.shows("Cannot open this session here");
    t.settle();
    assert!(!t.screen().text().contains("Switch to other"));
    t.send(b"\x1b\x1b");
    t.settle();
    t.send(b"still local\r");
    t.shows("short reply");
    assert_eq!(t.turn_sessions(), ["default"]);
    t.quit();
}

#[test]
fn conflicting_launch_flags_fail_before_opening_terminal() {
    let mut t = Pty::spawn(Launch {
        args: vec!["--continue".into(), "--session".into(), "default".into()],
        ..Launch::default()
    });
    assert!(!t.exit().success());
    assert!(t.stderr().contains("cannot be combined"));
}

#[test]
fn named_session_error_wraps_long_workspace_and_recovery_at_80_columns() {
    let message = format!(
        "Session is pinned to /{}project. Choose New chat or relaunch with --cwd /project.",
        "nested/".repeat(17)
    );
    let mut t = Pty::start(Launch {
        args: vec!["--session".into(), "default".into()],
        env: vec![("TEST_TURN_ERROR".into(), message)],
        ..Launch::default()
    });
    t.send(b"one\r");
    t.shows("--cwd");
    assert!(t.screen().text().contains("/project"));
    t.quit();
}

#[test]
fn continue_reports_a_busy_session_instead_of_starting_fresh() {
    let states = serde_json::json!([{"id":"default","status":"busy","reason":"session is in use"}]);
    let mut t = Pty::spawn(Launch {
        args: vec!["--continue".into()],
        env: vec![("TEST_SESSION_STATES".into(), states.to_string())],
        ..Launch::default()
    });
    assert!(!t.exit().success());
    assert!(t.stderr().contains("default is busy"));
}

#[test]
fn workbench_switches_real_dispatch_targets_and_keeps_drafts_private() {
    let mut t = Pty::start(Launch {
        args: vec!["--session".into(), "lead-session".into()],
        size: (118, 32),
        ..Launch::default()
    });
    t.send(b"lead draft\x0bprojects\r");
    t.shows("Use as coordinator");
    t.send(b"\r\x02new\r");
    t.shows("chat-");
    assert!(!t.screen().text().contains("lead draft"));
    t.send(b"child prompt\r");
    t.shows("short reply");
    t.settle();
    t.send(b"\x02sessions\r");
    t.shows("Coordinator · lead-session");
    t.send(b"lead-session\r");
    t.shows("lead draft");
    t.send(b"\r");
    t.wait_prompts(2);
    let ids = t.turn_sessions();
    assert!(ids[0].starts_with("chat-"));
    assert_eq!(ids[1], "lead-session");
    t.settle();
    t.quit();
}

#[test]
fn project_flag_opens_named_navigation_without_environment_settings() {
    let mut t = Pty::spawn(Launch {
        args: vec!["--project".into(), "Demo Name".into()],
        size: (112, 30),
        ..Launch::default()
    });
    t.shows("Projects · Demo Name");
    t.shows("Use as coordinator");
    t.quit();
}
