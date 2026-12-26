//! Copy into either checkout's tests/ directory before running. See docs/session-storage.md.
#[path = "log_fixture/mod.rs"]
mod log_fixture;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, STORE_VERSION};
use log_fixture::Fixture as _;
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn tree(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(root).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            entries.push((path.clone(), Vec::new()));
            entries.extend(tree(&path));
        } else {
            entries.push((path.clone(), fs::read(&path).unwrap()));
        }
    }
    entries.sort();
    entries
}

fn run(binary: &Path, config: &Path, args: &[&str], status: i32) -> Value {
    let out = Command::new(binary)
        .env_clear()
        .env("HOME", config)
        .env("LLXPRT_CONFIG_HOME", config)
        .current_dir(config)
        .stdin(Stdio::null())
        .args(args)
        .output()
        .unwrap();
    println!("{} {args:?}: {}", binary.display(), out.status);
    assert_eq!(out.status.code(), Some(status), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

fn seed(config: &Path) {
    let id = SessionId::parse("local").unwrap();
    let store = SessionStore::load_at(&id, config).unwrap();
    let reserved = store.start_request(Some(1), None, "hello", config).unwrap();
    store
        .finish(
            &reserved,
            "saved",
            &[RoundRecord {
                assistant: "saved".into(),
                thinking: String::new(),
                continuation: None,
                calls: Vec::new(),
            }],
        )
        .unwrap();
}

#[test]
fn old_local_replays_and_guest_is_not_a_local_session() {
    let old = Path::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    let candidate = PathBuf::from(std::env::var_os("LLXPRT_CANDIDATE_BIN").unwrap());
    assert!(candidate.is_absolute());
    assert_ne!(
        old.canonicalize().unwrap(),
        candidate.canonicalize().unwrap()
    );
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    fs::create_dir(root.join("profiles")).unwrap();
    fs::write(
        root.join("profiles/offline.json"),
        json!({
            "provider":"openai", "model":"offline-fixture",
            "ephemeralSettings":{"base-url":"http://127.0.0.1:1/v1","auth-key":"not-used"}
        })
        .to_string(),
    )
    .unwrap();
    seed(&root);
    let before = tree(&root);
    let versions = ["--session-state-versions"];
    assert_eq!(
        run(old, &root, &versions, 0),
        json!({"session_state_versions": [STORE_VERSION]})
    );
    assert_eq!(
        run(&candidate, &root, &versions, 0),
        json!({"session_state_versions": [18]})
    );
    assert!(matches!(STORE_VERSION, 17 | 18));
    let same_format = STORE_VERSION == 18;

    let replay_args = [
        "--profile",
        "offline",
        "--session",
        "local",
        "--turn",
        "1",
        "-p",
        "hello",
    ];
    let replay = run(old, &root, &replay_args, 0);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["summary"], "saved");
    assert_eq!(replay["session_state_version"], STORE_VERSION);

    if same_format {
        let replay = run(&candidate, &root, &replay_args, 0);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["summary"], "saved");
        assert_eq!(replay["session_state_version"], STORE_VERSION);
    } else {
        let declined = run(&candidate, &root, &replay_args, 4);
        assert_eq!(declined["status"], "error");
        assert_eq!(declined["session_state_version"], STORE_VERSION);
        assert!(declined["error"]["message"]
            .as_str()
            .unwrap()
            .contains("No files were changed"));
        assert_eq!(tree(&root), before);
        let replay = run(old, &root, &replay_args, 0);
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["summary"], "saved");
    }
    assert_eq!(tree(&root), before);

    // Absent runtime identity: fail after reservation but before any provider call.
    let registry = root.join(".config/llxprt-env");
    fs::create_dir_all(&registry).unwrap();
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o700)).unwrap();
    let record = registry.join("review.json");
    fs::write(
        &record,
        json!({"version":1,"name":"review","generation":"gen-1",
        "container_id":"absent","worker_build":"absent","protocol":2,"grants":[]})
        .to_string(),
    )
    .unwrap();
    fs::set_permissions(record, fs::Permissions::from_mode(0o600)).unwrap();
    let args = ["--profile", "offline", "--session", "guest", "-p", "hello"];
    let mut guest = args.to_vec();
    guest.extend(["--container", "review"]);
    assert_eq!(
        run(&candidate, &root, &guest, 3)["error"]["code"],
        "container-attach"
    );
    let before = tree(&root);
    // The peer executable must reject the public name without any new flags.
    assert_eq!(run(old, &root, &args, 4)["status"], "error");
    assert_eq!(
        run(&candidate, &root, &args, 4)["error"]["code"],
        "container-mismatch"
    );
    if !same_format {
        assert_eq!(tree(&root), before);
        return;
    }
    for name in ["local", "guest"] {
        let transcript = run(
            &candidate,
            &root,
            &["transcript", "--session", name, "--json"],
            0,
        );
        assert_eq!(transcript["turns"][0]["prompt"], "hello");
        assert_eq!(
            run(&candidate, &root, &["verify", "--session", name], 0)["status"],
            "ok"
        );
    }
    assert_eq!(tree(&root), before);
}
