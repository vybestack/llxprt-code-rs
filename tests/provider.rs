//! Phase-4 provider consistency tests through the *real* SerdeAI adapter (the transport that
//! the CLI uses). A tiny loopback HTTP server feeds canned OpenAI chat-completion responses so the
//! real `ModelAdapter` parsing path runs: raw finish reasons, internal stop/tool consistency, and
//! malformed raw arguments must surface exactly as the module contract states. Nothing here reaches the
//! network outside the loopback server.

#[path = "../src/test_loopback.rs"]
mod loopback;
use llxprt_code_rs::adapter::{make_adapter, ChatBackend, LlmResult};
use llxprt_code_rs::model::ModelConfig;
use serdes_ai::core::FinishReason;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

/// A thread that answers one chat/completions request with `body`, then closes. The
/// captured headers (the received Authorization header in particular) are reported back
/// through `seen`.
fn serve_with_headers(
    body: String,
    seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
) -> (std::net::SocketAddr, loopback::Server<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let _server = loopback::spawn(listener, move |listener| {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        let _ = reader.read_line(&mut line);
        let mut len = 0usize;
        loop {
            let mut h = String::new();
            if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" || h == "\n" {
                break;
            }
            if let Some(rest) = h.split_once(':') {
                if rest.0.trim().eq_ignore_ascii_case("authorization") {
                    seen.lock().unwrap().push(rest.1.trim().to_string());
                }
            }
            if let Some(rest) = h.split_once(':') {
                if rest.0.trim().eq_ignore_ascii_case("content-length") {
                    len = rest.1.trim().parse().unwrap_or(0);
                }
            }
        }
        if len > 0 {
            let mut buf = vec![0u8; len];
            let _ = reader.read_exact(&mut buf);
        }
        let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
        let _ = stream.write_all(resp.as_bytes());
    });
    (addr, _server)
}

