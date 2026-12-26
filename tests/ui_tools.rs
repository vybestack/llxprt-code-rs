//! Compiled-worker tests for explicit UI tool policies, using loopback providers only.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

fn unique() -> String {
    format!(
        "tools-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

fn read_body(stream: &mut loopback::Connection) -> Value {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse::<usize>().unwrap();
            }
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).unwrap();
    serde_json::from_slice(&body).unwrap()
}

fn profile(root: &std::path::Path, address: std::net::SocketAddr) {
    let profiles = root.join("profiles");
    std::fs::create_dir_all(&profiles).unwrap();
    std::fs::write(
        profiles.join("uitools.json"),
        json!({"provider":"openai", "model":"ui-loopback", "ephemeralSettings": {
            "base-url": format!("http://{address}"), "auth-key":"test-only"
        }})
        .to_string(),
    )
    .unwrap();
}

fn completion(message: Value, finish: &str) -> Value {
    json!({"id":"reply", "object":"chat.completion", "created":1, "model":"fixture",
        "choices":[{"index":0,"message":message,"finish_reason":finish}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

fn execute(
    policy: &str,
    tool: &str,
    arguments: Value,
) -> (tempfile::TempDir, std::path::PathBuf, Value) {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("private-workspace");
    std::fs::create_dir(&cwd).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    profile(root.path(), address);
    let replies = vec![
        completion(
            json!({"role":"assistant", "content":"", "tool_calls":[{
                "id":"call-1", "type":"function", "function":{"name":tool,
                    "arguments":arguments.to_string()}
            }]}),
            "tool_calls",
        ),
        completion(json!({"role":"assistant", "content":"finished"}), "stop"),
    ];
    let server = loopback::spawn(listener, move |listener| {
        for reply in replies {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_body(&mut stream);
            let body = reply.to_string();
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        }
    });
    let request = json!({"v":1,"id":"tool-turn","op":"turn.run", "profile":"uitools",
        "cwd":cwd,"prompt":"perform the requested tool action", "tools":policy,
        "session":unique()})
    .to_string();
    let mut child = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .args(["ui", "--api-version", "1"])
        .env("LLXPRT_CONFIG_HOME", root.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(request.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    server.join().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["ok"], true);
    (root, cwd, reply)
}

#[test]
fn native_executes_file_write_without_allow_shell() {
    let (_root, cwd, reply) = execute(
        "native",
        "write_file",
        json!({
            "path":"native.txt", "content":"native write"
        }),
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("native.txt")).unwrap(),
        "native write"
    );
    assert_eq!(reply["data"]["tool_calls"], 1);
}

#[test]
fn native_refuses_shell_tool() {
    let (_root, cwd, reply) = execute(
        "native",
        "run_shell_command",
        json!({
            "command":"printf forbidden > native-shell.txt"
        }),
    );
    assert!(!cwd.join("native-shell.txt").exists());
    assert_eq!(reply["data"]["tool_calls"], 1);
}

#[test]
fn yolo_executes_shell_tool() {
    let (_root, cwd, reply) = execute(
        "yolo",
        "run_shell_command",
        json!({
            "command":"printf yolo > yolo.txt"
        }),
    );
    assert_eq!(
        std::fs::read_to_string(cwd.join("yolo.txt")).unwrap(),
        "yolo"
    );
    assert_eq!(reply["data"]["tool_calls"], 1);
}

#[test]
fn missing_reads_and_invalid_policies_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    for (tools, expected) in [
        (None, "missing_tools"),
        (Some("reads"), "unsupported_tools_policy"),
        (Some("future"), "ui-request"),
    ] {
        let mut request = json!({"v":1,"id":"refuse","op":"turn.run", "profile":"missing",
            "cwd":root.path(), "prompt":"do not run", "session":unique()});
        if let Some(policy) = tools {
            request["tools"] = json!(policy);
        }
        let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
            .args(["ui", "--api-version", "1"])
            .env("LLXPRT_CONFIG_HOME", root.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = output;
        output
            .stdin
            .take()
            .unwrap()
            .write_all(request.to_string().as_bytes())
            .unwrap();
        let output = output.wait_with_output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(reply["error"]["code"], expected);
    }
}
