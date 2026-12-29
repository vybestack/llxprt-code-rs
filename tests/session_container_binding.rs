//! A session's container binding and environment lease, observed through the
//! built CLI and real files. No runtime or model is involved: the registry
//! record names no real container, so a live turn can only fail to attach.
pub mod log_fixture;

use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore};
use log_fixture::Fixture as _;
use std::os::fd::AsRawFd as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

struct Scratch {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        // Port 9 (discard) refuses connections, so a request that reached the
        // provider would end differently from every outcome asserted here.
        std::fs::write(
            root.join("profile.json"),
            r#"{"version":1,"provider":"openai","model":"unused",
                "ephemeralSettings":{"base-url":"http://127.0.0.1:9/v1","auth-key":"unused"}}"#,
        )
        .unwrap();
        Self { _dir: dir, root }
    }

    fn registry(&self) -> PathBuf {
        self.root.join(".config/llxprt-env")
    }

    fn register(&self, name: &str, generation: &str) {
        std::fs::create_dir_all(self.registry()).unwrap();
        std::fs::set_permissions(
            self.registry(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let record = serde_json::json!({
            "version": 1, "name": name, "generation": generation, "container_id": "absent",
            "worker_build": "absent", "protocol": llxprt_tool_wire::PROTOCOL_VERSION, "grants": [],
        });
        let path = self.registry().join(format!("{name}.json"));
        std::fs::write(&path, record.to_string()).unwrap();
        std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let lease = self.registry().join(format!("{name}.lease"));
        if lease.exists() {
            return;
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(lease)
            .unwrap();
    }

    fn run(&self, prompt: &str, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
        self.run_at(&self.root, prompt, extra)
    }

    fn run_at(&self, cwd: &Path, prompt: &str, extra: &[&str]) -> (Option<i32>, serde_json::Value) {
        let out = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .env("LLXPRT_CONFIG_HOME", &self.root)
            .env("HOME", &self.root)
            .arg("--profile-load")
            .arg(self.root.join("profile.json"))
            .args(["--session", "bound", "--cwd"])
            .arg(cwd)
            .args(["-p", prompt])
            .args(extra)
            .stdin(Stdio::null())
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

    #[track_caller]
    fn refused(&self, prompt: &str, extra: &[&str], exit: i32, code: &str) {
        let (status, envelope) = self.run(prompt, extra);
        assert_eq!(
            (status, envelope["error"]["code"].as_str()),
            (Some(exit), Some(code)),
            "{envelope}"
        );
    }

    #[track_caller]
    fn replayed(&self, extra: &[&str], summary: &str) {
        let (status, envelope) = self.run("hello", extra);
        assert_eq!(status, Some(0), "{envelope}");
        assert_eq!(envelope["replayed"], true, "{envelope}");
        assert_eq!(envelope["summary"], summary, "{envelope}");
    }

    /// Retry turn 1 and complete it through the store, as a successful
    /// container turn would have journaled it.
    fn complete_first_turn(&self) {
        let id = SessionId::parse("bound").unwrap();
        let store =
            SessionStore::load_at(&id, &self.root.join("code-rs-sessions/bound.0001.log")).unwrap();
        let turn = store
            .start_request(Some(1), None, "hello", &self.root)
            .unwrap();
        store
            .finish(
                &turn,
                "from the container",
                &[RoundRecord {
                    thinking: String::new(),
                    continuation: None,
                    assistant: "from the container".into(),
                    calls: Vec::new(),
                }],
            )
            .unwrap();
    }

    fn log_bytes(&self) -> Vec<u8> {
        std::fs::read(
            self.root
                .join("code-rs-sessions/bound.0001.log/code-rs-sessions/bound.0001.log"),
        )
        .unwrap()
    }
}

fn hold_lease(path: &Path) -> std::fs::File {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    assert_eq!(
        unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    file
}

#[test]
fn missing_lease_fails_before_binding_and_preserves_local_first_use() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    std::fs::remove_file(scratch.registry().join("review.lease")).unwrap();

    scratch.refused("hello", &["--container", "review"], 3, "container-attach");
    let binding = scratch
        .root
        .join("code-rs-sessions/bound.0001.log/binding.json");
    assert!(!binding.exists());

    let (_, local) = scratch.run("hello", &["--request-timeout", "2s"]);
    assert_eq!(local["error"]["code"], "model-connectivity", "{local}");
    assert!(!binding.exists());
}

#[test]
fn guest_errors_report_only_an_opened_journals_version() {
    let scratch = Scratch::new();
    let selector = ["--container", "review"];
    let (status, missing) = scratch.run("hello", &selector);
    assert_eq!(status, Some(3));
    assert!(missing.get("session_state_version").is_none());
    scratch.register("review", "gen-1");
    let (status, attached) = scratch.run("hello", &selector);
    assert_eq!(status, Some(3));
    assert_eq!(attached["error"]["code"], "container-attach");
    assert_eq!(
        attached["session_state_version"],
        llxprt_code_rs::session::STORE_VERSION,
        "{attached}"
    );
    std::fs::remove_dir_all(scratch.registry()).unwrap();
    let (status, reopened) = scratch.run("next", &selector);
    assert_eq!(status, Some(3));
    assert_eq!(
        reopened["session_state_version"],
        llxprt_code_rs::session::STORE_VERSION,
        "{reopened}"
    );
}

#[test]
fn completed_replay_needs_no_registry_and_keeps_the_binding() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    scratch.refused("hello", &["--container", "review"], 3, "container-attach");
    scratch.complete_first_turn();
    std::fs::remove_dir_all(scratch.registry()).unwrap();
    let before = scratch.log_bytes();

    let same = ["--turn", "1", "--container", "review"];
    scratch.replayed(&same, "from the container");
    scratch.replayed(
        &["--turn", "1", "--branch", "b2", "--container", "review"],
        "from the container",
    );
    // Omission and another name are refused even for a completed turn.
    scratch.refused("hello", &["--turn", "1"], 4, "container-mismatch");
    scratch.refused(
        "hello",
        &["--turn", "1", "--container", "other"],
        4,
        "container-mismatch",
    );
    // A changed prompt branches, which is live work and needs the environment.
    scratch.refused("changed", &same, 3, "container-attach");

    assert!(!scratch.registry().exists(), "replay touched the registry");
    assert_eq!(scratch.log_bytes(), before);
}

#[test]
fn failed_replacement_does_not_hide_the_last_completed_turn() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    let selector = ["--turn", "1", "--container", "review"];
    scratch.refused("hello", &selector, 3, "container-attach");
    scratch.complete_first_turn();
    scratch.refused("replacement", &selector, 3, "container-attach");
    let before = scratch.log_bytes();
    std::fs::remove_dir_all(scratch.registry()).unwrap();
    scratch.replayed(&selector, "from the container");
    scratch.replayed(
        &["--turn", "1", "--branch", "b2", "--container", "review"],
        "from the container",
    );
    assert_eq!(scratch.log_bytes(), before);
    assert!(!scratch.registry().exists());
}

#[test]
fn busy_and_quarantined_environments_block_live_work_without_binding() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    let lease = hold_lease(&scratch.registry().join("review.lease"));
    scratch.refused("hello", &["--container", "review"], 3, "container-busy");
    drop(lease);
    let marker = scratch.registry().join("review.active");
    std::fs::write(&marker, b"gen-1").unwrap();
    scratch.refused(
        "hello",
        &["--container", "review"],
        3,
        "container-quarantined",
    );
    // Neither refusal reserved a turn, so the session is still unbound and the
    // local run proceeds to the (unreachable) provider.
    let (_, envelope) = scratch.run("hello", &["--request-timeout", "2s"]);
    assert_eq!(
        envelope["error"]["code"], "model-connectivity",
        "{envelope}"
    );
    // It now has a local turn and cannot be moved into a container.
    std::fs::remove_file(marker).unwrap();
    scratch.refused("hello", &["--container", "review"], 4, "container-mismatch");
}

