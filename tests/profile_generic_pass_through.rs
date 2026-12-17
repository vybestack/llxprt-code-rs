//! Generic pass-through for real llxprt-code profiles: unrecognized `modelParams`
//! keys reach the Chat and Anthropic wire bodies verbatim, keys that change the
//! response shape the client cannot parse stay refused, and unrecognized
//! `ephemeralSettings` keys load with one value-free stderr warning.
use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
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

fn write_profile(root: &std::path::Path, name: &str, profile: &Value) {
    std::fs::create_dir_all(root.join("profiles")).unwrap();
    std::fs::write(
        root.join("profiles").join(format!("{name}.json")),
        profile.to_string(),
    )
    .unwrap();
}

fn run(root: &std::path::Path, name: &str, session: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .env_remove("LLXPRT_MODEL_PARAMS_MODE")
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--profile", name, "--session", session, "--cwd"])
        .arg(root)
        .args(["-p", "Reply with exactly: ok"])
        .output()
        .unwrap()
}

fn run_mode(root: &std::path::Path, name: &str, session: &str, mode: &str) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"))
        .env("LLXPRT_CONFIG_HOME", root)
        .env("LLXPRT_MODEL_PARAMS_MODE", mode)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .args(["--profile", name, "--session", session, "--cwd"])
        .arg(root)
        .args(["-p", "Reply with exactly: ok"])
        .output()
        .unwrap()
}

