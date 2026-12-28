#![cfg(unix)]
pub mod log_fixture;
use llxprt_code_rs::{
    adapter::{LlmResult, ToolCall},
    context_gateway::ExecutionIntent,
    session::{
        log_file::{
            self,
            records::{Interruption, Outcome},
            LogFile, Offset, RecordKind, Store,
        },
        SessionId, SessionStore, StoreError, ToolCallRecord,
    },
};
use log_fixture::Fixture;
use std::{fs, os::unix::process::ExitStatusExt, path::Path, process::Command};

const COMMAND: &str = "printf x >> counter";
const CHILD: &str = "SESSION_LOG_CRASH_BYTES";
const LOG: &str = "code-rs-sessions/crash.0001.log";

fn script(store: &SessionStore, cwd: &Path, synced: impl Fn(u8)) -> Result<(), StoreError> {
    let r = store.start_request(Some(1), None, "count once", cwd)?;

    let call = ToolCall {
        id: "increment".into(),
        name: "run_shell_command".into(),
        args_json: serde_json::json!({"command":COMMAND}).to_string(),
    };
    let reply = |text: &str, calls| LlmResult {
        continuation: None,
        thinking: String::new(),
        text: text.into(),
        calls,
        usage: Default::default(),
        finish_reason: None,
    };
    let id = store.send(&r)?;
    synced(1);
    let intent = ExecutionIntent {
        id: call.id.clone(),
        tool: call.name.clone(),
        args: call.args_json.clone(),
        read_only: false,
        completion: None,
    };
    store.admit_reply(
        &r,
        &id,
        &mut reply("Counting", vec![call.clone()]),
        vec![intent],
    )?;
    synced(2);
    increment(cwd);

    store.complete_provider_tool(
        &r,
        &ToolCallRecord {
            id: call.id,
            name: call.name,
            args: call.args_json,
            ok: true,
            refused: false,
            result: "counted".into(),
            result_live: "counted".into(),
        },
        None,
    )?;
    synced(3);
    let id = store.send(&r)?;
    synced(4);
    store.admit_reply(&r, &id, &mut reply("done", vec![]), vec![])?;
    store.finalize(&r, "done", &Default::default())?;
    synced(5);
    Ok(())
}

fn increment(cwd: &Path) {
    assert!(Command::new("/bin/sh")
        .args(["-c", COMMAND])
        .current_dir(cwd)
        .status()
        .unwrap()
        .success());
}

fn writer(limit: u64) -> ! {
    let cwd = std::env::current_dir().unwrap();
    // The prefix digest is JSON encoded and varies in length with timestamps.
    // Re-append the exact checked Store batches, resealing each record under a
    // fresh log key, so every byte cut hits its intended frame.
    let source = LogFile::open_read_only(
        Path::new(&std::env::var_os("SCRIPT_ROOT").unwrap()),
        "crash",
        1,
    )
    .unwrap();
    let mut log = LogFile::create(&cwd.join("code-rs-sessions"), "crash", 1).unwrap();
    // The kernel short-writes the frame at the requested byte. The next write
    // returns EFBIG. Keep the store and its flock live until SIGKILL, including
    // the case where the last frame and final sync both succeeded.
    let size = libc::rlimit {
        rlim_cur: limit,
        rlim_max: limit,
    };
    // SAFETY: these process-wide changes run only in the disposable child.
    unsafe {
        assert_ne!(libc::signal(libc::SIGXFSZ, libc::SIG_IGN), libc::SIG_ERR);
        assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &size), 0);
    }
    let mut pos = 64;
    let mut previous = None;
    while pos < limit {
        let frame = source.read_at(Offset::new(pos).unwrap()).unwrap();
        let end = pos + 52 + frame.body.len() as u64;
        let result = log.append(frame.back, frame.kind, frame.body.as_slice());
        if end > limit {
            assert!(
                matches!(result, Err(log_file::LogError::Io(ref e)) if e.raw_os_error() == Some(libc::EFBIG)),
                "{result:?}"
            );
            break;
        }
        assert_eq!(result.unwrap(), frame.offset);
        if matches!(
            frame.kind,
            RecordKind::SendIntent | RecordKind::ToolStart | RecordKind::Head
        ) || previous == Some(RecordKind::ToolResult)
        {
            log.sync().unwrap();
        }
        if frame.kind == RecordKind::ToolStart {
            increment(&cwd);
        }
        previous = Some(frame.kind);
        pos = end;
    }
    assert_eq!(fs::metadata(LOG).unwrap().len(), limit);
    kill_writer()
}

fn kill_writer() -> ! {
    // SAFETY: SIGKILL only targets this process.
    unsafe { libc::raise(libc::SIGKILL) };
    unreachable!()
}

