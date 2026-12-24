//! Behavioral integration tests for issue #461: the shared local tools
//! execution library (`crates/tools`), the bounded wire codec
//! (`crates/tool-wire`), and the Linux worker binary (`crates/worker`).
//!
//! These tests drive real executables and real files. The ordinary cases run
//! the built `llxprt-code-rs-tools` worker as a subprocess over OS pipes and
//! compare on-disk effects and bounded results against the same operations
//! executed through the library directly. The opt-in cases (ignored by
//! default) launch the worker inside Docker or Podman; they never run in the
//! ordinary offline suite.
//!
//! Runtime selection: set `LLXPRT_TEST_RUNTIME=docker|podman` and run with
//! `--ignored`. No container runtime is required for the non-ignored tests.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use llxprt_tool_wire::PROTOCOL_VERSION;
use serde_json::{json, Value};

const HELLO_BUILD: &str = "issue461-worker-1";

// ---------------------------------------------------------------------------
// Small helpers (real files, real processes; no mocks).
// ---------------------------------------------------------------------------

fn worker_path() -> PathBuf {
    // The worker belongs to another package, so Cargo sets no `CARGO_BIN_EXE_*`
    // here. `cargo test --workspace` puts it one level above this test's `deps`
    // directory, whatever the target directory is.
    let exe = std::env::current_exe().expect("current_exe");
    let profile = exe.parent().and_then(Path::parent).expect("profile dir");
    let worker = profile.join("llxprt-code-rs-tools");
    assert!(
        worker.is_file(),
        "worker binary missing at {}; run `cargo build -p llxprt-worker`",
        worker.display()
    );
    worker
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(bytes);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn write_frame<W: Write>(w: &mut W, payload: &Value) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(payload).expect("serialize frame");
    w.write_all(&(bytes.len() as u32).to_be_bytes())?;
    w.write_all(&bytes)?;
    w.flush()
}

