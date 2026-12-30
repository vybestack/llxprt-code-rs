//! Worker-repin contract exercised through the stock CLI, with no live provider.
pub mod log_fixture;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, STORE_VERSION};
use log_fixture::Fixture;
use serde_json::{json, Value};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

fn bin(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    command
        .env_clear()
        .env("HOME", root)
        .env("LLXPRT_CONFIG_HOME", root)
        .current_dir(root);
    command
}

fn bounded_output(command: &mut Command) -> Output {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() >= Duration::from_secs(10) {
            child.kill().unwrap();
            let output = child.wait_with_output().unwrap();
            panic!("capability probe exceeded 10s: {output:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.stdout.len() <= 64 * 1024);
    output
}

fn assert_probe(output: Output) {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value, json!({"session_state_versions": [19,20]}));
    assert_eq!(output.stdout, format!("{value}\n").as_bytes());
}

#[test]
fn probe_schema_and_closed_stdin_without_config_or_profile() {
    use std::os::unix::process::CommandExt;
    let root = tempfile::tempdir().unwrap();
    // A regular-file config home cannot be traversed or initialized. Neither profile
    // resolution nor session initialization is necessary to answer this query.
    let blocked = root.path().join("not-a-directory");
    std::fs::write(&blocked, b"untouched").unwrap();
    let mut command = bin(root.path());
    command
        .arg("--session-state-versions")
        .env("LLXPRT_CONFIG_HOME", &blocked);
    unsafe {
        command.pre_exec(|| {
            libc::close(0);
            Ok(())
        });
    }
    assert_probe(bounded_output(&mut command));
    assert_eq!(std::fs::read(&blocked).unwrap(), b"untouched");
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn probe_does_not_read_open_stdin_or_touch_existing_sessions_or_network() {
    let root = tempfile::tempdir().unwrap();
    seed(root.path());
    let before = tree(root.path());
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut command = bin(root.path());
    command
        .arg("--session-state-versions")
        .stdin(Stdio::piped())
        .env(
            "HTTP_PROXY",
            format!("http://{}", listener.local_addr().unwrap()),
        )
        .env(
            "HTTPS_PROXY",
            format!("http://{}", listener.local_addr().unwrap()),
        );
    // bounded_output retains the child's unwritten stdin until exit: reading it blocks.
    assert_probe(bounded_output(&mut command));
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(tree(root.path()), before);
}

#[test]
fn probe_rejects_other_arguments_instead_of_running_a_turn() {
    let root = tempfile::tempdir().unwrap();
    for extra in [
        vec!["--session", "s"],
        vec!["-p", "prompt"],
        vec!["--print-config"],
        vec!["--session-state-versions"],
    ] {
        let output = bin(root.path())
            .arg("--session-state-versions")
            .args(extra)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"], "error");
        assert!(value.get("session_state_versions").is_none());
    }
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

fn seed(root: &Path) {
    std::fs::create_dir_all(root.join("profiles")).unwrap();
    std::fs::write(root.join("profiles/fixture.json"), json!({
        "provider":"openai", "model":"fixture-model",
        "ephemeralSettings":{"base-url":"http://127.0.0.1:1/v1", "auth-key":"fixture-not-a-real-key"}
    }).to_string()).unwrap();
    let store = SessionStore::load_at(&SessionId::parse("persisted").unwrap(), root).unwrap();
    let reserved = store.start_request(Some(1), None, "hello", root).unwrap();
    store
        .finish(
            &reserved,
            "done",
            &[RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "done".into(),
                calls: Vec::new(),
            }],
        )
        .unwrap();
}

fn tree(root: &Path) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files.extend(tree(&path));
        } else {
            files.push((path.clone(), std::fs::read(path).unwrap()));
        }
    }
    files.sort();
    files
}

