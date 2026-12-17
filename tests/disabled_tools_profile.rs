//! Removed tool spellings load as inert unknown keys: every stock provider
//! loader names them on a value-free stderr warning and never applies them,
//! and the turn still completes against a loopback server that captures the
//! request body. The Codex grammar has a fixed production endpoint, so it is
//! proven at the parse layer only.
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::process::Command;
#[allow(dead_code)]
#[path = "../src/test_loopback.rs"]
mod loopback;

fn read_body(stream: &mut std::net::TcpStream) -> Value {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.trim().parse::<usize>().unwrap());
            } else if key.eq_ignore_ascii_case("transfer-encoding")
                && value.trim().eq_ignore_ascii_case("chunked")
            {
                chunked = true;
            }
        }
    }
    let bytes = if chunked {
        loopback::dechunk_body(&mut reader).unwrap()
    } else {
        let mut bytes = vec![0; length.unwrap()];
        reader.read_exact(&mut bytes).unwrap();
        bytes
    };
    serde_json::from_slice(&bytes).unwrap()
}

fn serve_chat(listener: std::net::TcpListener) -> Value {
    let (mut stream, _) = listener.accept().unwrap();
    let body = read_body(&mut stream);
    let reply = json!({
        "id": "reply", "object": "chat.completion", "created": 1, "model": "m",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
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

fn serve_anthropic(listener: std::net::TcpListener) -> Value {
    let (mut stream, _) = listener.accept().unwrap();
    let body = read_body(&mut stream);
    let reply = json!({
        "id": "msg", "type": "message", "role": "assistant", "model": "claude-test",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1}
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

#[test]
fn removed_tool_spelling_loads_inert_on_every_provider_loader() {
    let codex: Value =
        serde_json::from_str(include_str!("fixtures/profiles/gpt56solhigh.json")).unwrap();
    let cases = [
        json!({"provider": "openai", "model": "fixture-model"}),
        json!({"provider": "openai", "model": "fixture-model", "modelParams": {"chat_template_kwargs": {"enable_thinking": true}}}),
        json!({"provider": "anthropic", "model": "fixture-model"}),
    ];
    let root = tempfile::tempdir().unwrap();
    let profiles = root.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    for mut profile in cases {
        profile["ephemeralSettings"] = json!({
            "base-url": "http://127.0.0.1:1/v1",
            "auth-key": "fixture-only"
        });
        for value in [json!([]), json!(["read_file"]), json!(false)] {
            // A fresh loopback listener per attempt: the server captures one
            // request body, and nothing listens on 127.0.0.1:1.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            profile["ephemeralSettings"]["base-url"] = json!(format!("http://{address}/v1"));
            profile["ephemeralSettings"]["disabled-tools"] = value;
            std::fs::write(profiles.join("unknown.json"), profile.to_string()).unwrap();
            let serve = if profile["provider"] == "anthropic" {
                serve_anthropic as fn(std::net::TcpListener) -> Value
            } else {
                serve_chat as fn(std::net::TcpListener) -> Value
            };
            let server = std::thread::spawn(move || serve(listener));
            let output = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
                .env("LLXPRT_CONFIG_HOME", root.path())
                .env_remove("LLXPRT_CONFIG_DIR")
                .env_remove("LLXPRT_BASE_URL")
                .env_remove("LLXPRT_MODEL_PARAMS_MODE")
                .env_remove("LLXPRT_REQUEST_TIMEOUT")
                .env_remove("LLXPRT_TURN_TIME")
                .env_remove("LLXPRT_MAX_TOOL_CALLS")
                .env("NO_PROXY", "127.0.0.1,localhost")
                .args([
                    "--profile",
                    "unknown",
                    "--session",
                    "removed-tool-spelling",
                    "--cwd",
                ])
                .arg(root.path())
                .args(["-p", "Reply with exactly: ok"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{output:?}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stderr = String::from_utf8_lossy(&output.stderr).to_string();
            assert!(
                stderr.contains("ignored unrecognized ephemeralSettings key(s): disabled-tools"),
                "the ignored key must be named on stderr: {stderr}"
            );
            assert!(
                !stderr.contains("read_file"),
                "the warning must stay value-free: {stderr}"
            );
            let body = server.join().unwrap();
            assert!(
                body.get("disabled-tools").is_none() && body.get("disabled_tools").is_none(),
                "the inert key must not reach the wire: {body}"
            );
        }
    }

    // The Codex grammar records the removed spelling as ignored metadata at
    // parse time (named on stderr, value-free) and its recognized
    // `tools.disabled` list stays parsed as it was.
    let mut codex = codex;
    let expected_disabled_tools = codex["ephemeralSettings"]
        .get("tools.disabled")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    codex["ephemeralSettings"]["disabled-tools"] = json!(["read_file"]);
    let parsed = llxprt_code_rs::profile::parse_profile_value(&codex, "gpt56solhigh").unwrap();
    assert_eq!(
        parsed.ephemeral.unsupported,
        vec!["disabled-tools".to_string()]
    );
    assert_eq!(
        parsed.ephemeral.disabled_tools.len(),
        expected_disabled_tools.len()
    );
}