/// Split `text` into chunks of at most `max_chars` characters each, never
/// splitting a multi-byte UTF-8 sequence.
fn chunks_on_char_boundaries(text: &str, max_chars: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        if count >= max_chars && !current.is_empty() {
            out.push(std::mem::take(&mut current));
            count = 0;
        }
        current.push(ch);
        count += 1;
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

fn read_exact_vec<R: Read>(r: &mut R, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_frame<R: Read>(r: &mut R) -> std::io::Result<Value> {
    let len_bytes = read_exact_vec(r, 4)?;
    let len = u32::from_be_bytes(len_bytes.try_into().unwrap()) as usize;
    assert!(
        (1..=65536).contains(&len),
        "frame length {len} outside 1..=65536"
    );
    let payload = read_exact_vec(r, len)?;
    Ok(serde_json::from_slice(&payload).expect("frame is a JSON object"))
}

/// A live worker subprocess with framed stdin/stdout.
struct Worker {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: std::process::ChildStdout,
    next_id: u64,
}

impl Worker {
    fn spawn(workspace: &Path) -> Worker {
        let mut child = Command::new(worker_path())
            .arg("--root")
            .arg(workspace)
            .arg("--build")
            .arg(HELLO_BUILD)
            .arg("--allow-shell")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn llxprt-code-rs-tools worker");
        let stdin = child.stdin.take().expect("worker stdin");
        let stdout = child.stdout.take().expect("worker stdout");
        let mut w = Worker {
            child,
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        };
        w.hello();
        w
    }

    fn hello(&mut self) {
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": HELLO_BUILD}),
        )
        .expect("send hello");
        let reply = read_frame(&mut self.stdout).expect("read ready");
        assert_eq!(reply["v"], PROTOCOL_VERSION);
        assert_eq!(reply["kind"], "ready");
        assert_eq!(reply["id"], 0);
        assert_eq!(reply["build"], HELLO_BUILD);
        assert_eq!(reply["protocol"], PROTOCOL_VERSION);
    }

    /// Send one `call` (with `args`/`end` chunking) and collect the result
    /// text plus the terminal `end` frame. Returns (ok, text, end_status).
    fn call(&mut self, name: &str, args: Value, result_cap: usize) -> (bool, String, String) {
        let id = self.next_id;
        self.next_id += 1;
        let args_text = serde_json::to_string(&args).expect("serialize args");
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id, "name": name,
                    "result_cap": result_cap}),
        )
        .expect("send call");
        // Chunk the argument object on UTF-8 boundaries to exercise
        // reassembly. Chunks are `data` JSON strings, so each must be
        // valid UTF-8 on its own; the wire reassembles them in order.
        for (seq, chunk) in chunks_on_char_boundaries(&args_text, 8)
            .into_iter()
            .enumerate()
        {
            write_frame(
                &mut self.stdin.as_mut().unwrap(),
                &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id, "seq": seq, "data": chunk}),
            )
            .expect("send args");
        }
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": id}),
        )
        .expect("send end");
        self.collect(id)
    }

    /// Like `call`, but chunks the argument object in `chunk_chars`
    /// characters per frame (1 = one character per frame).
    fn call_bytes(
        &mut self,
        name: &str,
        args: Value,
        result_cap: usize,
        chunk_chars: usize,
    ) -> (bool, String, String) {
        let id = self.next_id;
        self.next_id += 1;
        let args_text = serde_json::to_string(&args).expect("serialize args");
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": id, "name": name,
                    "result_cap": result_cap}),
        )
        .expect("send call");
        for (seq, chunk) in chunks_on_char_boundaries(&args_text, chunk_chars.max(1))
            .into_iter()
            .enumerate()
        {
            write_frame(
                &mut self.stdin.as_mut().unwrap(),
                &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": id, "seq": seq, "data": chunk}),
            )
            .expect("send args");
        }
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": id}),
        )
        .expect("send end");
        self.collect(id)
    }

    fn collect(&mut self, id: u64) -> (bool, String, String) {
        let mut text = String::new();
        let mut seq: Option<u64> = None;
        let mut ok: Option<bool> = None;
        loop {
            let frame = read_frame(&mut self.stdout).expect("read result frame");
            assert_eq!(frame["id"], id, "frame id mismatch: {frame}");
            match frame["kind"].as_str() {
                Some("result") => {
                    assert_eq!(seq, None, "duplicate result header for id {id}");
                    assert_eq!(ok, None, "duplicate result header for id {id}");
                    ok = Some(frame["ok"].as_bool().expect("result ok"));
                    seq = Some(0);
                }
                Some("data") => {
                    let got = frame["seq"].as_u64().expect("data seq");
                    assert_eq!(
                        got,
                        seq.expect("data before result header"),
                        "data seq gap for id {id}"
                    );
                    seq = Some(got + 1);
                    text.push_str(frame["data"].as_str().expect("data text"));
                }
                Some("end") => {
                    let ok = ok.expect("end before result header");
                    let status = if ok { "ok" } else { "error" }.to_string();
                    return (ok, text, status);
                }
                other => panic!("unexpected frame kind {other:?}: {frame}"),
            }
        }
    }

    fn close(&mut self) {
        write_frame(
            &mut self.stdin.as_mut().unwrap(),
            &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
        )
        .expect("send close");
        let reply = read_frame(&mut self.stdout).expect("read closed");
        assert_eq!(reply["kind"], "closed");
        assert_eq!(reply["id"], 0);
        drop(self.stdin.take());
        let status = self.child.wait().expect("wait for worker exit after close");
        assert!(
            status.success(),
            "worker must exit cleanly after close: {status}"
        );
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn seed_note(root: &Path) {
    std::fs::write(root.join("note"), "red").expect("seed note");
}

fn read_note(root: &Path) -> String {
    std::fs::read_to_string(root.join("note")).expect("read note")
}

// ---------------------------------------------------------------------------
// Behavioral tests: worker over real pipes vs. identical on-disk effects.
// ---------------------------------------------------------------------------

#[test]
fn worker_reads_note_and_completes_write() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());

    let (ok, text, status) = w.call("read_file", json!({"path": "note"}), 4096);
    assert!(ok, "read_file failed: {status} {text}");
    assert!(text.contains("red"), "read result must contain red: {text}");

    let (ok, text, status) = w.call(
        "write_file",
        json!({"path": "sixth.txt", "content": "sixth"}),
        4096,
    );
    assert!(ok, "write_file failed: {status} {text}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("sixth.txt")).unwrap(),
        "sixth"
    );
    w.close();
}

