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
fn pressure(f: Fixture) -> (Fixture, std::path::PathBuf, String) {
    let root = f.root.path();
    let old = root.join("code-rs-sessions/effective-native.0001.log");
    let first = f.run(
        "1",
        "Inspect bounded evidence, repair add, run its test. Current instructions verbatim.",
    );
    assert_eq!(first["tool_calls"], 5);
    let state = transcript(root, &[], 0);
    assert_eq!(state["generation"], 1);
    let id = state["journal_id"].as_str().unwrap().to_owned();
    assert_eq!(state["turns"][0]["rounds"].as_array().unwrap().len(), 6);
    assert!(old.is_file());
    assert!(root
        .join("code-rs-sessions/effective-native.0002.log")
        .is_file());
    (f, old, id)
}
#[test]
fn missing_older_log_is_named_and_the_session_continues_once_it_is_back() {
    let (f, old, id) = pressure(Fixture::new());
    let root = f.root.path();
    let active = root.join("code-rs-sessions/effective-native.0002.log");
    let before = fs::read(&active).unwrap();
    let away = root.join("unavailable");
    fs::rename(&old, &away).unwrap();
    let refused = transcript(root, &[], 4);
    let error = refused["error"]["message"].as_str().unwrap();
    assert!(
        error.contains("session log effective-native.0001.log is missing"),
        "{error}"
    );
    assert_eq!(fs::read(&active).unwrap(), before);
    fs::rename(&away, &old).unwrap();
    f.run(
        "2",
        "Verify restored task.py; preserve session permissions.",
    );
    compaction_output::assert_restored_transcript(root);
    assert_eq!(transcript(root, &[], 0)["journal_id"], id);
    let served = f.server.join().unwrap();
    assert_eq!(served.turns.len(), 8);
    let restored: Value = serde_json::from_slice(&served.turns[6]).unwrap();
    assert!(restored["messages"].as_array().unwrap().iter().any(|m| {
        m["content"]
            .as_str()
            .is_some_and(|text| text.contains(fixture::SUMMARY))
    }));
}
#[test]
fn successor_lock_excludes_another_owner() {
    let (f, _, id) = pressure(Fixture::scripted(TURN_ONE));
    let root = f.root.path();
    let owner = open(root).unwrap();
    let active = root.join("code-rs-sessions/effective-native.0002.log");
    let before = fs::read(&active).unwrap();
    assert!(matches!(open(root), Err(StoreError::Busy)));
    assert_eq!(transcript(root, &[], 4)["error"]["message"], "session busy");
    assert_eq!(fs::read(active).unwrap(), before);
    drop(owner);
    assert_eq!(open(root).unwrap().journal_id(), id);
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
    let active = root.join("code-rs-sessions/effective-native.0002.log");
    // Damage the successor header and the retained predecessor link separately.
    for (file, index) in [
        (&active, 0),
        (&old, fs::metadata(&old).unwrap().len() as usize - 1),
    ] {
        let bytes = fs::read(file).unwrap();
        let mut bad = bytes.clone();
        bad[index] ^= 1;
        fs::write(file, &bad).unwrap();
        transcript(root, &[], 4);
        assert!(open(root).is_err());
        assert_eq!(fs::read(file).unwrap(), bad);
        fs::write(file, bytes).unwrap();
        assert_eq!(open(root).unwrap().generation(), 1);
    }
}