#[test]
fn success_replay_and_all_error_exits_declare_persisted_format() {
    let root = tempfile::tempdir().unwrap();
    seed(root.path());
    let common = [
        "--session",
        "persisted",
        "--profile",
        "fixture",
        "--turn",
        "1",
        "-p",
        "hello",
    ];
    let output = bin(root.path()).args(common).output().unwrap();
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["session_state_version"], STORE_VERSION);
    assert_eq!(value["replayed"], true);
    // Reservation failure, setup failure, Clap failure, CLI validation failure,
    // profile initialization failure and a live provider failure all share the field.
    for (args, code) in [
        (vec!["--branch", "missing"], 6),
        (vec!["--profile-load", "missing.json"], 2),
        (vec!["--unknown"], 2),
        (vec!["--max-tool-calls", "0"], 2),
        (vec!["--mem-profile", "missing-dir/profile.jsonl"], 7),
    ] {
        let output = bin(root.path()).args(common).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(code), "{output:?}");
        let value: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(value["status"], "error");
        assert_eq!(value["session_state_version"], STORE_VERSION, "{value}");
    }
    let output = bin(root.path())
        .args([
            "--session",
            "persisted",
            "--profile",
            "fixture",
            "--turn",
            "2",
            "-p",
            "new prompt",
            "--request-timeout",
            "50ms",
        ])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(5), "{output:?}");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["session_state_version"], STORE_VERSION);
}