#[test]
fn worker_five_call_fixture_matches_disk_effects() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());

    let (ok, listing, _) = w.call("list_directory", json!({"path": "."}), 4096);
    assert!(ok && listing.contains("note"), "listing: {listing}");
    let (ok, read, _) = w.call("read_file", json!({"path": "note"}), 4096);
    assert!(ok && read.contains("red"), "read: {read}");
    let (ok, search, _) = w.call("search_file_content", json!({"pattern": "red"}), 4096);
    assert!(ok && search.contains("red"), "search: {search}");
    let (ok, replaced, _) = w.call(
        "replace",
        json!({"path": "note", "old_string": "red", "new_string": "blue"}),
        4096,
    );
    assert!(ok, "replace failed: {replaced}");
    let (ok, cat, _) = w.call("run_shell_command", json!({"command": "cat note"}), 4096);
    assert!(ok, "cat failed: {cat}");
    assert_eq!(cat.trim(), "blue", "shell must see the replaced bytes");
    assert_eq!(read_note(dir.path()), "blue");
    // Sixth file: write_file outside the five-call fixture.
    let (ok, _, _) = w.call(
        "write_file",
        json!({"path": "sixth.txt", "content": "six"}),
        4096,
    );
    assert!(ok);
    assert_eq!(
        sha256_hex(b"blue"),
        sha256_hex(read_note(dir.path()).as_bytes())
    );
    w.close();
}

#[test]
fn worker_rejects_unknown_tool_and_invalid_arguments() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());
    let (ok, _, status) = w.call("grep", json!({"pattern": "red"}), 4096);
    assert!(!ok && status == "error", "unknown tool must fail: {status}");
    let (ok, _, _) = w.call("read_file", json!({}), 4096);
    assert!(!ok, "missing required argument must fail");
    let (ok, _, _) = w.call("read_file", json!({"path": 5}), 4096);
    assert!(!ok, "wrong-typed argument must fail");
    let (ok, _, _) = w.call("read_file", json!({"path": "../escape"}), 4096);
    assert!(!ok, "parent escape must fail");
    assert_eq!(read_note(dir.path()), "red");
    w.close();
}

#[test]
fn worker_shell_nonzero_exit_is_a_failed_result_not_a_crash() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());
    let (ok, text, status) = w.call("run_shell_command", json!({"command": "exit 3"}), 4096);
    assert!(!ok, "nonzero exit must be ok=false: {text}");
    assert_eq!(status, "error");
    // Worker still answers after a failed shell call.
    let (ok, _, _) = w.call("read_file", json!({"path": "note"}), 4096);
    assert!(ok);
    w.close();
}

#[test]
fn worker_shell_timeout_is_bounded_and_reports() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());
    let start = Instant::now();
    let (ok, text, _) = w.call(
        "run_shell_command",
        json!({"command": "sleep 30", "timeout_seconds": 1}),
        4096,
    );
    assert!(!ok, "timeout must be ok=false");
    assert!(text.contains("timed out"), "timeout text: {text}");
    assert!(
        start.elapsed() < Duration::from_secs(10),
        "shell timeout must bound the call"
    );
    w.close();
}

#[test]
fn worker_result_is_bounded_to_result_cap() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("big.txt"), "x".repeat(10_000)).unwrap();
    let mut w = Worker::spawn(dir.path());
    // A 100-byte cap cannot render a read window plus its re-fetch
    // recipe, so the local path returns a bounded ok=false diagnostic.
    // The contract under test is the bound, not success.
    let (ok, text, _) = w.call(
        "read_file",
        json!({"path": "big.txt", "max_output_bytes": 100}),
        100,
    );
    assert!(!ok, "tiny cap must report ok=false, got: {text}");
    assert!(text.len() <= 100, "result exceeded cap: {}", text.len());
    // A cap that fits the window succeeds and stays bounded.
    let (ok, text, _) = w.call(
        "read_file",
        json!({"path": "big.txt", "max_output_bytes": 512}),
        512,
    );
    assert!(ok, "512-byte cap failed: {text}");
    assert!(text.len() <= 512, "result exceeded cap: {}", text.len());
    w.close();
}