fn stdout_json(output: &std::process::Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "stdout must be one JSON envelope: {e}\n{}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// The qwen4-r9700-degima profile shape, copied from the installed profiles
/// directory with only the loopback credential placeholder substituted, loads
/// and puts its whole llama.cpp-style parameter set on the Chat request body.
#[test]
fn degima_fixture_loads_unmodified_and_sends_its_sampling_params() {
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/profiles/qwen4-r9700-degima.json");
    let mut profile: Value = serde_json::from_str(
        &std::fs::read_to_string(&fixture).expect("degima fixture must be readable"),
    )
    .unwrap();
    // Only the endpoint is pointed at this machine; nothing else is edited.
    profile["ephemeralSettings"]["base-url"] = json!("http://127.0.0.1:1/v1");

    // Parse layer: the profile must accept the shape unchanged, with the effort
    // wire-format mapping and the agreeing socket timeout intact, and the keys
    // this build does not type carried verbatim.
    let parsed = llxprt_code_rs::profile::parse_profile_value(&profile, "qwen4-r9700-degima")
        .expect("the degima fixture must parse unmodified");
    assert_eq!(parsed.model_params.temperature, Some(1.0));
    assert_eq!(parsed.model_params.top_p, Some(0.95));
    assert_eq!(parsed.ephemeral.timeout_ms, Some(600_000));
    assert!(parsed.ephemeral.chat_reasoning_effort_on_wire);
    assert_eq!(parsed.ephemeral.unsupported, Vec::<String>::new());
    assert_eq!(parsed.model_params.unsupported, Vec::<String>::new());
    for key in ["min_p", "repetition_penalty", "thinking_token_budget"] {
        assert!(
            parsed.model_params.forwarded.contains_key(key),
            "{key} must be carried verbatim"
        );
    }

    let root = tempfile::tempdir().unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    profile["ephemeralSettings"]["base-url"] = json!(format!("http://{address}/v1"));
    write_profile(root.path(), "degima", &profile);
    let server = std::thread::spawn(move || serve_chat(listener));
    let output = run(root.path(), "degima", "degima-fixture");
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
    // The single resolved max-output cap from ephemeralSettings.maxOutputTokens.
    assert_eq!(body["max_tokens"], 32768);
    assert!(
        !body
            .to_string()
            .contains("reasoning effort requested by profile"),
        "{body}"
    );
}

/// An arbitrary unknown `modelParams` key reaches both the Chat and the
/// Anthropic wire body verbatim.
#[test]
fn unknown_model_params_key_reaches_chat_and_anthropic_wire_verbatim() {
    for (provider, serve, model) in [
        (
            "openai",
            serve_chat as fn(std::net::TcpListener) -> Value,
            "m",
        ),
        (
            "anthropic",
            serve_anthropic as fn(std::net::TcpListener) -> Value,
            "claude-test",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let profile = json!({
            "provider": provider,
            "model": model,
            "modelParams": {"repetition_penalty": 1.05},
            "ephemeralSettings": {
                "base-url": format!("http://{address}/v1"),
                "auth-key": "loopback-key"
            }
        });
        write_profile(root.path(), "unknown-param", &profile);
        let server = std::thread::spawn(move || serve(listener));
        let output = run(root.path(), "unknown-param", "generic-forwarded");
        assert!(
            output.status.success(),
            "{provider}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let body = server.join().unwrap();
        assert_eq!(body["repetition_penalty"], 1.05, "{provider}: {body}");
    }
}

/// An unknown `ephemeralSettings` key loads with a sorted, value-free stderr
/// warning and changes nothing else. The CLI reads the profile file twice per
/// run (settings resolution, then the run), so exactly one warning line appears
/// per load; this asserts the run-load warning and that its two occurrences are
/// the identical value-free line.
#[test]
fn unknown_ephemeral_key_loads_with_one_value_free_warning() {
    for (provider, serve, model) in [
        (
            "openai",
            serve_chat as fn(std::net::TcpListener) -> Value,
            "m",
        ),
        (
            "anthropic",
            serve_anthropic as fn(std::net::TcpListener) -> Value,
            "claude-test",
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let profile = json!({
            "provider": provider,
            "model": model,
            "ephemeralSettings": {
                "base-url": format!("http://{address}/v1"),
                "auth-key": "loopback-key",
                "zzz-unknown": "secret-never-printed",
                "aaa-unknown": 42
            }
        });
        write_profile(root.path(), "unknown-ephemeral", &profile);
        let server = std::thread::spawn(move || serve(listener));
        let output = run(root.path(), "unknown-ephemeral", "generic-ignored");
        assert!(
            output.status.success(),
            "{provider}: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr).to_string();
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("ignored unrecognized ephemeralSettings"))
            .collect();
        assert_eq!(
            warnings.len(),
            1,
            "{provider}: exactly one ignored-key warning per run: {stderr}"
        );
        let warning = warnings[0];
        assert_eq!(
            warning.matches("aaa-unknown").count(),
            1,
            "{provider}: aaa-unknown named once on the line: {stderr}"
        );
        assert!(
            warning.contains("aaa-unknown, zzz-unknown"),
            "{provider}: sorted names on one line: {stderr}"
        );
        assert!(
            !warning.contains("secret-never-printed") && !warning.contains("42"),
            "{provider}: the warning must stay value-free: {stderr}"
        );
        let body = server.join().unwrap();
        assert!(
            body.get("aaa-unknown").is_none() && body.get("zzz-unknown").is_none(),
            "{provider}: the ignored key must not reach the wire: {body}"
        );
    }
}

/// An unknown ephemeral key loads on OpenAI Responses and Codex too. Codex has
/// a fixed production endpoint, so it is proven at the parse layer only.
#[test]
fn unknown_ephemeral_key_loads_on_responses_and_codex() {
    let responses = json!({
        "provider": "openai-responses",
        "model": "gpt-test",
        "ephemeralSettings": {
            "base-url": "http://127.0.0.1:1/v1/responses",
            "auth-key": "loopback-key",
            "zzz-unknown": true
        }
    });
    let parsed = llxprt_code_rs::profile::parse_profile_value(&responses, "responses-unknown")
        .expect("an unknown ephemeral key must not refuse a Responses profile");
    assert_eq!(
        parsed.ephemeral.unsupported,
        vec!["zzz-unknown".to_string()]
    );

    let codex: Value =
        serde_json::from_str(include_str!("fixtures/profiles/gpt56solhigh.json")).unwrap();
    let mut codex = codex;
    codex["ephemeralSettings"]["zzz-unknown"] = json!(true);
    let parsed = llxprt_code_rs::profile::parse_profile_value(&codex, "codex-unknown")
        .expect("an unknown ephemeral key must not refuse a Codex profile");
    assert_eq!(
        parsed.ephemeral.unsupported,
        vec!["zzz-unknown".to_string()]
    );
}

/// `n` and `best_of` change the response shape the client cannot parse, so they
/// stay refused with an error that says why, on every Chat-family target and in
/// every acceptance mode.
#[test]
fn n_and_best_of_stay_refused_with_a_shape_reason() {
    for mode in ["loose", "known-model", "strict"] {
        for provider in ["openai", "anthropic"] {
            for key in ["n", "best_of"] {
                let root = tempfile::tempdir().unwrap();
                let profile = json!({
                    "provider": provider,
                    "model": "m",
                    "modelParams": {key: 2},
                    "ephemeralSettings": {
                        "base-url": "http://127.0.0.1:1/v1",
                        "auth-key": "loopback-key"
                    }
                });
                write_profile(root.path(), "shape-key", &profile);
                let output = run_mode(root.path(), "shape-key", "shape-refusal", mode);
                assert!(
                    !output.status.success(),
                    "{provider}/{mode}/{key} must refuse"
                );
                let envelope = stdout_json(&output);
                let message = envelope["error"]["message"].as_str().unwrap();
                assert!(message.contains(key), "{provider}/{mode}/{key}: {message}");
                assert!(
                    message.to_lowercase().contains("response shape"),
                    "{provider}/{mode}/{key}: the refusal must say why: {message}"
                );
            }
        }
    }
}

/// OpenAI Responses has no pass-through channel: a forwarded `modelParams` key
/// refuses there with a clear message instead of being silently dropped, in
/// every acceptance mode.
#[test]
fn forwarded_model_params_key_refuses_on_responses() {
    for mode in ["loose", "known-model", "strict"] {
        let root = tempfile::tempdir().unwrap();
        let profile = json!({
            "provider": "openai-responses",
            "model": "gpt-test",
            "modelParams": {"repetition_penalty": 1.05},
            "ephemeralSettings": {
                "base-url": "http://127.0.0.1:1/v1/responses",
                "auth-key": "loopback-key"
            }
        });
        write_profile(root.path(), "responses-forwarded", &profile);
        let output = run_mode(
            root.path(),
            "responses-forwarded",
            "responses-refusal",
            mode,
        );
        assert!(
            !output.status.success(),
            "responses/{mode} must refuse a forwarded key"
        );
        let envelope = stdout_json(&output);
        let message = envelope["error"]["message"].as_str().unwrap();
        assert!(message.contains("repetition_penalty"), "{mode}: {message}");
        assert!(!message.contains("1.05"), "{mode}: value leaked");
    }
}
