//! Capture production CLI request bytes with `WIRE_IDENTITY_BLESS=1 cargo test --offline --locked --test wire_identity`.
//! The fixture key and server responses are fake; no external network is used.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;

struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn response(provider: &str, request: usize) -> Value {
    let tool = request == 0;
    match provider {
        "anthropic" => json!({
            "id": "msg-fixture",
            "type": "message",
            "role": "assistant",
            "model": "fixture",
            "stop_reason": if tool { "tool_use" } else { "end_turn" },
            "content": if tool {
                json!([
                    {"type":"thinking","thinking":"fixture thought","signature":"fixture-signature"},
                    {"type":"tool_use","id":"call-fixture","name":"read_file","input":{"path":"fixture.txt"}}
                ])
            } else {
                json!([{"type":"text","text":"fixture answer"}])
            },
            "usage": {"input_tokens": 10, "output_tokens": 5}
        }),
        "openai-responses" => json!({
            "id": "resp-fixture",
            "object": "response",
            "created_at": 1,
            "model": "fixture",
            "status": "completed",
            "output": if tool {
                json!([
                    {"id":"reasoning-fixture","type":"reasoning","status":"completed","summary":[{"type":"summary_text","text":"fixture thought"}],"encrypted_content":"ZmFrZS1lbmNyeXB0ZWQtY29udGVudA=="},
                    {"id":"item-fixture","type":"function_call","status":"completed","call_id":"call-fixture","name":"read_file","arguments":"{\"path\":\"fixture.txt\"}"}
                ])
            } else {
                json!([{"id":"item-fixture","type":"message","status":"completed","role":"assistant","content":[{"type":"output_text","text":"fixture answer"}]}])
            },
            "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15, "input_tokens_details":{"cached_tokens":0}}
        }),
        _ => json!({
            "id": "chat-fixture",
            "object": "chat.completion",
            "created": 1,
            "model": "fixture",
            "choices": [{
                "index": 0,
                "message": if tool {
                    json!({"role":"assistant","tool_calls":[{"id":"call-fixture","type":"function","function":{"name":"read_file","arguments":"{\"path\":\"fixture.txt\"}"}}]})
                } else {
                    json!({"role":"assistant","content":"fixture answer"})
                },
                "finish_reason": if tool { "tool_calls" } else { "stop" }
            }],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        }),
    }
}

fn read_request(reader: &mut BufReader<loopback::Connection>) -> CapturedRequest {
    let mut request_line = String::new();
    assert!(reader.read_line(&mut request_line).unwrap() > 0);
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap().to_owned();
    let path = parts.next().unwrap().to_owned();
    assert_eq!(parts.next(), Some("HTTP/1.1"));

    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        assert!(reader.read_line(&mut line).unwrap() > 0);
        if line == "\r\n" {
            break;
        }
        let (key, value) = line.trim_end().split_once(':').unwrap();
        headers.insert(key.to_ascii_lowercase(), value.trim().to_owned());
    }
    let body = read_body(reader, &headers);
    CapturedRequest {
        method,
        path,
        headers,
        body,
    }
}

/// Read one request body framed by `Content-Length` or chunked transfer coding.
/// Content-Length keeps the original fixed-length read; chunked framing decodes
/// to the raw payload so both framings compare against the same fixture bytes.
fn read_body(
    reader: &mut BufReader<loopback::Connection>,
    headers: &BTreeMap<String, String>,
) -> Vec<u8> {
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        loopback::dechunk_body(reader).unwrap()
    } else {
        let length = headers["content-length"].parse::<usize>().unwrap();
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        body
    }
}

fn endpoint_path(provider: &str) -> &'static str {
    match provider {
        "openai" => "/v1/chat/completions",
        "openai-responses" => "/v1/responses",
        "anthropic" => "/v1/messages",
        _ => unreachable!(),
    }
}

fn run_cli(work: &std::path::Path, cwd: &std::path::Path, prompt: &str, provider: &str) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    command.current_dir(env!("CARGO_MANIFEST_DIR"));
    let output = command
        .env("LLXPRT_CONFIG_HOME", work)
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .args([
            "--profile",
            "wire-identity",
            "--session",
            "wire-identity-session",
            "--cwd",
        ])
        .arg(cwd)
        .args(["-p", prompt])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{provider}: CLI failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

// The CLI canonicalizes relative `--cwd` before adding it to the injected system prompt.
// Replace only that exact path with a fixture token; every other request byte stays raw.
const FIXTURE_CWD_TOKEN: &[u8] = b"<WIRE_IDENTITY_CWD>";

fn portable_body(body: &[u8], cwd: &std::path::Path) -> Vec<u8> {
    let canonical = std::fs::canonicalize(cwd).unwrap();
    let path = canonical.to_string_lossy();
    let path = path.as_bytes();
    let path_count = body
        .windows(path.len())
        .filter(|window| *window == path)
        .count();
    let token_count = body
        .windows(FIXTURE_CWD_TOKEN.len())
        .filter(|window| *window == FIXTURE_CWD_TOKEN)
        .count();
    match (path_count, token_count) {
        (1, 0) => {
            let start = body
                .windows(path.len())
                .position(|window| window == path)
                .unwrap();
            let mut normalized = Vec::with_capacity(body.len() - path.len() + FIXTURE_CWD_TOKEN.len());
            normalized.extend_from_slice(&body[..start]);
            normalized.extend_from_slice(FIXTURE_CWD_TOKEN);
            normalized.extend_from_slice(&body[start + path.len()..]);
            normalized
        }
        (0, 1) => body.to_vec(),
        _ => panic!(
            "expected exactly one canonical cwd path or fixture token, found path={path_count}, token={token_count}"
        ),
    }
}

