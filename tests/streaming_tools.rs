//! Streamed Chat tool calls through the compiled worker: every fragment of every
//! parallel call is kept, a reissued try runs nothing twice, discussion turns run
//! nothing, and only interruptions are reissued.
#[path = "../src/test_loopback.rs"]
mod loopback;

use loopback::Connection;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn event(choices: Value, usage: Option<Value>) -> String {
    let mut body = json!({"id":"x","object":"chat.completion.chunk","created":1,
        "model":"fixture","choices":choices});
    if let Some(usage) = usage {
        body["usage"] = usage;
    }
    format!("data: {body}\n\n")
}

fn delta(delta: Value) -> String {
    event(json!([{"index":0,"delta":delta}]), None)
}

/// The finish chunk, then the separate usage chunk `include_usage` produces.
fn terminal(reason: &str) -> String {
    let finish = event(json!([{"index":0,"delta":{},"finish_reason":reason}]), None);
    let usage = event(
        json!([]),
        Some(
            json!({"prompt_tokens":7,"completion_tokens":3,"total_tokens":10,
            "completion_tokens_details":{"reasoning_tokens":2}}),
        ),
    );
    format!("{finish}{usage}data: [DONE]\n\n")
}

fn opening(index: u32, id: &str, name: &str, arguments: &str) -> Value {
    json!({"index":index,"id":id,"type":"function",
        "function":{"name":name,"arguments":arguments}})
}

fn rest(index: u32, arguments: &str) -> Value {
    json!({"index":index,"function":{"arguments":arguments}})
}

/// Two parallel calls whose openings share a chunk, as do their remaining fragments.
fn two_calls(name: &str, first: [&str; 2], second: [&str; 2]) -> String {
    let start = delta(json!({"tool_calls":[
        opening(0, "call_a", name, first[0]),
        opening(1, "call_b", name, second[0]),
    ]}));
    let end = delta(json!({"tool_calls":[rest(0, first[1]), rest(1, second[1])]}));
    format!("{start}{end}")
}

fn shell_calls() -> String {
    two_calls(
        "run_shell_command",
        [r#"{"command":"echo fir"#, r#"st >> ran.log"}"#],
        [r#"{"command":"echo seco"#, r#"nd >> ran.log"}"#],
    )
}

fn answer(text: &str) -> String {
    format!("{}{}", delta(json!({"content":text})), terminal("stop"))
}

fn read_request(stream: &mut Connection) -> Value {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
    }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

/// Run `command` against scripted SSE bodies; the last one repeats for any further
/// request so that an unwanted reissue is observed instead of hanging.
fn exchange(
    root: &Path,
    command: &mut Command,
    stdin: Option<String>,
    replies: Vec<String>,
) -> (Output, Vec<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::fs::create_dir_all(root.join("profiles")).unwrap();
    std::fs::write(
        root.join("profiles/stream.json"),
        json!({"provider":"openai","model":"fixture","ephemeralSettings":{
            "base-url":format!("http://{address}/v1"),"auth-key":"stream-private-key",
            "streaming":"enabled"}})
        .to_string(),
    )
    .unwrap();
    let (seen, requests) = std::sync::mpsc::channel();
    let _server = loopback::spawn(listener, move |listener| {
        let mut index = 0;
        while let Ok((mut stream, _)) = listener.accept() {
            seen.send(read_request(&mut stream)).unwrap();
            let body = &replies[index.min(replies.len() - 1)];
            index += 1;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
            )
            .unwrap();
        }
    });
    let mut child = command
        .env("LLXPRT_CONFIG_HOME", root)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(stdin) = stdin {
        input.write_all(stdin.as_bytes()).unwrap();
    }
    drop(input);
    let output = child.wait_with_output().unwrap();
    let requests: Vec<Value> = requests.try_iter().collect();
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    eprintln!(
        "producer={:?} status={} ok={} terminal_outcome={} error={} follow_up={:?}",
        output.status.code(),
        reply["status"],
        reply["ok"],
        reply["terminal_outcome"],
        reply["error"]["code"],
        requests.get(1).map(ids)
    );
    (output, requests)
}

fn headless(root: &Path, replies: Vec<String>) -> (Output, Vec<Value>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    command
        .args(["--session", "tools", "--profile", "stream", "--allow-shell"])
        .arg("--cwd")
        .arg(root)
        .args(["-p", "run both"]);
    exchange(root, &mut command, None, replies)
}

fn tool_results(request: &Value) -> Vec<(String, String)> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|message| message["role"] == "tool")
        .map(|message| {
            (
                message["tool_call_id"].as_str().unwrap().to_owned(),
                message["content"].to_string(),
            )
        })
        .collect()
}

fn ran(root: &Path) -> String {
    std::fs::read_to_string(root.join("ran.log")).unwrap_or_default()
}

fn ids(request: &Value) -> Vec<String> {
    tool_results(request).into_iter().map(|r| r.0).collect()
}