#[test]
fn fresh_setup_error_does_not_claim_persisted_state_or_create_it() {
    let root = tempfile::tempdir().unwrap();
    let output = bin(root.path())
        .args(["--session", "fresh", "-p", "hello", "--profile", "missing"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(value.get("session_state_version").is_none());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn corrupt_log_error_still_identifies_the_persisted_snapshot_without_repair() {
    let root = tempfile::tempdir().unwrap();
    seed(root.path());
    let segment = root.path().join("code-rs-sessions/persisted.0001.log");
    let mut bytes = std::fs::read(&segment).unwrap();
    bytes[95] ^= 1;
    std::fs::write(segment, bytes).unwrap();
    let before = tree(root.path());
    let output = bin(root.path())
        .args(["--session", "persisted", "--unknown"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["session_state_version"], STORE_VERSION);
    assert_eq!(tree(root.path()), before);
}

#[test]
fn busy_session_error_declares_version_without_waiting_for_lock() {
    let root = tempfile::tempdir().unwrap();
    seed(root.path());
    let file =
        std::fs::File::open(root.path().join("code-rs-sessions/persisted.0001.log")).unwrap();
    fs2::FileExt::lock_exclusive(&file).unwrap();
    let output = bounded_output(bin(root.path()).args(["--session", "persisted", "--unknown"]));
    assert_eq!(output.status.code(), Some(2));
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["session_state_version"], STORE_VERSION);
}

#[test]
fn format_v10_is_refused_without_changing_bytes() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse("format-v10").unwrap();
    let dir = root.path().join("code-rs-sessions/format-v10");
    std::fs::create_dir_all(&dir).unwrap();
    // Captured from a8fbeac6 using SessionStore::snapshot on a fresh store.
    for (name, bytes) in [
        (".lock", &[][..]),
        (
            "session.manifest.json",
            &include_bytes!("fixtures/session-v10/session.manifest.json")[..],
        ),
        (
            "snapshot-0-0.json",
            &include_bytes!("fixtures/session-v10/snapshot-0-0.json")[..],
        ),
        (
            "segment-0-1.log",
            &include_bytes!("fixtures/session-v10/segment-0-1.bin")[..],
        ),
    ] {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    let before = tree(root.path());
    let error = SessionStore::load_at(&id, root.path())
        .err()
        .unwrap()
        .to_string();
    assert!(
        error.contains("storage format 10, but this build supports only formats 19 and 20"),
        "format 10 accepted: {error}"
    );
    assert!(
        SessionStore::read_transcript_at(&id, root.path()).is_err(),
        "format 10 accepted for read"
    );
    assert_eq!(tree(root.path()), before);
}

const REFUSAL: &str = "Session uses storage format 11, but this build supports only formats 19 and 20. Start a new session or use a format-11 build to open this session. No files were changed.";

fn install_v11(root: &Path, with_lock: bool) {
    fn copy(from: &Path, to: &Path, with_lock: bool) {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(to).unwrap();
        std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o700)).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_str().unwrap();
            if path.is_dir() {
                copy(&path, &to.join(name), with_lock);
                continue;
            }
            let name = name.strip_suffix(".fixture").unwrap();
            if name == ".lock" && !with_lock {
                continue;
            }
            let target = to.join(name);
            std::fs::copy(&path, &target).unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/session-v11");
    let sessions = root.join("code-rs-sessions");
    std::fs::create_dir_all(&sessions).unwrap();
    copy(&fixtures, &sessions.join("format-v11"), with_lock);
}

/// Every entry's path, kind, mode and bytes.
fn exact_tree(root: &Path) -> Vec<(std::path::PathBuf, u32, Vec<u8>)> {
    use std::os::unix::fs::PermissionsExt as _;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        let meta = std::fs::symlink_metadata(&path).unwrap();
        let mode = meta.permissions().mode();
        if meta.is_dir() {
            entries.push((path.clone(), mode, Vec::new()));
            entries.extend(exact_tree(&path));
        } else {
            entries.push((path.clone(), mode, std::fs::read(&path).unwrap()));
        }
    }
    entries.sort();
    entries
}

#[test]
fn format_v11_with_a_sent_prefix_is_refused_without_changing_anything() {
    for with_lock in [true, false] {
        let root = tempfile::tempdir().unwrap();
        install_v11(root.path(), with_lock);
        std::fs::create_dir_all(root.path().join("profiles")).unwrap();
        std::fs::write(
            root.path().join("profiles/fixture.json"),
            json!({
                "provider":"openai", "model":"fixture-model",
                "ephemeralSettings":{"base-url":"http://127.0.0.1:1/v1", "auth-key":"fixture-not-a-real-key"}
            })
            .to_string(),
        )
        .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let before = exact_tree(root.path());
        let id = SessionId::parse("format-v11").unwrap();

        let error = SessionStore::load_at(&id, root.path())
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, REFUSAL, "lock {with_lock}");
        let error = SessionStore::read_transcript_at(&id, root.path())
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, REFUSAL, "lock {with_lock}");
        let output = bin(root.path())
            .env(
                "HTTP_PROXY",
                format!("http://{}", listener.local_addr().unwrap()),
            )
            .args([
                "--session",
                "format-v11",
                "--profile",
                "fixture",
                "--turn",
                "2",
                "-p",
                "next",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(0), "{output:?}");
        let text = String::from_utf8_lossy(&output.stdout).to_string()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(REFUSAL), "{text}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "no provider connection"
        );
        let resume = bin(root.path())
            .args([
                "--session",
                "format-v11",
                "--profile",
                "fixture",
                "--turn",
                "1",
                "-p",
                "hello",
            ])
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert_ne!(resume.status.code(), Some(0));
        assert_eq!(
            exact_tree(root.path()),
            before,
            "lock {with_lock}: nothing changed"
        );
    }
}

/// A local session written by the stock format-15 binary, before the execution
/// binding was part of the format.
#[test]
fn format_v15_is_refused_without_changing_anything() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::tempdir().unwrap();
    let sessions = root.path().join("code-rs-sessions");
    std::fs::create_dir(&sessions).unwrap();
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o700)).unwrap();
    for (name, bytes) in [
        (
            ".key",
            &include_bytes!("fixtures/session-v15/key.fixture")[..],
        ),
        (
            "pre.0001.log",
            &include_bytes!("fixtures/session-v15/pre.0001.log.fixture")[..],
        ),
    ] {
        let target = sessions.join(name);
        std::fs::write(&target, bytes).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let before = exact_tree(root.path());
    let refusal = "Session uses storage format 15, but this build supports only formats 19 and 20. Start a new session or use a format-15 build to open this session. No files were changed.";
    let id = SessionId::parse("pre").unwrap();
    for error in [
        SessionStore::load_at(&id, root.path()).err(),
        SessionStore::read_transcript_at(&id, root.path()).err(),
    ] {
        assert_eq!(error.expect("format 15 accepted").to_string(), refusal);
    }
    let output = bin(root.path())
        .args(["verify", "--session", "pre"])
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(exact_tree(root.path()), before);
}
