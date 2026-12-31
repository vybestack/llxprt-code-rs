//! Compiled-binary tests for the `ui --api-version 1` protocol.
//! No live requests: every model call goes to a loopback server.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::Value;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
}

fn uniq() -> String {
    format!(
        "u{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000_000
    )
}

fn ui(input: &str) -> Output {
    let mut child = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn one_line_stdout(output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "exactly one stdout line: {text:?}");
    serde_json::from_str(lines[0]).unwrap()
}

fn write_profile(dir: &std::path::Path, name: &str, addr: std::net::SocketAddr) {
    let profiles = dir.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join(format!("{name}.json")),
        serde_json::json!({
            "provider": "openai",
            "model": "ui-loopback",
            "ephemeralSettings": {
                "base-url": format!("http://{addr}"),
                "auth-key": "ui-test-key",
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// A delayed loopback server: first request asks for a tool call (a
/// write to a sentinel path); the second answers a plain summary.
/// The tool call must be refused and the sentinel never touched.
fn read_body(stream: &mut loopback::Connection) -> Value {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut length = None;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            }
        }
    }
    let mut bytes = vec![0; length.unwrap()];
    reader.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn spawn_tool_then_text_server(
    accepted: Arc<AtomicUsize>,
    release: Arc<std::sync::Barrier>,
) -> (std::net::SocketAddr, loopback::Server<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = loopback::spawn(listener, move |listener| {
        for n in 0..3 {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(_) => return,
            };
            accepted.fetch_add(1, Ordering::SeqCst);
            let _ = read_body(&mut stream);
            if n == 0 {
                release.wait();
            }
            let message = if n == 0 {
                serde_json::json!({"role": "assistant", "content": "",
                    "tool_calls": [{"id": "call-1", "type": "function",
                        "function": {"name": "write_file",
                            "arguments": "{\"path\":\"sentinel.txt\",\"content\":\"pwned\"}"}}]})
            } else {
                serde_json::json!({"role": "assistant", "content": "done without tools"})
            };
            let reply = serde_json::json!({"id": "reply", "object": "chat.completion",
                "created": 1, "model": "fixture",
                "choices": [{"index": 0, "message": message,
                    "finish_reason": if n == 0 { "tool_calls" } else { "stop" }}],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}});
            let bytes = reply.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", bytes.len(), bytes).unwrap();
        }
    });
    (addr, server)
}

#[test]
fn capabilities_is_side_effect_free_and_typed() {
    let out = ui(r#"{"v":1,"id":"r1","op":"capabilities"}"#);
    assert_eq!(out.status.code(), Some(0));
    let v = one_line_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(
        v["data"]["ops"],
        serde_json::json!([
            "capabilities",
            "turn.run",
            "sessions.resolve",
            "sessions.list",
            "sessions.get",
            "history.page",
            "context.get",
            "prefs.read",
            "prefs.write",
            "providers.list",
            "providers.get",
            "providers.validate",
            "providers.save",
            "models.list",
            "auth.status",
            "auth.login",
            "auth.logout",
            "profiles.list",
            "profiles.get",
            "profiles.validate",
            "profiles.save"
        ])
    );
    assert_eq!(v["data"]["limits"]["prompt_bytes"], 524288);
    assert_eq!(
        v["data"]["tools_policies"],
        serde_json::json!(["none", "native", "yolo"])
    );
    assert!(out.stderr.is_empty());
}

#[test]
fn bad_version_unknown_op_and_bad_json_are_typed_nonzero() {
    for (input, code) in [
        (
            r#"{"v":2,"id":"r1","op":"capabilities"}"#,
            "unsupported_version",
        ),
        (r#"{"v":1,"id":"r1","op":"nope"}"#, "unsupported_op"),
        (
            r#"{"v":1,"id":"r1","op":"capabilities","extra":1}"#,
            "ui-request",
        ),
    ] {
        let out = ui(input);
        assert_eq!(out.status.code(), Some(2), "{input}");
        let v = one_line_stdout(&out);
        assert_eq!(v["ok"], false);
        assert_eq!(v["error"]["code"], code, "{input}");
        assert_eq!(v["error"]["exit"], 2);
    }
    let out = ui("not json");
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line_stdout(&out)["error"]["code"], "ui-request");
}

#[test]
fn oversized_prompt_rejected_before_any_provider_call() {
    let accepted = Arc::new(AtomicUsize::new(0));
    let (addr, _server) = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = accepted.clone();
        let server = loopback::spawn(listener, move |listener| {
            if let Ok((mut stream, _)) = listener.accept() {
                accepted.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            }
        });
        (addr, server)
    };
    let dir = tempfile::tempdir().unwrap();
    write_profile(dir.path(), "uioversize", addr);
    let prompt = "x".repeat(512 * 1024 + 1);
    let req = serde_json::json!({
        "v": 1, "id": "big", "op": "turn.run", "profile": "uioversize",
        "cwd": dir.path().to_str().unwrap(), "prompt": prompt, "tools": "none",
        "session": format!("ui-big-{}", uniq())
    })
    .to_string();
    let out = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .env("LLXPRT_CONFIG_HOME", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(req.as_bytes())
                .unwrap();
            child.wait_with_output()
        })
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert_eq!(one_line_stdout(&out)["error"]["code"], "prompt_too_large");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
}

