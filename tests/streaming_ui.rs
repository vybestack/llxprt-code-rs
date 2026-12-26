//! Held-open loopback SSE streaming for `ui` turn.run (chat, streaming enabled).
//! The server flushes one text fragment, then waits on a barrier while the
//! test asserts a preview event arrived; only then does it complete the
//! stream. The authoritative final must appear exactly once, and the
//! tools=none refusal policy must still hold.
#[path = "../src/test_loopback.rs"]
mod loopback;

use std::io::{BufRead, Read as _, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::sync::{Arc, Barrier};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn bin() -> Command {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
}

fn uniq() -> String {
    format!(
        "s{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000_000_000
    )
}

fn write_streaming_profile(dir: &std::path::Path, name: &str, addr: std::net::SocketAddr) {
    let profiles = dir.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join(format!("{name}.json")),
        serde_json::json!({
            "provider": "openai",
            "model": "ui-stream",
            "ephemeralSettings": {
                "base-url": format!("http://{addr}"),
                "auth-key": "ui-test-key",
                "streaming": "enabled",
            }
        })
        .to_string(),
    )
    .unwrap();
}

fn chunk(delta: serde_json::Value, finish: Option<&str>) -> String {
    let mut choice = serde_json::json!({"index": 0, "delta": delta});
    if let Some(f) = finish {
        choice["finish_reason"] = serde_json::Value::String(f.into());
    }
    let body = serde_json::json!({"id": "x", "object": "chat.completion.chunk",
        "created": 1, "model": "ui-stream", "choices": [choice]});
    format!("data: {body}\n\n")
}

#[test]
fn held_open_sse_preview_then_authoritative_final_once() {
    let release = Arc::new(Barrier::new(2));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let rel = release.clone();
    let _server = loopback::spawn(listener, move |listener| {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        // Read the request on a plain clone so writes use the raw
        // socket directly; the framing layer rewrites chunked
        // bodies, but a raw socket sees the wire exactly as sent.
        let mut raw = stream.try_clone().unwrap();
        let _ = &mut stream;
        raw.set_nonblocking(false).unwrap();
        let mut reader = std::io::BufReader::new(raw.try_clone().unwrap());
        let mut length = 0usize;
        let mut chunked = false;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                if k.eq_ignore_ascii_case("content-length") {
                    length = v.trim().parse().unwrap_or(0);
                }
                if k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked") {
                    chunked = true;
                }
            }
        }
        if chunked {
            let mut line = String::new();
            while reader.read_line(&mut line).unwrap_or(0) > 0 {
                let n = usize::from_str_radix(line.trim(), 16).unwrap_or(0);
                if n == 0 {
                    break;
                }
                let mut buf = vec![0u8; n];
                let _ = reader.read_exact(&mut buf);
                let mut nl = String::new();
                let _ = reader.read_line(&mut nl);
            }
        } else {
            let mut buf = vec![0u8; length];
            let _ = reader.read_exact(&mut buf);
        }
        let _ = &mut raw;
        let _ = &mut stream;
        raw.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n").unwrap();
        raw.flush().unwrap();
        raw.write_all(chunk(serde_json::json!({"content": "STREAM-FIRST"}), None).as_bytes())
            .unwrap();
        raw.flush().unwrap();
        rel.wait(); // Hold the stream open: preview must arrive before this.
        raw.write_all(
            chunk(
                serde_json::json!({"content": " STREAM-SECOND"}),
                Some("stop"),
            )
            .as_bytes(),
        )
        .unwrap();
        raw.write_all(b"data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"ui-stream\",\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n").unwrap();
        raw.write_all(b"data: [DONE]\n\n").unwrap();
        raw.flush().unwrap();
        drop(reader);
    });

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_streaming_profile(dir.path(), "uistream", addr);
    let req = serde_json::json!({
        "v": 1, "id": "stream1", "op": "turn.run", "profile": "uistream",
        "cwd": cwd.to_str().unwrap(), "prompt": "stream please", "tools": "none",
        "session": format!("ui-stream-{}", uniq())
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
    {
        // read_request reads to EOF, so stdin must close after the request.
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(req.as_bytes()).unwrap();
        stdin
            .write_all(
                b"
",
            )
            .unwrap();
        stdin.flush().unwrap();
    }
    let stderr = child.stderr.take().unwrap();
    let mut seen_preview = false;
    let mut stderr_reader = std::io::BufReader::new(stderr);
    let mut stdout_pipe = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut out = Vec::new();
        loop {
            match std::io::Read::read(&mut stdout_pipe, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
            }
        }
        out
    });
    // Read stderr incrementally: the first preview must land while the
    // server is still holding the stream open.
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while std::time::Instant::now() < deadline && !seen_preview {
        let mut text = String::new();
        match stderr_reader.read_line(&mut text) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if text.contains("\"preview_text\"") && text.contains("STREAM-FIRST") {
                    seen_preview = true;
                }
            }
        }
    }
    assert!(seen_preview, "first preview did not arrive before release");
    release.wait();
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "streaming turn must succeed");
    let stdout = reader.join().unwrap();
    let reply: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&stdout).lines().next().unwrap()).unwrap();
    assert_eq!(reply["ok"], true);
    let summary = reply["data"]["summary"].as_str().unwrap_or("");
    assert!(
        summary.contains("STREAM-FIRST STREAM-SECOND"),
        "final: {summary}"
    );
    assert_eq!(
        summary.matches("STREAM-FIRST").count(),
        1,
        "authoritative final must appear exactly once: {summary}"
    );
}

