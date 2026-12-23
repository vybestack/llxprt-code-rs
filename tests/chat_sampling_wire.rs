//! An llxprt-code local-server Chat profile (llama.cpp-style sampling, a thinking
//! budget, and `reasoning.effortWireFormat: "openai"`) loads unchanged and puts
//! every setting on the Chat Completions request body.
#[path = "../src/test_loopback.rs"]
mod loopback;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::Path;
use std::process::Command;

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

fn serve_one(listener: loopback::Listener) -> Value {
    let mut stream = listener.accept().unwrap().0;
    let body = read_body(&mut stream);
    let reply = json!({
        "id": "reply", "object": "chat.completion", "created": 1, "model": "qwen-r9700",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "done"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 10, "completion_tokens": 1, "total_tokens": 11}
    })
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .unwrap();
    body
}

fn local_server_profile(provider: &str, base_url: &str) -> Value {
    json!({
        "version": 1,
        "provider": provider,
        "model": "qwen-r9700",
        "modelParams": {
            "temperature": 1.0,
            "top_p": 0.95,
            "top_k": 20,
            "min_p": 0.0,
            "presence_penalty": 0.0,
            "repetition_penalty": 1.0,
            "thinking_token_budget": 24576
        },
        "ephemeralSettings": {
            "base-url": base_url,
            "auth-key": "loopback-key",
            "context-limit": 262144,
            "maxOutputTokens": 32768,
            "tool-format": "openai",
            "socket-timeout": 600000,
            "stream-first-response-timeout-ms": 600000,
            "stream-idle-timeout-ms": 600000,
            "reasoning.effort": "high",
            "reasoning.effortWireFormat": "openai"
        }
    })
}

fn run(root: &Path, provider: &str) -> Value {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::fs::create_dir(root.join("profiles")).unwrap();
    std::fs::write(
        root.join("profiles/local.json"),
        local_server_profile(provider, &format!("http://{address}/v1")).to_string(),
    )
    .unwrap();
    let server = loopback::spawn(listener, serve_one);
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--session", "local", "--profile", "local", "--cwd"])
        .arg(root)
        .args(["-p", "say done"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    server.join().unwrap()
}

#[test]
fn local_server_chat_profile_sends_sampling_and_effort_on_the_wire() {
    for provider in [
        "openai",
        "openai-compatible",
        "OpenRouter",
        "LM Studio",
        "Fireworks",
    ] {
        let root = tempfile::tempdir().unwrap();
        assert_local_server_body(&run(root.path(), provider));
    }
}

fn assert_local_server_body(body: &Value) {
    assert_eq!(body["model"], "qwen-r9700");
    assert_eq!(body["temperature"], 1.0);
    assert_eq!(body["top_p"], 0.95);
    assert_eq!(body["top_k"], 20);
    assert_eq!(body["presence_penalty"], 0.0);
    assert_eq!(body["min_p"], 0.0);
    assert_eq!(body["repetition_penalty"], 1.0);
    assert_eq!(body["thinking_token_budget"], 24576);
    assert_eq!(body["reasoning_effort"], "high");
    assert!(body.get("frequency_penalty").is_none(), "{body}");
    // The effort travels on the wire, so the legacy system-prompt note is gone.
    assert!(
        !body
            .to_string()
            .contains("reasoning effort requested by profile"),
        "{body}"
    );
}

#[test]
fn openrouter_profile_forwards_provider_and_reasoning_settings() {
    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let profile = json!({
        "version": 1,
        "provider": "OpenRouter",
        "model": "qwen-r9700",
        "modelParams": { "provider": { "sort": "price" } },
        "ephemeralSettings": {
            "base-url": format!("http://{address}/v1"),
            "auth-key": "loopback-key",
            "maxOutputTokens": 32768,
            "reasoning.enabled": true,
            "reasoning.enabledWireFormat": "openrouter",
            "reasoning.includeInResponse": true,
            "reasoning.includeInContext": true,
            "reasoning.stripFromContext": "none",
            "reasoning.effortWireFormat": "openrouter"
        }
    });
    std::fs::create_dir(root.path().join("profiles")).unwrap();
    std::fs::write(root.path().join("profiles/local.json"), profile.to_string()).unwrap();
    let server = loopback::spawn(listener, serve_one);
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root.path())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--session", "local", "--profile", "local", "--cwd"])
        .arg(root.path())
        .args(["-p", "say done"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("reasoning.effortWireFormat"), "{stderr}");
    assert!(stderr.contains("reasoning.enabledWireFormat"), "{stderr}");
    let body = server.join().unwrap();
    assert_eq!(body["provider"], json!({"sort": "price"}));
    assert_eq!(body["max_tokens"], 32768);
    assert!(
        body.get("reasoning").is_none(),
        "ignored reasoning settings reached the wire: {body}"
    );
}

/// The installed degima profile fixture, pointed only at this loopback server,
/// puts its whole parameter set on the wire: `top_k`, `presence_penalty`,
/// `temperature`, `top_p`, the `reasoning_effort` wire mapping, and the single
/// resolved max-output cap.
#[test]
fn degima_fixture_reaches_the_chat_wire_body() {
    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/profiles/qwen4-r9700-degima.json"))
            .expect("degima fixture must be valid JSON");
    let mut profile = fixture;
    profile["ephemeralSettings"]["base-url"] = json!(format!("http://{address}/v1"));
    std::fs::create_dir(root.path().join("profiles")).unwrap();
    std::fs::write(root.path().join("profiles/local.json"), profile.to_string()).unwrap();
    let server = loopback::spawn(listener, serve_one);
    let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root.path())
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--session", "local", "--profile", "local", "--cwd"])
        .arg(root.path())
        .args(["-p", "say done"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let body = server.join().unwrap();
    assert_eq!(body["model"], "qwen-r9700");
    assert_eq!(body["top_k"], 20);
    assert_eq!(body["presence_penalty"], 0.0);
    assert_eq!(body["temperature"], 1.0);
    assert_eq!(body["top_p"], 0.95);
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["min_p"], 0.0);
    assert_eq!(body["repetition_penalty"], 1.0);
    assert_eq!(body["thinking_token_budget"], 24576);
    assert_eq!(body["max_tokens"], 32768);
}
