use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
fn bin(root: &std::path::Path) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    c.env_clear()
        .env("HOME", root)
        .env("LLXPRT_CONFIG_HOME", root)
        .current_dir(root);
    c
}
#[test]
fn invalid_first_is_terminal_without_session() {
    for bytes in [
        b"{\"prompt\":\"hi\"}".to_vec(),
        vec![255, 10],
        b"\n".to_vec(),
        b"{}\n".to_vec(),
        b"[\"not an object\"]\n".to_vec(),
        format!("{}\n", json!({"prompt":"x".repeat(524289)})).into_bytes(),
        format!("{}{}\n", " ".repeat(1048576), json!({"prompt":"hi"})).into_bytes(),
    ] {
        let root = tempfile::tempdir().unwrap();
        let mut child = bin(root.path())
            .arg("--jsonl")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(&bytes);
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(2));
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["kind"], "final", "{v}");
        assert!(!root.path().join("code-rs-sessions").exists());
    }
}
#[allow(dead_code)]
#[path = "../src/test_loopback.rs"]
mod loopback;

#[test]
fn native_versions() {
    let root = tempfile::tempdir().unwrap();
    let out = bin(root.path())
        .arg("--session-state-versions")
        .output()
        .unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&out.stdout).unwrap(),
        json!({"session_state_versions":[19,20]})
    );
}