fn run_provider(provider: &'static str) {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    std::fs::create_dir_all(root.join("tmp")).unwrap();
    let work = tempfile::tempdir_in(root.join("tmp")).unwrap();
    std::fs::create_dir(work.path().join("profiles")).unwrap();
    let cwd_relative = std::path::PathBuf::from("tmp/wire-identity-cwd").join(provider);
    let cwd = root.join(&cwd_relative);
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(cwd.join("fixture.txt"), "stable evidence from read_file\n").unwrap();
    std::fs::write(
        work.path().join("fixture.txt"),
        "stable evidence from read_file\n",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let base_url = if provider == "openai-responses" {
        format!("http://{addr}/v1/responses")
    } else if provider == "anthropic" {
        format!("http://{addr}")
    } else {
        format!("http://{addr}/v1")
    };
    let ephemeral = json!({"base-url": base_url, "auth-key": "wire-identity-fake-key"});
    std::fs::write(
        work.path().join("profiles/wire-identity.json"),
        json!({"provider":provider,"model":"fixture","ephemeralSettings":ephemeral,"modelParams":{}})
            .to_string(),
    )
    .unwrap();

    let server = loopback::spawn(listener, move |listener| {
        let mut requests = Vec::new();
        for index in 0..3 {
            let connection = listener.accept().unwrap().0;
            let mut reader = BufReader::new(connection);
            let request = read_request(&mut reader);
            let reply = response(provider, index).to_string();
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.len(),
                reply
            )
            .unwrap();
            requests.push(request);
        }
        requests
    });

    run_cli(
        work.path(),
        &cwd_relative,
        "Read fixture.txt using read_file, then report what it contains.",
        provider,
    );
    run_cli(
        work.path(),
        &cwd_relative,
        "Continue this session and summarize the earlier result.",
        provider,
    );
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);

    let cases = [
        "turn-1-first.json",
        "turn-1-tool-followup.json",
        "turn-2-first.json",
    ];
    let bless =
        std::env::var_os("WIRE_IDENTITY_BLESS").as_deref() == Some(std::ffi::OsStr::new("1"));
    let fixture_dir = root.join("tests/fixtures/wire-identity").join(provider);
    if bless {
        std::fs::create_dir_all(&fixture_dir).unwrap();
    }
    for (request, case) in requests.iter().zip(cases) {
        assert_eq!(request.method, "POST", "{provider}/{case}");
        assert_eq!(request.path, endpoint_path(provider), "{provider}/{case}");
        assert_eq!(
            request.headers["content-type"], "application/json",
            "{provider}/{case}"
        );
        let framed = request
            .headers
            .get("transfer-encoding")
            .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
        if framed {
            assert!(
                !request.headers.contains_key("content-length"),
                "{provider}/{case}: chunked request must omit content-length"
            );
        } else {
            assert_eq!(
                request.headers["content-length"],
                request.body.len().to_string(),
                "{provider}/{case}"
            );
        }
        let fixture = fixture_dir.join(case);
        let actual = portable_body(&request.body, &cwd);
        if bless {
            std::fs::write(&fixture, &actual).unwrap();
        }
        let expected = std::fs::read(&fixture).unwrap_or_else(|error| {
            panic!(
                "missing fixture {}: {error}; run with WIRE_IDENTITY_BLESS=1",
                fixture.display()
            )
        });
        let expected = portable_body(&expected, &cwd);
        let first_difference = actual
            .iter()
            .zip(&expected)
            .position(|(actual, expected)| actual != expected);
        assert!(
            actual == expected,
            "wire bytes differ for {provider}/{case}: actual={} bytes, fixture={} bytes, first differing offset={first_difference:?}",
            actual.len(),
            expected.len()
        );
    }
    assert!(
        requests[1]
            .body
            .windows(b"stable evidence from read_file".len())
            .any(|window| window == b"stable evidence from read_file"),
        "{provider}: second request must contain the read_file result"
    );
    match provider {
        "openai-responses" => assert!(
            requests[1]
                .body
                .windows(b"ZmFrZS1lbmNyeXB0ZWQtY29udGVudA==".len())
                .any(|window| window == b"ZmFrZS1lbmNyeXB0ZWQtY29udGVudA=="),
            "Responses reasoning item was not replayed"
        ),
        "anthropic" => assert!(
            requests[1]
                .body
                .windows(b"fixture-signature".len())
                .any(|window| window == b"fixture-signature"),
            "Anthropic thinking signature was not replayed"
        ),
        _ => {}
    }
}

#[test]
fn production_wire_bodies_match_fixtures() {
    for provider in ["openai", "openai-responses", "anthropic"] {
        run_provider(provider);
    }
}