fn exercise(seed: &Path, cwd: &Path, cut: usize, complete: usize, started: bool, answered: bool) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "kill_at_every_frame_and_inside_writes",
            "--nocapture",
        ])
        .current_dir(cwd)
        .env("SCRIPT_ROOT", seed.join("code-rs-sessions"))
        .env(CHILD, cut.to_string())
        .output()
        .unwrap();
    assert_eq!(
        status.status.signal(),
        Some(libc::SIGKILL),
        "cut {cut}: {status:?}"
    );
    reopen_twice(cwd, cut, complete, started, answered, started);
}

fn reopen_twice(cwd: &Path, cut: usize, complete: usize, started: bool, answered: bool, ran: bool) {
    let path = cwd.join(LOG);
    let before = fs::read(&path).unwrap();
    assert_eq!(before.len(), cut);
    let root = cwd.join("code-rs-sessions");
    let expected = if ran { "x" } else { "" };
    let mut repaired = None;
    for pass in 1..=2 {
        let store = Store::open(&root, "crash", cwd).unwrap();
        if started && !answered {
            assert_eq!(
                store.last_end().unwrap().unwrap().outcome,
                Outcome::Interrupted {
                    reason: Some(Interruption::ToolStart(vec!["increment".into()]))
                }
            );
        }
        if pass == 2 {
            assert_eq!(store.sync_count(), 0);
        }
        drop(store);
        log_file::verify(&root, "crash").unwrap();
        let bytes = fs::read(&path).unwrap();
        // All complete frames, even those beyond the latest acknowledged sync.
        assert!(
            bytes.starts_with(&before[..complete]),
            "lost prefix at {cut}"
        );
        if let Some(previous) = repaired.replace(bytes.clone()) {
            assert_eq!(previous, bytes);
        }
        assert_eq!(fs::read_to_string(cwd.join("counter")).unwrap(), expected);
    }
}

#[test]
fn kill_at_every_frame_and_inside_writes() {
    if let Ok(limit) = std::env::var(CHILD) {
        writer(limit.parse().unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    let seed = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::parse("crash").unwrap(), seed.path()).unwrap();
    script(&store, cwd, |_| {}).unwrap();
    drop(store);
    let reference = fs::read(seed.path().join(LOG)).unwrap();
    let mut pos = 64;
    let mut started = false;
    let mut answered = false;
    let mut cuts = vec![(pos, pos, started, answered)];
    while pos < reference.len() {
        let len = u32::from_le_bytes(reference[pos..pos + 4].try_into().unwrap()) as usize;
        let kind = RecordKind::try_from(reference[pos + 4]).unwrap();
        let end = pos + 52 + len;
        cuts.push((pos + 28 + len / 2, pos, started, answered));
        if kind == RecordKind::ToolResult {
            for at in [pos + 12, end - 14, end - 2] {
                cuts.push((at, pos, started, answered));
            }
        }
        started |= kind == RecordKind::ToolStart;
        answered |= kind == RecordKind::ToolResult;
        cuts.push((end, end, started, answered));
        pos = end;
    }
    assert!(started && answered);
    assert_eq!(pos, reference.len());
    for (cut, complete, started, answered) in cuts {
        fs::write(cwd.join("counter"), []).unwrap();
        exercise(seed.path(), cwd, cut, complete, started, answered);
        fs::remove_dir_all(cwd.join("code-rs-sessions")).unwrap();
    }
}

// Also kill the high-level store itself on return from each durable operation.
// At boundary two the permit exists but the shell has not yet run. The byte
// cuts above cover the other side of this window, after the side effect.
#[test]
fn kill_after_each_store_sync() {
    const ACK: &str = "SESSION_LOG_CRASH_ACK";
    if let Ok(stop) = std::env::var(ACK) {
        let stop = stop.parse::<u8>().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let store = SessionStore::load_at(&SessionId::parse("crash").unwrap(), &cwd).unwrap();
        script(&store, &cwd, |n| {
            if n == stop {
                fs::copy(LOG, "acknowledged").unwrap();
                kill_writer();
            }
        })
        .unwrap();
        panic!("missed boundary {stop}");
    }
    for (index, kind) in [
        RecordKind::SendIntent,
        RecordKind::ToolStart,
        RecordKind::Message,
        RecordKind::SendIntent,
        RecordKind::Head,
    ]
    .into_iter()
    .enumerate()
    {
        let n = index + 1;
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        fs::write(cwd.join("counter"), []).unwrap();
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "kill_after_each_store_sync", "--nocapture"])
            .current_dir(cwd)
            .env(ACK, n.to_string())
            .output()
            .unwrap();
        assert_eq!(
            out.status.signal(),
            Some(libc::SIGKILL),
            "sync {n}: {out:?}"
        );
        let ack = fs::read(cwd.join("acknowledged")).unwrap();
        assert_eq!(fs::read(cwd.join(LOG)).unwrap(), ack);
        let len = ack.len();
        let body = u32::from_le_bytes(ack[len - 8..len - 4].try_into().unwrap()) as usize;
        assert_eq!(
            RecordKind::try_from(ack[len - body - 52 + 4]).unwrap(),
            kind
        );
        reopen_twice(cwd, len, len, n >= 2, n >= 3, n >= 3);
    }
}