/// A thread that answers one chat/completions request with `body`; the Authorization
/// header is discarded.
fn serve(body: String) -> (std::net::SocketAddr, loopback::Server<()>) {
    serve_with_headers(body, std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
}

fn config(addr: std::net::SocketAddr) -> ModelConfig {
    ModelConfig {
        model: "loopback".into(),
        base_url: llxprt_code_rs::profile::RedactedUrl::parse(&format!("http://{addr}/v1"))
            .unwrap(),
        api_key: "loopback-key".into(),
        keyfile_path: None,
        max_output_tokens: None,
        timeout: None,
        model_params: None,
        context_limit: None,
        streaming_enabled: false,
    }
}

fn chat_body(finish_reason: &str, calls_json: Option<&str>) -> String {
    let message = match calls_json {
        Some(calls) => {
            format!(r#""message": {{"role":"assistant","content":null,"tool_calls":[{calls}]}}"#)
        }
        None => r#""message": {"role":"assistant","content":"hello"}"#.to_string(),
    };
    let reason = if finish_reason == "null" {
        "null".to_string()
    } else {
        format!("\"{finish_reason}\"")
    };
    format!(
        r#"{{"id":"1","object":"chat.completion","created":1,"model":"loopback","choices":[{{"index":0,{message},"finish_reason":{reason}}}]}}"#
    )
}

fn request_one(cfg: &ModelConfig) -> Result<LlmResult, String> {
    let tools = llxprt_code_rs::tools::tool_specs(false);
    let adapter = make_adapter(cfg).map_err(|e| e.message)?;
    let reqs = vec![llxprt_code_rs::adapter::system_request("s")];
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(adapter.request(&reqs, &tools))
        .map_err(|error| error.to_string())
}

/// Unknown finish reasons remain typed as unknown even when their raw spelling is accepted for a
/// known reason by another transport.
#[test]
fn unknown_finish_reason_fails() {
    let tool_call = r#"{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}"#;
    for (reason, calls) in [
        ("weird_reason", None),
        ("end_turn", None),
        ("stop_sequence", None),
        ("tool_call", Some(tool_call)),
    ] {
        let (addr, _server) = serve(chat_body(reason, calls));
        let got = request_one(&config(addr)).expect("transport ok");
        assert_eq!(
            got.finish_reason,
            Some(FinishReason::Other(reason.to_string())),
            "raw reason preserved as unknown"
        );
        let err = llxprt_code_rs::agent::finish_check(&got).expect_err("unknown reason must fail");
        assert!(err.contains(reason), "{err}");
    }
}

/// `stop` with a tool call is internally inconsistent and must fail before any tool runs.
#[test]
fn stop_with_tool_call_fails() {
    let (addr, _server) = serve(chat_body(
        "stop",
        Some(
            r#"{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"x\"}"}}"#,
        ),
    ));
    let got = request_one(&config(addr)).expect("transport ok");
    assert_eq!(got.finish_reason, Some(FinishReason::Stop));
    assert_eq!(got.calls.len(), 1);
    let err = llxprt_code_rs::agent::finish_check(&got).expect_err("stop + tool call must fail");
    assert!(err.contains("stop"), "{err}");
}

/// Protocol-invalid response envelopes fail in the provider parser, before a tool call can reach
/// the host executor.
#[test]
fn invalid_response_role_and_tool_type_fail_before_execution() {
    let call = r#"{"id":"c1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"created.txt\",\"content\":\"must not run\"}"}}"#;
    let invalid_role = chat_body("tool_calls", Some(call)).replacen(
        r#""role":"assistant""#,
        r#""role":"user""#,
        1,
    );
    let invalid_type = chat_body("tool_calls", Some(call)).replacen(
        r#""type":"function""#,
        r#""type":"not_function""#,
        1,
    );

    for body in [invalid_role, invalid_type] {
        let (addr, _server) = serve(body);
        assert!(
            request_one(&config(addr)).is_err(),
            "invalid provider envelope reached the host"
        );
    }
}

/// `tool_call` with zero calls must fail.
#[test]
fn tool_call_with_no_calls_fails() {
    let (addr, _server) = serve(chat_body("tool_call", None));
    let got = request_one(&config(addr)).expect("transport ok");
    let err =
        llxprt_code_rs::agent::finish_check(&got).expect_err("tool_call with no calls must fail");
    assert!(err.contains("tool_call"), "{err}");
}

/// A malformed raw argument (invalid JSON) must be preserved as the raw string by the vendored
/// transport and must not parse into a normalized `{}` that could round-trip as success.
#[test]
fn malformed_raw_args_are_preserved() {
    let (addr, _server) = serve(chat_body(
        "tool_call",
        Some(
            r#"{"id":"c1","type":"function","function":{"name":"read_file","arguments":"{bad json"}}"#,
        ),
    ));
    let got = request_one(&config(addr)).expect("transport ok");
    assert_eq!(got.calls.len(), 1);
    // The raw malformed string is the payload; the adapter never coerced it to `{}`.
    assert!(
        got.calls[0].args_json.contains("bad json"),
        "{:?}",
        got.calls[0].args_json
    );
    // Executing a malformed arg fails, never a successful round.
    let err = llxprt_code_rs::agent::parse_object_args(&got.calls[0]);
    assert!(err.is_err(), "malformed args must be rejected");
}

/// A loopback profile with no credentials at all reaches the real transport: the config
/// gate resolves the empty key (issue #8), the request completes, and the wire carries no
/// `Authorization` header. A loopback profile that *does* carry a key still sends it.
#[test]
fn credential_less_loopback_profile_sends_no_authorization_header() {
    use llxprt_code_rs::model::ModelConfig;
    use llxprt_code_rs::profile::parse_profile_value;
    use serde_json::json;

    for (auth_key, expect_header) in [(None, false), (Some("local-key"), true)] {
        let seen: std::sync::Arc<std::sync::Mutex<Vec<String>>> = Default::default();
        let (addr, _server) = serve_with_headers(chat_body("stop", None), seen.clone());
        let mut ephemeral = json!({"base-url": format!("http://{addr}/v1")});
        if let Some(key) = auth_key {
            ephemeral["auth-key"] = json!(key);
        }
        let p = parse_profile_value(
            &json!({
                "provider": "openai",
                "model": "loopback",
                "ephemeralSettings": ephemeral
            }),
            "t",
        )
        .expect("loopback profile must parse");
        let cfg = ModelConfig::from_profile(&p, true, true)
            .unwrap_or_else(|e| panic!("credential-less loopback profile must resolve: {e}"));
        let got = request_one(&cfg).expect("loopback request");
        assert_eq!(got.finish_reason.as_ref(), Some(&FinishReason::Stop));
        let got = seen.lock().unwrap().clone();
        if expect_header {
            assert_eq!(got, vec!["Bearer local-key".to_string()]);
        } else {
            assert!(
                got.is_empty(),
                "a credential-less loopback request must send no Authorization header"
            );
        }
    }
}

/// A missing finish_reason must fail.
#[test]
fn missing_finish_reason_fails() {
    let (addr, _server) = serve(chat_body("null", None));
    let got = request_one(&config(addr)).expect("transport ok");
    assert!(got.finish_reason.is_none());
    let err = llxprt_code_rs::agent::finish_check(&got).expect_err("missing reason must fail");
    assert!(err.contains("missing"), "{err}");
}

/// The accepted endpoint forms, including nested provider prefixes such as z.ai's
/// `/api/paas/v4` and FriendliGLM's `/serverless/v1`, all reach a loopback
/// chat/completions request. Each derived request path is verified; a base whose path
/// already repeats the API suffix is rejected by [`ModelConfig::from_profile`], so it
/// never issues a request.
#[test]
fn endpoint_route_matrix_and_loopback_requests() {
    use llxprt_code_rs::model::ModelConfig;
    use llxprt_code_rs::model::ModelError;
    use llxprt_code_rs::profile::parse_profile_value;
    use serde_json::json;

    // Accepted base forms derive the expected full route: a bare origin keeps the
    // documented /v1 route, and a declared prefix keeps that prefix.
    for (base, expected) in [
        (
            "http://127.0.0.1:8080",
            "http://127.0.0.1:8080/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/",
            "http://127.0.0.1:8080/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/v1",
            "http://127.0.0.1:8080/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/v1/",
            "http://127.0.0.1:8080/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/api/paas/v4",
            "http://127.0.0.1:8080/api/paas/v4/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/serverless/v1",
            "http://127.0.0.1:8080/serverless/v1/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/chat/completions",
            "http://127.0.0.1:8080/chat/completions",
        ),
        (
            "http://127.0.0.1:8080/v1/chat/completions",
            "http://127.0.0.1:8080/v1/chat/completions",
        ),
    ] {
        assert_eq!(
            llxprt_code_rs::agent::chat_route(base),
            expected,
            "route for {base}"
        );
    }

    // Every accepted form resolves through from_profile and reaches the loopback request path.
    for host_path in [
        "",
        "/",
        "/v1",
        "/v1/",
        "/api/paas/v4",
        "/api/paas/v4/",
        "/serverless/v1",
        "/chat/completions",
        "/v1/chat/completions",
    ] {
        let (addr, _server) = serve(chat_body("stop", None));
        let base = format!("http://{addr}{host_path}");
        let p = parse_profile_value(
            &json!({
                "provider": "openai",
                "model": "m",
                "ephemeralSettings": {"base-url": base, "auth-key": "k"}
            }),
            "t",
        )
        .expect("loopback profile must parse");
        let cfg = ModelConfig::from_profile(&p, true, true)
            .unwrap_or_else(|e| panic!("base {base} must resolve: {e}"));
        // The real adapter reaches the loopback request path for every accepted form.
        let got = request_one(&cfg).expect("loopback request on accepted form");
        assert_eq!(
            got.finish_reason.as_ref(),
            Some(&FinishReason::Stop),
            "accepted loopback request for {base}"
        );
    }

    // A base whose path already repeats the API suffix, or that carries an empty
    // path segment, is rejected before any request.
    for bad in [
        "http://127.0.0.1:8080/inference/v1/chat/completions",
        "http://127.0.0.1:8080/chat/completions/v1",
        "http://127.0.0.1:8080/api//paas/v4",
    ] {
        let p = parse_profile_value(
            &json!({
                "provider": "openai",
                "model": "m",
                "ephemeralSettings": {"base-url": bad, "auth-key": "k"}
            }),
            "t",
        )
        .expect("the malformed route profile must parse before construction");
        let err =
            ModelConfig::from_profile(&p, true, true).expect_err("a repeated suffix must reject");

        assert!(matches!(err, ModelError::InvalidEndpoint(_)), "{err}");
        assert!(
            !format!("{err}").contains("completions"),
            "no unsanitized path echoed"
        );
    }
}

#[test]
fn request_budget_constants_keep_their_public_agent_paths() {
    assert_eq!(llxprt_code_rs::agent::PER_REQUEST_OVERHEAD_BYTES, 512);
    assert_eq!(llxprt_code_rs::agent::PER_PART_OVERHEAD_BYTES, 128);
}

/// A configured request timeout fires as a timeout without the diagnostic asserting a duration
/// it cannot know. Issue #10 observed a 900-second `stream-first-response-timeout-ms` value
/// surfacing as "timed out after 30s"; the transport reports only that it timed out.
#[test]
fn timed_out_transport_reports_no_duration() {
    use std::io::Read as _;

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let addr = listener.local_addr().unwrap();
    let _server = loopback::spawn(listener, move |listener| {
        loop {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionAborted => break,
                Err(error) => panic!("accept: {error}"),
            };
            // Read the request, then never answer, so the configured request timeout fires.
            let mut buffer = [0u8; 8192];
            while stream.read(&mut buffer).unwrap_or(0) > 0 {
                let _ = buffer;
            }
        }
    });

    let mut cfg = config(addr);
    cfg.timeout = Some(std::time::Duration::from_millis(150));

    let err = request_one(&cfg).expect_err("a silent provider must time out");
    assert_eq!(
        err,
        "model transport failed (origin timeout, class connectivity, retryable); request not replayed"
    );
    assert!(
        !err.chars().any(|c| c.is_ascii_digit()),
        "diagnostic asserted a duration: {err}"
    );
}
