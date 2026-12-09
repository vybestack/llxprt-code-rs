use super::{bin, loopback, read_http_request};
use serde_json::{json, Value};
use serdes_ai::core::ModelRequest;
use serdes_ai::models::{openai::OpenAIChatModel, Model, ModelRequestParameters};
use serdes_ai::ModelSettings;
use std::io::{ErrorKind, Write};
use std::net::{Shutdown, TcpListener};
use std::time::Duration;

fn response(provider: &str, command: Option<&str>) -> Value {
    let tool = "run_shell_command";
    let args = command.map(|command| json!({"command": command}));
    let content = "loopback complete";
    match provider {
        "openai" => json!({
            "id": "chat-pool", "object": "chat.completion", "created": 1, "model": "loopback",
            "choices": [{"index": 0,
                "finish_reason": if command.is_some() { "tool_calls" } else { "stop" },
                "message": if let Some(args) = args {
                    json!({"role": "assistant", "tool_calls": [{"id": "call-pool", "type": "function",
                        "function": {"name": tool, "arguments": args.to_string()}}]})
                } else { json!({"role": "assistant", "content": content}) }
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }),
        "anthropic" => json!({
            "id": "msg-pool", "type": "message", "role": "assistant", "model": "loopback",
            "stop_reason": if command.is_some() { "tool_use" } else { "end_turn" },
            "content": [if let Some(args) = args {
                json!({"type": "tool_use", "id": "call-pool", "name": tool, "input": args})
            } else { json!({"type": "text", "text": content}) }],
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }),
        "openai-responses" => json!({
            "id": "resp-pool", "object": "response", "created_at": 1, "model": "loopback",
            "status": "completed",
            "output": [if let Some(args) = args {
                json!({"id": "item-pool", "type": "function_call", "status": "completed",
                    "call_id": "call-pool", "name": tool, "arguments": args.to_string()})
            } else {
                json!({"id": "item-pool", "type": "message", "status": "completed",
                    "role": "assistant", "content": [{"type": "output_text", "text": content}]})
            }],
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}
        }),
        _ => panic!("unexpected provider: {provider}"),
    }
}

fn reply(stream: &mut loopback::Connection, body: Value, connection: &str) {
    let body = body.to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: {connection}\r\nKeep-Alive: timeout=2\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn run_turn(provider: &'static str) -> usize {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profiles = workspace.path().join("profiles");
    std::fs::create_dir(&profiles).unwrap();
    std::fs::write(
        profiles.join("idle-pool.json"),
        json!({
            "provider": provider, "model": "loopback",
            "ephemeralSettings": {"base-url": format!("http://{address}/v1"), "auth-key": "pool-fixture-secret"}
        })
        .to_string(),
    )
    .unwrap();
    let (output, accepts) = loopback::run_listener(
        listener,
        bin()
            .env_clear()
            .env("LLXPRT_CONFIG_HOME", workspace.path())
            .args(["--profile", "idle-pool", "--session", "idle-pool", "--cwd"])
            .arg(workspace.path())
            .args([
                "--request-timeout",
                "5s",
                "--allow-shell",
                "-p",
                "Run the tool",
            ]),
        |listener, _| {
            let (mut first, _) = listener.accept().unwrap();
            read_http_request(&mut first).unwrap();
            reply(
                &mut first,
                response(provider, Some("sleep 3")),
                "keep-alive",
            );
            std::thread::sleep(Duration::from_secs(2));
            // Send FIN without resetting a stale request that writes to this socket.
            first.shutdown(Shutdown::Write).unwrap();
            match listener.accept() {
                Ok((mut second, _)) => {
                    read_http_request(&mut second).unwrap();
                    reply(&mut second, response(provider, None), "close");
                    2
                }
                Err(error) if error.kind() == ErrorKind::ConnectionAborted => 1,
                Err(error) => panic!("accept: {error}"),
            }
        },
    )
    .unwrap();
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        envelope["error"]["message"]
    );
    assert_eq!(envelope["status"], "ok");
    accepts
}

#[test]
fn chat_reconnects_after_tool_outlasts_server_keep_alive() {
    assert_eq!(run_turn("openai"), 2);
}

#[test]
fn chat_reuses_connection_for_back_to_back_requests() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = loopback::spawn(listener, |listener| {
        let (mut stream, _) = listener.accept().unwrap();
        for connection in ["keep-alive", "close"] {
            read_http_request(&mut stream).unwrap();
            reply(&mut stream, response("openai", None), connection);
        }
        listener.expect_no_more_requests();
    });

    let model = OpenAIChatModel::new("loopback", "loopback")
        .with_base_url(format!("http://{address}/v1"))
        .with_timeout(Duration::from_secs(5));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let request = [ModelRequest::default()];
    let settings = ModelSettings::default();
    let params = ModelRequestParameters::default();
    for _ in 0..2 {
        runtime
            .block_on(model.request(&request, &settings, &params))
            .unwrap();
    }
    server.join().unwrap();
}

#[test]
fn anthropic_reconnects_after_tool_outlasts_server_keep_alive() {
    assert_eq!(run_turn("anthropic"), 2);
}

#[test]
fn responses_reconnects_after_tool_outlasts_server_keep_alive() {
    assert_eq!(run_turn("openai-responses"), 2);
}
