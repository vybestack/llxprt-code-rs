//! Stock CLI exact-wire measurement, normalized usage, restart and contract invalidation.
#[path = "../src/test_loopback.rs"]
mod loopback;
use loopback::Connection as TcpStream;
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

fn request(stream: &mut TcpStream) -> Vec<u8> {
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
    bytes
}
fn send(stream: &mut TcpStream, body: &Value) {
    let body = body.to_string();
    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
}
fn profile(
    root: &Path,
    address: std::net::SocketAddr,
    model: &str,
    provider: &str,
    limit: Option<u64>,
) {
    std::fs::create_dir_all(root.join("profiles")).unwrap();
    let mut settings = json!({"base-url":format!("http://{address}/v1"), "maxOutputTokens":100});
    if let Some(limit) = limit {
        settings["context-limit"] = json!(limit);
    }
    std::fs::write(
        root.join("profiles/calibrate.json"),
        json!({"provider":provider,"model":model,"ephemeralSettings":settings}).to_string(),
    )
    .unwrap();
}
fn run(root: &Path, prompt: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args([
            "--session",
            "calibration",
            "--profile",
            "calibrate",
            "--cwd",
        ])
        .arg(root)
        .args(["-p", prompt])
        .output()
        .unwrap()
}
fn reply(provider: &str, input: u64) -> Value {
    if provider == "anthropic" {
        json!({"id":"msg","type":"message","role":"assistant","model":"fixture","stop_reason":"end_turn",
            "content":[{"type":"text","text":"done"}],"usage":{"input_tokens":input,"output_tokens":5,
                "cache_creation_input_tokens":30,"cache_read_input_tokens":50}})
    } else {
        json!({"id":"chat","object":"chat.completion","created":1,"model":"fixture",
            "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"done"}}],
            "usage":{"prompt_tokens":input,"completion_tokens":5,"total_tokens":input+5,
                "prompt_tokens_details":{"cached_tokens":50},"completion_tokens_details":{"reasoning_tokens":2}}})
    }
}
fn telemetry(output: &Output) -> Value {
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{envelope}");
    assert!(output.stderr.is_empty());
    envelope["telemetry"].clone()
}
fn first_call(output: &Output) -> Value {
    telemetry(output)["rounds"][0].clone()
}
fn estimate(call: &Value) -> u64 {
    call["request_token_estimate"].as_u64().unwrap()
}
fn neutral(call: &Value) -> u64 {
    call["request_estimate_bytes"].as_u64().unwrap().div_ceil(3)
}
fn tool_reply(input: u64, output: u64) -> Value {
    json!({"id":"chat","object":"chat.completion","created":1,"model":"fixture",
        "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
            "content":null,"tool_calls":[{"id":"read","type":"function",
                "function":{"name":"read_file","arguments":"{\"path\":\"input\"}"}}]}}],
        "usage":{"prompt_tokens":input,"completion_tokens":output,"total_tokens":input+output}})
}
fn switch_model(root: &Path, model: &str) {
    let path = root.join("profiles/calibrate.json");
    let mut profile: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    profile["model"] = json!(model);
    std::fs::write(path, profile.to_string()).unwrap();
}

#[test]
fn usage_baselines_survive_restart_and_reset_on_provider_switch() {
    for provider in ["openai", "anthropic"] {
        let work = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        profile(
            work.path(),
            listener.local_addr().unwrap(),
            "unregistered-fixture",
            provider,
            None,
        );
        let server = loopback::spawn(listener, move |listener| {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                request(&mut stream);
                send(&mut stream, &reply(provider, 10000));
            }
        });
        let first = first_call(&run(work.path(), "first multilingual 中文"));
        let second = first_call(&run(work.path(), "second code fn main() {}"));
        switch_model(work.path(), "other-fixture");
        let third_output = run(work.path(), "third schema {}");
        let third = first_call(&third_output);
        server.join().unwrap();
        // Anthropic normalizes input by adding cache reads (50) and creation (30).
        let observed = if provider == "anthropic" {
            10080
        } else {
            10000
        };
        for call in [&first, &second, &third] {
            assert!(call["request_bound"].is_null(), "{call}");
            assert_eq!(call["input_tokens"], observed);
            assert_eq!(call["reported_input_tokens"], 10000);
            assert_eq!(call["output_tokens"], 5);
        }
        assert_eq!(estimate(&first), neutral(&first));
        assert!(estimate(&first) < 10000, "{first}");
        // After restart the baseline is the provider's count for the last request plus
        // its reply, plus a small estimate for the new prompt.
        assert!(
            (observed + 5..observed + 5 + 1500).contains(&estimate(&second)),
            "{second}"
        );
        // A different model is a different input projection: nothing is borrowed.
        assert_eq!(estimate(&third), neutral(&third));
        assert!(estimate(&third) < 10000, "{third}");
        let state = llxprt_code_rs::session::SessionStore::read_transcript_at(
            &llxprt_code_rs::session::SessionId::parse("calibration").unwrap(),
            work.path(),
        )
        .unwrap();
        let persisted =
            serde_json::to_value(state.branches[1].telemetry.as_ref().unwrap()).unwrap();
        assert_eq!(persisted["rounds"][0], second);
    }
}