#[test]
fn both_parallel_calls_in_one_chunk_run_once_and_usage_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let first = format!("{}{}", shell_calls(), terminal("tool_calls"));
    let (output, requests) = headless(root.path(), vec![first, answer("done")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert_eq!(ran(root.path()), "first\nsecond\n", "{stdout}");
    assert_eq!(requests.len(), 2);
    assert_eq!(ids(&requests[1]), ["call_a", "call_b"]);
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    let call = &envelope["telemetry"]["rounds"][0];
    assert_eq!(call["input_tokens"], 7, "{envelope}");
    assert_eq!(call["reasoning_tokens"], 2, "{envelope}");
    assert!(call["ttft_ms"].is_u64(), "{envelope}");
}

#[test]
fn a_reissued_try_runs_each_call_once() {
    let root = tempfile::tempdir().unwrap();
    // The first try ends after both calls arrived but before any terminal event.
    let cut = shell_calls();
    let whole = format!("{}{}", shell_calls(), terminal("tool_calls"));
    let (output, requests) = headless(root.path(), vec![cut, whole, answer("done")]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{stdout}");
    assert_eq!(ran(root.path()), "first\nsecond\n", "{stdout}");
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0], requests[1], "a reissue sends the same request");
    assert_eq!(ids(&requests[2]), ["call_a", "call_b"]);
}

#[test]
fn a_streamed_refusal_is_not_reissued() {
    let root = tempfile::tempdir().unwrap();
    let refusal = format!(
        "{}{}",
        delta(json!({"refusal":"blocked"})),
        terminal("content_filter")
    );
    let (output, requests) = headless(root.path(), vec![refusal]);
    assert!(!output.status.success());
    assert_eq!(
        requests.len(),
        1,
        "a refusal is an answer, not a dropped stream"
    );
}

#[test]
fn a_discussion_turn_refuses_both_calls_and_runs_neither() {
    assert_discussion_refuses(fragmented_writes());
}

fn assert_discussion_refuses(first: String) {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("work");
    std::fs::create_dir_all(&cwd).unwrap();
    let request = json!({"v":1,"id":"d","op":"turn.run","profile":"stream",
        "cwd":cwd,"prompt":"discuss","tools":"none","session":"discussion"});
    let mut command = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    command.args(["ui", "--api-version", "1"]);
    let (output, requests) = exchange(
        root.path(),
        &mut command,
        Some(request.to_string()),
        vec![first, answer("answered")],
    );
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{reply}");
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!cwd.join("a.txt").exists() && !cwd.join("b.txt").exists());
    assert_eq!(requests.len(), 2, "{reply}");
    let results = tool_results(&requests[1]);
    assert_eq!(ids(&requests[1]), ["call_a", "call_b"]);
    for (_, content) in results {
        assert!(content.contains("tools are disabled"), "{content}");
    }
}

fn fragmented_writes() -> String {
    let calls = two_calls(
        "write_file",
        [r#"{"path":"a.txt","#, r#""content":"a"}"#],
        [r#"{"path":"b.txt","#, r#""content":"b"}"#],
    );
    format!("{calls}{}", terminal("tool_calls"))
}

fn terminal_writes() -> String {
    let calls = [
        opening(
            0,
            "call_a",
            "write_file",
            r#"{"path":"a.txt","content":"a"}"#,
        ),
        opening(
            1,
            "call_b",
            "write_file",
            r#"{"path":"b.txt","content":"b"}"#,
        ),
    ];
    let frame = event(
        json!([{"index":0,"delta":{"tool_calls":calls},
        "finish_reason":"tool_calls"}]),
        None,
    );
    // SSE permits a data field with no space after the colon.
    format!("{}data: [DONE]\n\n", frame.replacen("data: ", "data:", 1))
}

#[test]
fn terminal_chunk_runs_both_writes() {
    let root = tempfile::tempdir().unwrap();
    let (output, requests) = headless(root.path(), vec![terminal_writes(), answer("done")]);
    assert!(output.status.success());
    assert_eq!(ids(&requests[1]), ["call_a", "call_b"]);
    for name in ["a", "b"] {
        assert_eq!(
            std::fs::read_to_string(root.path().join(format!("{name}.txt"))).unwrap(),
            name
        );
    }
}

#[test]
fn terminal_chunk_refuses_both_writes_in_discussion() {
    assert_discussion_refuses(terminal_writes());
}

#[test]
fn changed_identity_in_second_call_rejects_the_whole_round() {
    let root = tempfile::tempdir().unwrap();
    let start = delta(json!({"tool_calls":[
        opening(0,"call_a","write_file",r#"{"path":"a.txt","content":"a"}"#),
        opening(1,"call_b","write_file",r#"{"path":"b.txt","#),
    ]}));
    let mut suffix = rest(1, r#""content":"b"}"#);
    suffix["id"] = json!("changed");
    let end = delta(json!({"tool_calls":[suffix]}));
    let calls = format!("{start}{end}{}", terminal("tool_calls"));
    let (output, requests) = headless(root.path(), vec![calls, answer("unexpected")]);
    assert_eq!(output.status.code(), Some(5));
    let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "model");
    assert_eq!(requests.len(), 1);
    assert!(!root.path().join("a.txt").exists() && !root.path().join("b.txt").exists());
}