fn fixture() -> (tempfile::TempDir, TcpListener, Command) {
    let root = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    std::fs::create_dir(root.path().join("profiles")).unwrap();
    std::fs::write(root.path().join("profiles/fixture.json"),json!({"provider":"openai","model":"fixture","ephemeralSettings":{"base-url":format!("http://{}",listener.local_addr().unwrap()),"auth-key":"local-fixture"}}).to_string()).unwrap();
    let mut cmd = bin(root.path());
    cmd.args([
        "--profile",
        "fixture",
        "--session",
        "r1",
        "--max-tool-calls",
        "3",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped());
    (root, listener, cmd)
}
fn event(r: &mut impl BufRead) -> Value {
    let mut line = String::new();
    assert!(r.read_line(&mut line).unwrap() > 0, "missing event");
    let v: Value = serde_json::from_str(&line).unwrap();
    if v["kind"] == "final" {
        println!(
            "final: status={} version={} calls={} budget={}",
            v["result"]["status"],
            v["result"]["session_state_version"],
            v["result"]["tool_calls"],
            v["result"]["declared_tool_calls"]
        );
    }
    println!("{} {} {}", v["kind"], v["status"], v["result"]["status"]);
    v
}
fn answer(stream: &mut std::net::TcpStream, tools: bool) {
    let mut msg = json!({"role":"assistant","content":"done"});
    if tools {
        msg["tool_calls"] = json!([{"id":"a","type":"function","function":{"name":"run_shell_command","arguments":json!({"command":"echo $$ > shell.pid; while [ ! -f release ]; do sleep 0.05; done","timeout_seconds":15}).to_string()}},{"id":"b","type":"function","function":{"name":"list_directory","arguments":"{\"path\":\".\"}"}}]);
    }
    let body=json!({"id":"resp","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"finish_reason":if tools{"tool_calls"}else{"stop"},"message":msg}]}).to_string();
    write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
}
// A failed fixture assertion must never leave a worker (or its shell) behind.
struct Worker(Option<std::process::Child>);
impl std::ops::Deref for Worker {
    type Target = std::process::Child;
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for Worker {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0.as_mut().unwrap()
    }
}
impl Worker {
    fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        self.0.take().unwrap().wait_with_output()
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }
}

fn capture(listener: &TcpListener, deadline: Instant) -> (std::net::TcpStream, Value) {
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "worker never connected");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("{error}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut reader = std::io::BufReader::new(&mut stream);
    let mut length = 0;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            } else if name.eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
            {
                chunked = true;
            }
        }
    }
    let bytes = if chunked {
        loopback::dechunk_body(&mut reader).unwrap()
    } else {
        let mut b = vec![0; length];
        reader.read_exact(&mut b).unwrap();
        b
    };
    (stream, serde_json::from_slice(&bytes).unwrap())
}
#[test]
fn paused_tool() {
    demo(true, false)
}
#[test]
fn finishing() {
    demo(false, false)
}
#[test]
fn cancel_group() {
    demo(true, true)
}
fn demo(tool: bool, cancel: bool) {
    let (root, l, mut cmd) = fixture();
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut child = Worker(Some(
        cmd.args(["--allow-shell", "--jsonl"]).spawn().unwrap(),
    ));
    let mut input = child.stdin.take().unwrap();
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    input
        .write_all(b"{\"prompt\":\"first\\r\\n\\n\xe9")
        .unwrap();
    std::thread::sleep(Duration::from_millis(30));
    assert!(!root.path().join("code-rs-sessions").exists());
    input
        .write_all(b"\x9b\xaa\"}\r\n{\"prompt\":\"again\"}\n")
        .unwrap();
    let start = event(&mut output);
    assert_eq!(start["kind"], "started", "{start}");
    assert_eq!(start["nudges"], true);
    assert_eq!(event(&mut output)["status"], "rejected");
    let (mut s, req) = capture(&l, deadline);
    assert_eq!(req["messages"][1]["content"], "first\r\n\n雪");
    println!("provider input: {}", req["messages"][1]);
    let pid = root.path().join("shell.pid");
    let mut group = 0;
    if tool {
        answer(&mut s, true);
        while std::fs::read_to_string(&pid)
            .unwrap_or_default()
            .trim()
            .is_empty()
        {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        if cancel {
            let shell = std::fs::read_to_string(&pid)
                .unwrap()
                .trim()
                .parse::<i32>()
                .unwrap();
            group = unsafe { libc::getpgid(shell) };
            assert!(group > 0);
        }
    }
    input
        .write_all(b"{\"id\":\"n1\",\"nudge\":\"steer\"}\n{\"id\":\"n1\",\"nudge\":\"steer\"}\n")
        .unwrap();
    for status in ["received", "duplicate"] {
        let v = event(&mut output);
        assert_eq!(v["id"], "n1");
        assert_eq!(v["status"], status);
    }
    if cancel {
        input.write_all(b"{\"cancel\":true}\n").unwrap();
        assert_eq!(event(&mut output)["kind"], "cancel.ack");
    } else if tool {
        std::fs::write(root.path().join("release"), []).unwrap();
        assert_eq!(event(&mut output)["status"], "incorporated");
        let (mut s, next) = capture(&l, deadline);
        let msgs = next["messages"].as_array().unwrap();
        let tail = &msgs[msgs.len() - 3..];
        println!(
            "provider: {} {} {} {}",
            tail[0]["tool_call_id"], tail[1]["tool_call_id"], tail[2]["role"], tail[2]["content"]
        );
        assert_eq!(tail[0]["tool_call_id"], "a");
        assert_eq!(tail[1]["tool_call_id"], "b");
        assert_eq!(tail[2]["role"], "user");
        assert_eq!(tail[2]["content"], "steer");
        assert_eq!(next.to_string().matches("\"steer\"").count(), 1);
        assert_eq!(req["tools"], next["tools"]);
        answer(&mut s, false);
        assert_eq!(event(&mut output)["status"], "sent");
    } else {
        answer(&mut s, false);
    }
    if !tool || cancel {
        assert_eq!(event(&mut output)["status"], "too_late");
    }
    let v = event(&mut output);
    assert_eq!(v["kind"], "final", "{v}");
    assert_eq!(v["result"]["session_state_version"], 20);
    if !cancel {
        assert_eq!(v["result"]["tool_calls"], if tool { 2 } else { 0 });
        assert_eq!(v["result"]["declared_tool_calls"], 3);
    }
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let exit = child.wait_with_output().unwrap().status;
    println!("{exit}");
    assert_eq!(exit.success(), !cancel);
    assert!(output.fill_buf().unwrap().is_empty());
    assert!(l.accept().is_err());
    let dir = root.path().join("code-rs-sessions");
    use llxprt_code_rs::session::log_file::{nudge::Status, Store};
    let store = Store::open_read_only(&dir, "r1", root.path()).unwrap();
    let records = store.latest_nudges().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].input.id, "n1");
    assert_eq!(
        records[0].status,
        if tool && !cancel {
            Status::Sent
        } else {
            Status::TooLate
        }
    );
    drop(store);
    if !cancel {
        let verification = bin(root.path())
            .args(["verify", "--session", "r1"])
            .output()
            .unwrap();
        assert_eq!(rows(&verification)[0]["session_state_version"], 20);
        assert!(verification.status.success());
    }
    if cancel {
        let shell = std::fs::read_to_string(pid)
            .unwrap()
            .trim()
            .parse::<i32>()
            .unwrap();
        while unsafe { libc::kill(shell, 0) == 0 || libc::kill(-group, 0) == 0 } {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn wait(mut child: Worker) -> std::process::Output {
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "worker did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    child.wait_with_output().unwrap()
}
fn post(command: &mut Command, bytes: &[u8]) -> Worker {
    let mut child = Worker(Some(command.spawn().unwrap()));
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    child
}
fn rows(out: &std::process::Output) -> Vec<Value> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
#[test]
fn plain_input_preserved_and_v19_rejects_without_mutation() {
    for argument in [true, false] {
        let (root, l, mut command) = fixture();
        let prompt = "{\"prompt\":\"literal\"}\r\n\r\n{\"nudge\":\"also literal\"}";
        let child = if argument {
            post(command.args(["--prompt", prompt]), b"not the argument")
        } else {
            post(&mut command, prompt.as_bytes())
        };
        let (mut s, req) = capture(&l, Instant::now() + Duration::from_secs(15));
        assert_eq!(req["messages"][1]["content"], prompt);
        answer(&mut s, false);
        let out = wait(child);
        assert!(out.status.success());
        let v = rows(&out);
        assert_eq!(v.len(), 1);
        assert_eq!(v[0]["session_state_version"], 19);
        let log = root.path().join("code-rs-sessions/r1.0001.log");
        let before = std::fs::read(&log).unwrap();
        let replay = post(
            bin(root.path())
                .args([
                    "--profile",
                    "fixture",
                    "--session",
                    "r1",
                    "--turn",
                    "1",
                    "--jsonl",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped()),
            format!(
                "{}\n{{\"id\":\"x\",\"nudge\":\"no\"}}\n",
                json!({"prompt":prompt})
            )
            .as_bytes(),
        );
        let out = wait(replay);
        let v = rows(&out);
        assert!(out.status.success(), "{v:?}");
        assert_eq!(v[0]["nudges"], false);
        assert_eq!(v[1]["status"], "unsupported", "{v:?}");
        assert_eq!(v[2]["result"]["replayed"], true);
        assert_eq!(before, std::fs::read(log).unwrap());
        assert!(l.accept().is_err());
    }
}
#[test]
fn malformed_controls_stay_out_and_eof_is_not_cancel() {
    let (_root, l, mut command) = fixture();
    let mut lines=b"{\"prompt\":\"go\"}\n\n{\n\xff\n[true]\n{\"prompt\":\"second\"}\n{\"id\":\"x\",\"nudge\":\"no\",\"allow_shell\":true}\n".to_vec();
    lines.extend(format!("{}\n", json!({"id":"x","nudge":"x".repeat(8193)})).bytes());
    lines.extend(vec![32; 65537]);
    lines.extend_from_slice(b"\n{\"cancel\":true}");
    let mut child = post(command.arg("--jsonl"), &lines);
    let mut output = std::io::BufReader::new(child.stdout.take().unwrap());
    assert_eq!(event(&mut output)["kind"], "started");
    for _ in 0..9 {
        assert_eq!(event(&mut output)["status"], "rejected");
    }
    let (mut s, req) = capture(&l, Instant::now() + Duration::from_secs(15));
    assert_eq!(req["messages"][1]["content"], "go");
    assert!(!req["tools"].to_string().contains("run_shell_command"));
    answer(&mut s, false);
    assert_eq!(event(&mut output)["kind"], "final");
    assert!(wait(child).status.success());
    assert!(l.accept().is_err());
}
#[test]
fn conflict_never_reads_or_dispatches() {
    let (root, l, mut cmd) = fixture();
    let out = cmd.args(["--jsonl", "--prompt", "hi"]).output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let events = rows(&out);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["kind"], "final");
    assert_eq!(events[0]["result"]["status"], "error");
    assert!(!root.path().join("code-rs-sessions").exists());
    assert!(l.accept().is_err());
}
#[test]
fn cancel_during_provider_wait() {
    let (_root, l, mut cmd) = fixture();
    let mut child = Worker(Some(cmd.arg("--jsonl").spawn().unwrap()));
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"{\"prompt\":\"go\"}\n").unwrap();
    let (_s, _) = capture(&l, Instant::now() + Duration::from_secs(15));
    input.write_all(b"{\"cancel\":true}\n").unwrap();
    let out = wait(child);
    let v = rows(&out);
    assert_eq!(out.status.code(), Some(6), "{v:?}");
    assert_eq!(v[1]["kind"], "cancel.ack");
    assert_eq!(v[2]["result"]["error"]["code"], "cancelled");
    assert_eq!(v.len(), 3);
}

#[test]
fn crash_after_terminal_reply_does_not_readmit_nudge_id() {
    use llxprt_code_rs::session::log_file::{LogFile, RecordKind, Store};
    let (root, l, mut cmd) = fixture();
    let lines = b"{\"prompt\":\"go\"}\n{\"id\":\"n1\",\"nudge\":\"late\"}\n";
    let child = post(cmd.arg("--jsonl"), lines);
    let (mut s, _) = capture(&l, Instant::now() + Duration::from_secs(15));
    answer(&mut s, false);
    let out = wait(child);
    assert!(out.status.success());
    assert_eq!(rows(&out)[2]["status"], "too_late");
    // Leave the synced disposition but lose terminal bookkeeping.
    let dir = root.path().join("code-rs-sessions");
    let scan = LogFile::open_read_only(&dir, "r1", 1)
        .unwrap()
        .scan_back_to(RecordKind::Nudge)
        .unwrap();
    let cut = scan.suffix[0].offset.get();
    std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("r1.0001.log"))
        .unwrap()
        .set_len(cut)
        .unwrap();
    let out = wait(post(&mut cmd, lines));
    let events = rows(&out);
    assert!(out.status.success(), "{events:?}");
    assert_eq!(events[0]["nudges"], false);
    assert_eq!(events[1]["status"], "unsupported");
    assert_eq!(events[2]["kind"], "final");
    assert_eq!(events.len(), 3);
    assert!(l.accept().is_err());
    let store = Store::open_read_only(&dir, "r1", root.path()).unwrap();
    assert_eq!(store.latest_nudges().unwrap().len(), 1);
}
