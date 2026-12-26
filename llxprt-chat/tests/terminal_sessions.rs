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
    t.shows("/elsewhere");
    t.send(b"other\r");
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
