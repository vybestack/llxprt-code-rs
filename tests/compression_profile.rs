//! A `compression.profile` that cannot be used stops the run before a session exists.
use serde_json::{json, Value};
use std::process::Command;

fn run(summary_profile: Option<&str>) -> Value {
    let root = tempfile::tempdir().unwrap();
    let profiles = root.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    // Nothing listens on this port. A run that got as far as a send would fail as a model error.
    let session = json!({"provider":"openai","model":"m","ephemeralSettings":{
        "base-url":"http://127.0.0.1:9/v1","auth-key":"marker","context-limit":200000,
        "compression.profile":"writer",
    }});
    std::fs::write(profiles.join("main.json"), session.to_string()).unwrap();
    if let Some(text) = summary_profile {
        std::fs::write(profiles.join("writer.json"), text).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env_clear()
        .env("HOME", root.path())
        .env("LLXPRT_CONFIG_HOME", root.path())
        .args(["--profile", "main", "--session", "s", "-p", "hi", "--cwd"])
        .arg(root.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(!root.path().join("code-rs-sessions").exists());
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn an_unusable_summary_profile_is_a_startup_error() {
    // Only a loopback endpoint may go without a key.
    let no_key = json!({"provider":"openai","model":"m","ephemeralSettings":{
        "base-url":"https://models.invalid/v1",
    }})
    .to_string();
    for (case, profile) in [
        ("missing", None),
        ("malformed", Some("{")),
        ("without a key", Some(no_key.as_str())),
    ] {
        let envelope = run(profile);
        assert_eq!(envelope["error"]["code"], "compression-profile", "{case}");
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(
            message.contains("compression.profile \"writer\""),
            "{message}"
        );
    }
}