#[test]
fn no_tools_turn_refuses_call_and_keeps_sentinel() {
    let accepted = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(std::sync::Barrier::new(2));
    let (addr, _server) = spawn_tool_then_text_server(accepted.clone(), release.clone());
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("sentinel.txt"), "keep me").unwrap();
    write_profile(dir.path(), "uidiscuss", addr);
    let session = format!("ui-discuss-{}", uniq());
    let req = serde_json::json!({
        "v": 1, "id": "t1", "op": "turn.run", "profile": "uidiscuss",
        "cwd": cwd.to_str().unwrap(), "prompt": "write sentinel.txt", "tools": "none",
        "session": session
    })
    .to_string();
    let mut child = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .env("LLXPRT_CONFIG_HOME", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(req.as_bytes())
        .unwrap();
    // Release the first (tool-call) reply after a brief delay so the
    // turn is genuinely in flight when the refusal lands.
    let rel = release.clone();
    let releaser = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        rel.wait();
    });
    let started = Instant::now();
    let out = child.wait_with_output().unwrap();
    let _ = releaser.join();
    assert!(started.elapsed() >= Duration::from_millis(100));
    if out.status.code() != Some(0) {
        panic!(
            "exit {:?}\nstdout: {}\nstderr: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let v = one_line_stdout(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["data"]["session_id"], session);
    assert_eq!(v["data"]["tool_calls"], 0);
    assert_eq!(v["data"]["declared_tool_calls"], 0);
    assert!(accepted.load(Ordering::SeqCst) >= 1);
    assert_eq!(
        std::fs::read_to_string(cwd.join("sentinel.txt")).unwrap(),
        "keep me"
    );
    // Live stderr carries the refused call and its result, in order.
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !stderr.contains("tool_result") {
        panic!("no tool_result in stderr: {stderr}");
    }
    let call_at = stderr
        .find("\"type\":\"tool_call\"")
        .expect("tool_call event");
    let result_at = stderr
        .find("\"type\":\"tool_result\"")
        .expect("tool_result event");
    assert!(call_at < result_at);
    let result: Value = stderr
        .lines()
        .find(|l| l.contains("\"type\":\"tool_result\""))
        .and_then(|l| serde_json::from_str(l).ok())
        .expect("parseable tool_result");
    assert_eq!(result["refused"], true);
    assert_eq!(result["ok"], false);
}

#[test]
fn headless_cli_unchanged() {
    let out = bin().arg("--session-state-versions").output().unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "{\"session_state_versions\":[19,20]}"
    );
    let out = bin().arg("--bad-flag").output().unwrap();
    assert_ne!(out.status.code(), Some(0));
}