#[test]
fn a_held_lease_does_not_block_replay_but_blocks_a_bound_live_turn() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    scratch.refused("hello", &["--container", "review"], 3, "container-attach");
    scratch.complete_first_turn();
    let _lease = hold_lease(&scratch.registry().join("review.lease"));
    scratch.replayed(
        &["--turn", "1", "--container", "review"],
        "from the container",
    );
    scratch.refused("next", &["--container", "review"], 3, "container-busy");
}

#[test]
fn bound_session_rejects_other_cwd_and_selector_without_mutation() {
    let scratch = Scratch::new();
    scratch.register("review", "gen-1");
    scratch.refused("hello", &["--container", "review"], 3, "container-attach");
    scratch.complete_first_turn();
    let before = scratch.log_bytes();
    let elsewhere = scratch.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();

    let (status, envelope) = scratch.run_at(
        &elsewhere,
        "hello",
        &["--turn", "1", "--container", "review"],
    );
    assert_eq!(status, Some(4), "{envelope}");
    assert_eq!(envelope["error"]["code"], "session-store", "{envelope}");
    scratch.refused("hello", &["--turn", "1"], 4, "container-mismatch");
    assert_eq!(scratch.log_bytes(), before);
}

#[test]
fn incomplete_claim_and_missing_binding_never_fall_back_to_local() {
    let scratch = Scratch::new();
    let session = scratch.root.join("code-rs-sessions/bound.0001.log");
    std::fs::create_dir_all(&session).unwrap();
    let before = std::fs::read_dir(&session).unwrap().count();

    scratch.refused("hello", &[], 4, "session-store");
    scratch.refused("hello", &["--container", "review"], 4, "session-store");

    assert_eq!(std::fs::read_dir(&session).unwrap().count(), before);
    assert!(std::fs::read_dir(scratch.root.join("code-rs-sessions"))
        .unwrap()
        .all(|entry| entry.unwrap().file_name() == "bound.0001.log"));
}

#[test]
fn local_first_writer_wins_against_guest_claim_without_journal_changes() {
    let scratch = Scratch::new();
    let (_, envelope) = scratch.run("hello", &["--request-timeout", "2s"]);
    assert_eq!(
        envelope["error"]["code"], "model-connectivity",
        "{envelope}"
    );
    let sessions = scratch.root.join("code-rs-sessions");
    let before = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let bytes = std::fs::read(entry.path()).unwrap();
            (name, bytes)
        })
        .collect::<Vec<_>>();
    scratch.register("review", "gen-1");

    scratch.refused("hello", &["--container", "review"], 4, "container-mismatch");

    let after = std::fs::read_dir(&sessions)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let name = entry.file_name();
            let bytes = std::fs::read(entry.path()).unwrap();
            (name, bytes)
        })
        .collect::<Vec<_>>();
    assert_eq!(after, before);
}

#[test]
fn symlinked_session_path_is_rejected_instead_of_falling_back_to_local() {
    let scratch = Scratch::new();
    let sessions = scratch.root.join("code-rs-sessions");
    std::fs::create_dir(&sessions).unwrap();
    let target = scratch.root.join("claimed-session");
    std::fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, sessions.join("bound.0001.log")).unwrap();

    scratch.refused("hello", &[], 4, "session-store");
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());
}