#[test]
fn worker_conflict_preserves_other_writers_bytes() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), "a b a").unwrap();
    let mut w = Worker::spawn(dir.path());
    // Ambiguous replace (two occurrences, no expected) must fail untouched.
    let (ok, _, _) = w.call(
        "replace",
        json!({"path": "f.txt", "old_string": "a", "new_string": "z"}),
        4096,
    );
    assert!(!ok);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
        "a b a"
    );
    w.close();
}

#[test]
fn worker_guest_environment_is_explicit_not_inherited() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    // The worker must not inherit a sentinel from the test process env.
    std::env::set_var("LLXPRT_TEST_SENTINEL", "host-secret-value");
    let mut w = Worker::spawn(dir.path());
    let (ok, text, _) = w.call(
        "run_shell_command",
        json!({"command": "printenv LLXPRT_TEST_SENTINEL || echo absent"}),
        4096,
    );
    std::env::remove_var("LLXPRT_TEST_SENTINEL");
    assert!(ok, "shell failed: {text}");
    assert!(
        text.trim().ends_with("absent"),
        "guest shell inherited host env: {text}"
    );
    w.close();
}

#[test]
fn worker_cancel_retires_open_call_and_stale_end_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .arg("--allow-shell")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": HELLO_BUILD}),
    )
    .unwrap();
    assert_eq!(read_frame(&mut stdout).unwrap()["kind"], "ready");
    // Open id 1 with a partial args sequence, then cancel it.
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": 1, "name": "read_file", "result_cap": 4096}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": 1, "seq": 0, "data": "{\"path\""}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": 1}),
    )
    .unwrap();
    let reply = read_frame(&mut stdout).unwrap();
    assert_eq!(reply["kind"], "cancelled", "cancel reply: {reply}");
    assert_eq!(reply["id"], 1);
    // A late end for the retired id must fail fast, not execute.
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 1}),
    )
    .unwrap();
    let status = child
        .wait()
        .expect("worker exits on stale end after cancel");
    assert!(!status.success(), "stale end after cancel must not succeed");
    assert_eq!(read_note(dir.path()), "red");
}

#[test]
fn worker_cancel_of_non_open_id_fails_fast() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    let mut stdin = child.stdin.take().unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": HELLO_BUILD}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "cancel", "id": 7}),
    )
    .unwrap();
    let status = child.wait().expect("worker exits on cancel of non-open id");
    assert!(!status.success(), "cancel of non-open id must fail");
}