#[test]
fn openai_chat_tool_follow_up_extends_the_reported_usage() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("input"), "small").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    profile(
        work.path(),
        listener.local_addr().unwrap(),
        "fixture",
        "openai",
        None,
    );
    let server = loopback::spawn(listener, move |listener| {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        send(&mut stream, &tool_reply(20000, 50));
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        send(&mut stream, &reply("openai", 20100));
    });
    let value = telemetry(&run(work.path(), "read input"));
    server.join().unwrap();
    let (opening, follow_up) = (&value["rounds"][0], &value["rounds"][1]);
    assert_eq!(opening["reported_input_tokens"], 20000);
    assert!(estimate(opening) < 20000, "{opening}");
    assert!(
        (20050..20050 + 2000).contains(&estimate(follow_up)),
        "the follow-up must add the tool result to the reported count and reply: {follow_up}"
    );
}

#[test]
fn calibrated_admission_refuses_before_send_after_restart() {
    let work = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    profile(work.path(), address, "fixture", "openai", Some(30000));
    let server = loopback::spawn(listener, move |listener| {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        send(&mut stream, &reply("openai", 50000));

        listener
    });
    let first = first_call(&run(work.path(), "first"));
    assert!(first.get("calibration_miss_tokens").is_none());
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    let refused = run(work.path(), "second unchanged mandatory prompt");
    assert_eq!(refused.status.code(), Some(5));
    let envelope: Value = serde_json::from_slice(&refused.stdout).unwrap();
    assert_eq!(envelope["status"], "error");
    assert!(
        envelope["error"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("calibrated")
            || envelope.to_string().contains("calibrated")
    );
    assert!(
        listener.accept().is_err(),
        "calibrated refusal must not touch send"
    );
    let measured = &envelope["telemetry"]["rounds"][0];
    assert!(estimate(measured) > 30000, "{measured}");
    assert!(measured["request_bound"].is_null());
    assert!(measured["reported_input_tokens"].is_null());
    assert_ne!(measured["outcome"], "completed");
}

#[test]
fn completed_calibration_miss_is_visible_and_widens_margin_after_restart() {
    let work = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    profile(
        work.path(),
        listener.local_addr().unwrap(),
        "fixture",
        "openai",
        None,
    );
    let server = loopback::spawn(listener, move |listener| {
        for input in [100_000, 400_000, 120_000, 900_000, 800_000] {
            let (mut stream, _) = listener.accept().unwrap();
            request(&mut stream);
            send(&mut stream, &reply("openai", input));
        }
        listener
    });
    let train = first_call(&run(work.path(), "train"));
    assert!(train.get("calibration_miss_tokens").is_none());
    let trained = 100_000 - estimate(&train);
    let output = run(work.path(), "private miss prompt 中文");
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(output.status.success(), "{value}");
    assert_eq!(value["status"], "ok");
    assert_eq!(value["summary"], "done");
    let call = &value["telemetry"]["rounds"][0];
    assert_eq!(call["outcome"], "completed");
    assert!(!call.to_string().contains("private miss prompt"));
    assert!(call["request_bound"].is_null());
    // The completed reply stays successful; the miss is the observed count above the
    // estimate plus the margin learned from the training call.
    assert_eq!(
        call["calibration_miss_tokens"],
        400_000 - estimate(call) - trained
    );
    let state = llxprt_code_rs::session::SessionStore::read_transcript_at(
        &llxprt_code_rs::session::SessionId::parse("calibration").unwrap(),
        work.path(),
    )
    .unwrap();
    let persisted = serde_json::to_value(state.branches[1].telemetry.as_ref().unwrap()).unwrap();
    assert_eq!(persisted["rounds"][0], *call);
    let widened = 400_000 - estimate(call);
    assert!(widened > trained);
    // A smaller residual does not shrink the margin.
    let smaller = first_call(&run(work.path(), "after a smaller observation"));
    assert!(smaller.get("calibration_miss_tokens").is_none());
    // The next call after restart reveals the margin it was bound with.
    let probe = first_call(&run(work.path(), "after restart"));
    assert_eq!(
        probe["calibration_miss_tokens"],
        900_000 - estimate(&probe) - widened
    );
    // Another model has a different contract and learns its own margin from scratch.
    switch_model(work.path(), "other-fixture");
    let other = first_call(&run(work.path(), "other model"));
    assert!(other.get("calibration_miss_tokens").is_none(), "{other}");
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_err());
}

#[test]
fn server_context_rejection_is_returned_without_compaction_or_replay() {
    let work = tempfile::tempdir().unwrap();
    std::fs::write(work.path().join("input"), "small").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    profile(
        work.path(),
        listener.local_addr().unwrap(),
        "fixture",
        "openai",
        None,
    );
    let server = loopback::spawn(listener, move |listener| {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        let tool = json!({"id":"chat","object":"chat.completion","created":1,"model":"fixture",
            "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
                "content":"old narration ".repeat(2000),"tool_calls":[{"id":"read","type":"function",
                    "function":{"name":"read_file","arguments":"{\"path\":\"input\"}"}}]}}],
            "usage":{"prompt_tokens":100,"completion_tokens":100,"total_tokens":200}});
        send(&mut stream, &tool);
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        send(&mut stream, &reply("openai", 100));
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        let error = json!({"error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}}).to_string();
        write!(stream,"HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{error}",error.len()).unwrap();
        drop(stream);
        listener
    });
    first_call(&run(work.path(), "initial read input"));
    let output = run(work.path(), "NEW mandatory 中文 unchanged");
    let listener = server.join().unwrap();
    listener.set_nonblocking(true).unwrap();
    let value: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(value["status"], "error", "{value}");
    assert_eq!(value["error"]["code"], "context-limit");
    let message = value["error"]["message"].as_str().unwrap();
    assert!(message.contains("provider context-limit"), "{message}");
    assert!(message.contains("not compacted or resent"), "{message}");
    assert_eq!(value["telemetry"]["model_calls"], 1);
    assert!(
        listener.accept().is_err(),
        "a server context rejection must not be replayed"
    );
}
