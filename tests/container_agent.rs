//! `--container` behavior observable through the built CLI without a model:
//! selector refusals happen before any provider request.
//!
//! The `runtime` cases are opt-in. They drive the real CLI, `llxprt-env`,
//! worker and shell; only the provider reply bytes are fixed, served on
//! loopback. Build the `llxprt-env` binary into the same target directory,
//! point `LLXPRT_WORKER_BIN` at a Linux worker and set
//! `LLXPRT_AGENT_DOCKER_TESTS=1` or `LLXPRT_AGENT_PODMAN_TESTS=1`.

use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::process::Command;

#[path = "container_agent/runtime.rs"]
mod runtime;

fn run(config: &Path, home: &Path, cwd: &Path, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
    let profile = config.join("profile.json");
    // Port 9 (discard) refuses connections: reaching the model would fail
    // differently from the refusals asserted here.
    std::fs::write(
        &profile,
        r#"{"version":1,"provider":"openai","model":"unused",
            "ephemeralSettings":{"base-url":"http://127.0.0.1:9/v1","auth-key":"unused"}}"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", config)
        .env("HOME", home)
        .args(["--profile-load"])
        .arg(&profile)
        .args(["--session", "bound", "--cwd"])
        .arg(cwd)
        .args(["-p", "hello"])
        .args(extra)
        .output()
        .expect("run the CLI");
    let envelope = serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not one JSON object ({error}): {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), envelope)
}

#[test]
fn unregistered_environment_fails_before_the_model_without_local_fallback() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let (code, envelope) = run(&root, &root, &root, &["--container", "missing"]);
    assert_eq!(code, Some(3), "{envelope}");
    assert_eq!(envelope["error"]["code"], "container-attach");
}

#[test]
fn malformed_selector_is_a_usage_error() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let (code, envelope) = run(&root, &root, &root, &["--container", "Review"]);
    assert_eq!(code, Some(2), "{envelope}");
    assert_eq!(envelope["error"]["code"], "usage");
}

/// A failed attach still journals the binding, and later requests cannot
/// move the session elsewhere. The record names no real container, so no
/// runtime resource is involved.
#[test]
fn a_bound_session_refuses_another_mode_name_or_generation() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let registry = root.join(".config/llxprt-env");
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(&registry).unwrap();
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o700)).unwrap();
    let register = |name: &str, generation: &str| {
        let record = serde_json::json!({
            "version": 1, "name": name, "generation": generation, "container_id": "absent",
            "worker_build": "absent", "protocol": llxprt_tool_wire::PROTOCOL_VERSION, "grants": [],
        });
        let path = registry.join(format!("{name}.json"));
        std::fs::write(&path, record.to_string()).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let lease = registry.join(format!("{name}.lease"));
        if lease.exists() {
            return;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(lease)
            .unwrap();
    };
    register("first", "gen-1");
    register("second", "gen-1");
    let request = |extra: &[&str]| {
        let (code, envelope) = run(&root, &root, &root, extra);
        (code, envelope["error"]["code"].as_str().map(str::to_owned))
    };
    let mismatch = (Some(4), Some("container-mismatch".to_owned()));

    let attach = (Some(3), Some("container-attach".to_owned()));
    assert_eq!(request(&["--container", "first"]), attach);
    assert_eq!(request(&[]), mismatch);
    assert_eq!(request(&["--container", "second"]), mismatch);
    register("first", "gen-2");
    assert_eq!(request(&["--container", "first"]), mismatch);
}

#[test]
fn container_selector_is_only_for_agent_turns() {
    let scratch = tempfile::tempdir().unwrap();
    for mode in ["--print-config", "--oauth-login"] {
        let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .env_clear()
            .env("HOME", scratch.path())
            .args([mode, "--container", "review"])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        let envelope: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(envelope["error"]["code"], "usage");
    }
    assert_eq!(scratch.path().read_dir().unwrap().count(), 0);
}