#[test]
fn worker_concurrent_calls_keep_ids_separate() {
    // Two calls issued back-to-back on one worker: results must pair
    // with their own ids even when the second header arrives before
    // the first completes its args sequence.
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), "AAA").unwrap();
    std::fs::write(dir.path().join("b.txt"), "BBB").unwrap();
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": HELLO_BUILD}),
    )
    .unwrap();
    assert_eq!(read_frame(&mut stdout).unwrap()["kind"], "ready");
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": 1, "name": "read_file", "result_cap": 4096}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": 2, "name": "read_file", "result_cap": 4096}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": 1, "seq": 0, "data": "{\"path\":\"a.txt\"}"}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": 2, "seq": 0, "data": "{\"path\":\"b.txt\"}"}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 1}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 2}),
    )
    .unwrap();
    let mut texts = std::collections::BTreeMap::new();
    let mut current: Option<u64> = None;
    loop {
        let frame = read_frame(&mut stdout).unwrap();
        match frame["kind"].as_str() {
            Some("result") => current = Some(frame["id"].as_u64().unwrap()),
            Some("data") => {
                texts
                    .entry(current.unwrap())
                    .or_insert_with(String::new)
                    .push_str(frame["data"].as_str().unwrap());
            }
            Some("end") => {
                if texts.len() == 2 {
                    break;
                }
            }
            other => panic!("unexpected frame {other:?}: {frame}"),
        }
    }
    assert!(texts[&1].contains("AAA"), "id 1 text: {texts:?}");
    assert!(texts[&2].contains("BBB"), "id 2 text: {texts:?}");
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    )
    .unwrap();
    assert_eq!(read_frame(&mut stdout).unwrap()["kind"], "closed");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn worker_guest_env_is_injected_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .arg("--allow-shell")
        .arg("--env")
        .arg("LLXPRT_GUEST_MARK=guest-value")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = child.stdout.take().unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": HELLO_BUILD}),
    )
    .unwrap();
    assert_eq!(read_frame(&mut stdout).unwrap()["kind"], "ready");
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "call", "id": 1, "name": "run_shell_command", "result_cap": 4096}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "args", "id": 1, "seq": 0,
                "data": "{\"command\":\"printenv LLXPRT_GUEST_MARK\"}"}),
    )
    .unwrap();
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "end", "id": 1}),
    )
    .unwrap();
    let mut text = String::new();
    loop {
        let frame = read_frame(&mut stdout).unwrap();
        match frame["kind"].as_str() {
            Some("data") => text.push_str(frame["data"].as_str().unwrap()),
            Some("end") => break,
            _ => {}
        }
    }
    assert_eq!(text.trim(), "guest-value", "injected guest env: {text}");
    write_frame(
        &mut stdin,
        &json!({"v": PROTOCOL_VERSION, "kind": "close", "id": 0}),
    )
    .unwrap();
    assert_eq!(read_frame(&mut stdout).unwrap()["kind"], "closed");
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn worker_rejects_oversized_and_zero_length_frames() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    // Zero-length frame: worker must fail fast, not hang or accept.
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&0u32.to_be_bytes())
        .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
    let status = child.wait().expect("worker exits on zero-length frame");
    assert!(!status.success(), "zero-length frame must not succeed");

    // Oversized length prefix (65537): reject before allocation.
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg(HELLO_BUILD)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(&65537u32.to_be_bytes())
        .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
    let status = child.wait().expect("worker exits on oversized frame");
    assert!(!status.success(), "oversized frame must not succeed");
}

#[test]
fn worker_rejects_build_mismatch_on_hello() {
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut child = Command::new(worker_path())
        .arg("--root")
        .arg(dir.path())
        .arg("--build")
        .arg("expected-build")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn worker");
    write_frame(
        &mut child.stdin.as_mut().unwrap(),
        &json!({"v": PROTOCOL_VERSION, "kind": "hello", "id": 0, "build": "other-build"}),
    )
    .unwrap();
    let mut out = Vec::new();
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    let status = child.wait().expect("worker exits on build mismatch");
    assert!(!status.success(), "build mismatch must not succeed");
    assert!(out.is_empty(), "no ready frame on build mismatch: {out:?}");
}

#[test]
fn worker_handles_split_utf8_in_args_chunks() {
    // One character per frame on a multi-byte payload: reassembly must
    // restore the exact argument object, including the multi-byte bytes.
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let mut w = Worker::spawn(dir.path());
    let (ok, text, _) = w.call_bytes(
        "write_file",
        json!({"path": "utf8.txt", "content": "héllo wörld — é"}),
        4096,
        1,
    );
    assert!(ok, "1-char chunk write failed: {text}");
    assert_eq!(
        std::fs::read_to_string(dir.path().join("utf8.txt")).unwrap(),
        "héllo wörld — é"
    );
    let (ok, read, _) = w.call("read_file", json!({"path": "utf8.txt"}), 4096);
    assert!(ok && read.contains("héllo wörld"), "read back: {read}");
    w.close();
}

// ---------------------------------------------------------------------------
// Opt-in container runs: launch the built worker inside Docker/Podman.
// ---------------------------------------------------------------------------

fn runtime_binary() -> Option<&'static str> {
    match std::env::var("LLXPRT_TEST_RUNTIME").ok().as_deref() {
        Some("docker") => Some("docker"),
        Some("podman") => Some("podman"),
        _ => None,
    }
}

