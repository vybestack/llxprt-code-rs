//! Exercise publication through the compiled CLI, including a cold follow-up.
mod compaction_output;
#[path = "compaction_output/fixture.rs"]
mod fixture;
#[path = "../src/test_loopback.rs"]
mod loopback;
use fixture::Fixture;
use llxprt_code_rs::session::{SessionId, SessionStore, StoreError};
use serde_json::Value;
use std::{fs, path::Path, process::Command};

fn transcript(root: &Path, args: &[&str], code: i32) -> Value {
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .args(["transcript", "--session", "effective-native", "--json"])
        .args(args)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(code),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
fn open(root: &Path) -> Result<SessionStore, StoreError> {
    SessionStore::load_at(&SessionId::parse("effective-native").unwrap(), root)
}
/// Turn 1 sends six requests: three reads, edit, test and the final text.
const TURN_ONE: usize = 6;
fn pressure(f: Fixture) -> (Fixture, SessionStore, String) {
    let root = f.root.path();
    let old = open(root).unwrap();
    let first = f.run(
        "1",
        "Inspect bounded evidence, repair add, run its test. Current instructions verbatim.",
    );
    assert_eq!(first["tool_calls"], 5);
    let state = transcript(root, &[], 0);
    assert_eq!(state["generation"], 1);
    let id = state["journal_id"].as_str().unwrap().to_owned();
    assert_eq!(state["turns"][0]["rounds"].as_array().unwrap().len(), 6);
    (f, old, id)
}
#[test]
fn pressure_publishes_portable_seed_only() {
    let (f, old, id) = pressure(Fixture::new());
    let root = f.root.path();
    fs::rename(
        old.session_dir().join("journal-pages"),
        old.session_dir().join("unavailable"),
    )
    .unwrap();
    f.run(
        "2",
        "Verify restored task.py; preserve session permissions.",
    );
    compaction_output::assert_restored_transcript(root);
    assert_eq!(transcript(root, &[], 0)["journal_id"], id);
    let bodies = f.server.join().unwrap();
    assert_eq!(bodies.len(), 8);
    assert!(String::from_utf8_lossy(&bodies[6]).contains("Context checkpoint:"));
}
#[test]
fn stale_owner_cannot_promote_or_advance() {
    let (f, old, _) = pressure(Fixture::scripted(TURN_ONE));
    assert!(matches!(
        old.start_request(None, None, "late", f.root.path()),
        Err(StoreError::Stale)
    ));
}
#[test]
fn completed_tools_are_not_dispatched_again() {
    let (f, _, _) = pressure(Fixture::scripted(TURN_ONE));
    let root = f.root.path();
    let out = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .arg("--profile-load")
        .arg(root.join("loopback.json"))
        .args(["--session", "effective-native", "--turn", "1", "--cwd"])
        .arg(root)
        .args([
            "--allow-shell",
            "-p",
            "Inspect bounded evidence, repair add, run its test. Current instructions verbatim.",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["replayed"],
        true
    );
    assert_eq!(fs::read(root.join("counter")).unwrap(), b"1");
}
#[test]
fn older_transcripts_require_journal_id() {
    let (f, _, _) = pressure(Fixture::scripted(TURN_ONE));
    let root = f.root.path();
    let old = transcript(root, &["--journal", "initial"], 0);
    assert_eq!(old["generation"], 0);
    assert_eq!(old["turns"][0]["lifecycle"], "pending");
    assert_eq!(old["turns"][0]["rounds"].as_array().unwrap().len(), 3);
    transcript(root, &["--journal", "../initial"], 4);
}
#[test]
fn publication_fault_matrix() {
    let (f, old, _) = pressure(Fixture::scripted(TURN_ONE));
    let root = f.root.path();
    let locator = old.session_dir().join("journal-locator");
    let bytes = fs::read(&locator).unwrap();
    fs::write(&locator, &bytes[..bytes.len() - 1]).unwrap();
    transcript(root, &[], 4);
    assert!(open(root).is_err());
    fs::write(&locator, bytes).unwrap();
    let active = open(root).unwrap();
    fs::rename(active.session_dir(), old.session_dir().join("lost-child")).unwrap();
    transcript(root, &[], 4);
    assert!(open(root).is_err());
}