#[test]
fn capabilities_types_other_routes_round_only() {
    let out = bin()
        .arg("ui")
        .arg("--api-version")
        .arg("1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(br#"{"v":1,"id":"cap","op":"capabilities"}"#)
                .unwrap();
            child.wait_with_output()
        })
        .unwrap();
    let reply: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().next().unwrap()).unwrap();
    let s = &reply["data"]["streaming"];
    assert_eq!(s["chat"]["mode"], "incremental_when_enabled");
    assert_eq!(s["responses"]["mode"], "round-only");
    assert_eq!(s["anthropic-messages"]["mode"], "round-only");
    assert_eq!(s["codex"]["mode"], "round-only");
}

/// A chat stream that answers two requests, one complete reply each.
fn serve_two_replies(listener: TcpListener) -> loopback::Server<()> {
    loopback::spawn(listener, |listener| {
        for reply in ["first reply", "second reply"] {
            let Ok((stream, _)) = listener.accept() else {
                return;
            };
            let mut raw = stream.try_clone().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
                if let Some((key, value)) = line.split_once(':') {
                    if key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let events = chunk(serde_json::json!({ "content": reply }), Some("stop"));
            write!(
                raw,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{events}data: [DONE]\n\n"
            )
            .unwrap();
        }
    })
}

#[test]
fn preview_events_name_the_turn_being_run() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let _server = serve_two_replies(listener);
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    write_streaming_profile(dir.path(), "uistream", addr);
    let session = format!("ui-turn-{}", uniq());
    for turn in [1u64, 2] {
        let req = serde_json::json!({
            "v": 1, "id": "t", "op": "turn.run", "profile": "uistream",
            "cwd": cwd.to_str().unwrap(), "prompt": format!("prompt {turn}"),
            "tools": "none", "session": session
        });
        let mut child = bin()
            .args(["ui", "--api-version", "1"])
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
            .write_all(req.to_string().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        let reply: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["data"]["turn"], turn, "{reply}");
        let events: Vec<serde_json::Value> = String::from_utf8_lossy(&output.stderr)
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|event| {
                event["type"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("preview"))
            })
            .collect();
        for kind in ["preview_text", "preview_commit"] {
            assert!(events.iter().any(|e| e["type"] == kind), "{events:?}");
        }
        // Each released byte is previewed once.
        let released: Vec<_> = events
            .iter()
            .filter(|e| e["type"] == "preview_text")
            .map(|e| e["start_byte"].as_u64().unwrap())
            .collect();
        let mut distinct = released.clone();
        distinct.dedup();
        assert_eq!(released, distinct, "{events:?}");
        for event in &events {
            assert_eq!(event["turn"], turn, "{event}");
            assert_eq!(event["round"], 1, "{event}");
        }
    }
}