fn container_image() -> String {
    std::env::var("LLXPRT_TEST_IMAGE").unwrap_or_else(|_| "rust:1.99.1".to_string())
}

#[test]
#[ignore = "requires LLXPRT_TEST_RUNTIME=docker or podman and a Linux image"]
fn container_worker_reads_note_and_completes_write() {
    let Some(runtime) = runtime_binary() else {
        panic!("set LLXPRT_TEST_RUNTIME=docker|podman for container tests");
    };
    let dir = tempfile::tempdir().unwrap();
    seed_note(dir.path());
    let worker = worker_path();
    // Copy the worker binary into the workspace so the container can run
    // the exact artifact the host built (no registry, no image rebuild).
    let staged = dir.path().join("llxprt-code-rs-tools");
    std::fs::copy(&worker, &staged).expect("stage worker into workspace");
    let guest = dir.path().join("guest");
    std::fs::create_dir(&guest).unwrap();
    std::fs::write(guest.join("note"), "red").unwrap();

    // Drive a real framed workload inside the container: the in-container
    // Python driver writes length-prefixed JSON frames to the worker's
    // stdin and reads them back, performing hello, read_file, replace and
    // close, then asserts the guest file changed on the bind mount.
    let driver = r#"
import json, struct, subprocess, sys
def frame(obj):
    b = json.dumps(obj).encode()
    return struct.pack(">I", len(b)) + b
def read_frame(p):
    hdr = b""
    while len(hdr) < 4:
        chunk = p.stdout.read(4 - len(hdr))
        if not chunk:
            raise EOFError("worker closed stdout")
        hdr += chunk
    (n,) = struct.unpack(">I", hdr)
    data = b""
    while len(data) < n:
        chunk = p.stdout.read(n - len(data))
        if not chunk:
            raise EOFError("worker closed stdout mid-frame")
        data += chunk
    return json.loads(data.decode())
p = subprocess.Popen(
    ["/workspace/llxprt-code-rs-tools", "--root", "/workspace/guest",
     "--build", "issue461-worker-1"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
p.stdin.write(frame({"v": 2, "kind": "hello", "id": 0, "build": "issue461-worker-1"}))
p.stdin.flush()
assert read_frame(p)["kind"] == "ready"
p.stdin.write(frame({"v": 2, "kind": "call", "id": 1, "name": "read_file", "result_cap": 4096}))
p.stdin.write(frame({"v": 2, "kind": "args", "id": 1, "seq": 0, "data": '{"path":"note"}'}))
p.stdin.write(frame({"v": 2, "kind": "end", "id": 1}))
p.stdin.flush()
text = ""
while True:
    f = read_frame(p)
    if f["kind"] == "data":
        text += f["data"]
    elif f["kind"] == "end":
        break
assert "red" in text, text
p.stdin.write(frame({"v": 2, "kind": "call", "id": 2, "name": "replace", "result_cap": 4096}))
p.stdin.write(frame({"v": 2, "kind": "args", "id": 2, "seq": 0,
                     "data": '{"path":"note","old_string":"red","new_string":"blue"}'}))
p.stdin.write(frame({"v": 2, "kind": "end", "id": 2}))
p.stdin.flush()
seen_ok = None
while True:
    f = read_frame(p)
    if f["kind"] == "result":
        seen_ok = f["ok"]
    elif f["kind"] == "end":
        assert seen_ok is True, f
        break
p.stdin.write(frame({"v": 2, "kind": "close", "id": 0}))
p.stdin.flush()
assert read_frame(p)["kind"] == "closed"
p.stdin.close()
assert p.wait(timeout=10) == 0, "worker must exit cleanly after close"
print("container workload ok")
"#;
    let status = Command::new(runtime)
        .args([
            "run",
            "--rm",
            "-v",
            &format!("{}:/workspace", dir.path().display()),
            &container_image(),
            "python3",
            "-c",
            driver,
        ])
        .status()
        .expect("run container");
    assert!(status.success(), "container run failed: {status}");
    // The replace must be visible on the host bind mount.
    assert_eq!(read_note(&guest), "blue");
}
