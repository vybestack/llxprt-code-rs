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
    t.shows("Tab chat");
    t.send(b"\r\tsessions\r");
    t.shows("+ New session");
    t.send(b"new session\r");
    t.until("child composer focused", |screen| {
        screen.text().contains("Tab Projects")
            && screen.text().contains("chat-")
            && !screen.text().contains("lead draft")
    });
    t.send(b"child prompt\r");
    t.shows("short reply");
    t.settle();
    t.send(b"\tsessions\r");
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
    t.shows("▾ Demo Name");
    t.shows("Tab chat");
    t.quit();
}

#[test]
fn unavailable_model_offers_profile_and_prompt_recovery_without_resending() {
    let mut t = Pty::spawn(Launch {
        args: vec!["--project".into(), "Demo".into()],
        env: vec![
            (
                "TEST_TURN_ERROR".into(),
                "provider_code=model_not_found; status=400".into(),
            ),
            (
                "TEST_PROFILES".into(),
                r#"[{"name":"fallback","revision":8,"model":"alternate"}]"#.into(),
            ),
        ],
        size: (110, 27),
        ..Launch::default()
    });
    t.shows("Tab chat");
    t.send(b"\rmy work\r");
    t.shows("model_not_found");
    t.shows("Recover failed prompt");
    t.send(b"\t\x0bprofiles\r");
    t.shows("fallback · alternate");
    t.send(b"\r");
    t.shows("fallback / alternate");
    t.send(b"\x0brecover failed\r");
    t.shows("my work");
    t.send(b"\t");
    t.shows("Tab chat");
    assert_eq!(t.prompts(), ["my work"]);
    t.send(b"\t\x03");
    t.settle();
    t.quit();
}

#[test]
fn restart_opens_the_project_coordinator_without_creating_a_spare_session() {
    let workspace = tempfile::tempdir().unwrap();
    let launch = || Launch {
        args: vec![
            "--project".into(),
            "Demo".into(),
            "--cwd".into(),
            workspace.path().display().to_string(),
        ],
        env: vec![(
            "LLXPRT_CONFIG_HOME".into(),
            workspace.path().join("prefs").display().to_string(),
        )],
        size: (122, 26),
        ..Launch::default()
    };
    let mut t = Pty::spawn(launch());
    t.shows("Tab chat");
    t.send(b"\rplan\r");
    t.shows("short reply");
    let coordinator = t.turn_sessions()[0].clone();
    t.send(b"\tnew project\r");
    t.shows("Project name");
    t.send(b"Release\r");
    t.shows("▾ Release");
    t.send(b"test release\r");
    t.shows("short reply");
    let second = t.turn_sessions()[1].clone();
    assert_ne!(second, coordinator);
    t.quit();
    let mut t = Pty::spawn(launch());
    t.shows("▾ Demo");
    t.shows("▸ Release");
    assert!(
        t.screen().row(0).contains("Demo · Coordinator"),
        "{}",
        t.screen().text()
    );
    t.send(b"sessions\r");
    t.shows("+ New session");
    assert_eq!(t.screen().text().matches("chat-").count(), 1);
    assert!(t.screen().text().contains(&coordinator));
    t.send(b"\x1b");
    t.until("Projects focused after Esc", |f| {
        f.text().contains("Enter open · Tab chat") && !f.text().contains("Sessions · Demo")
    });
    t.send(b"release\r");
    t.shows("Release · Coordinator");
    assert!(t.prompts().is_empty());
    t.send(b"continue\r");
    t.shows("short reply");
    assert_eq!(t.turn_sessions(), [second]);
    t.quit();
}

#[test]
fn distinct_profile_targets_are_visible_after_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let launch = || {
        let profiles = serde_json::json!([
            {"name":"fixture","revision":1,"model":"first-model"},
            {"name":"developer","revision":5,"model":"second-model"}
        ]);
        Launch {
            args: vec![
                "--project".into(),
                "Demo".into(),
                "--cwd".into(),
                root.path().display().to_string(),
            ],
            env: vec![
                (
                    "LLXPRT_CONFIG_HOME".into(),
                    root.path().join("prefs").display().to_string(),
                ),
                ("TEST_PROFILES".into(), profiles.to_string()),
            ],
            size: (132, 26),
            ..Launch::default()
        }
    };
    let mut t = Pty::spawn(launch());
    t.shows("Tab chat");
    t.send(b"\rspec\r");
    t.shows("short reply");
    t.send(b"\tsessions\r");
    t.shows("+ New session");
    t.send(b"new session\r");
    t.shows("Tab Projects");
    t.send(b"\x0bprofiles\r");
    t.shows("developer · second-model");
    t.send(b"developer\r");
    t.shows("developer / second-model");
    t.send(b"implement\r");
    t.shows("short reply");
    let targets = t.turn_sessions();
    assert_eq!(t.turn_fields("profile"), ["fixture", "developer"]);
    assert_eq!(
        t.turn_values("profile_revision"),
        [serde_json::json!(1), serde_json::json!(5)]
    );
    t.quit();
    let mut t = Pty::spawn(launch());
    t.shows("Tab chat");
    assert!(
        t.screen().row(0).contains("fixture / first-model"),
        "{}",
        t.screen().text()
    );
    t.send(b"sessions\r");
    t.shows("+ New session");
    t.send(format!("{}\r", targets[1]).as_bytes());
    t.shows("developer / second-model");
    assert!(t.prompts().is_empty());
    t.send(b"continue\r");
    t.shows("short reply");
    assert_eq!(t.turn_fields("profile"), ["developer"]);
    assert_eq!(t.turn_sessions()[0], targets[1]);
    assert_eq!(t.turn_values("profile_revision"), [serde_json::json!(5)]);
    t.send(b"\t\r");
    t.shows("fixture / first-model");
    t.send(b"more planning\r");
    t.wait_prompts(2);
    assert_eq!(t.turn_sessions(), [targets[1].clone(), targets[0].clone()]);
    assert_eq!(
        t.turn_values("profile_revision"),
        [serde_json::json!(5), serde_json::json!(1)]
    );
    t.settle();
    t.quit();
}
