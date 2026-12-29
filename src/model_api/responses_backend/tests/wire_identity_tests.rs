use super::{codex_wire_fixture_model, find_body_start, read_codex_request};
use crate::agent::CodingAgent;
use crate::session::{SessionId, SessionStore};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::Write as _;
use std::net::TcpListener;

struct CapturedRequest {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn parse_request(request: Vec<u8>) -> CapturedRequest {
    let body_start = find_body_start(&request).expect("request header/body separator");
    let headers = String::from_utf8_lossy(&request[..body_start]);
    let mut lines = headers.split("\r\n");
    let mut request_line = lines.next().unwrap().split_whitespace();
    let method = request_line.next().unwrap().to_owned();
    let path = request_line.next().unwrap().to_owned();
    assert_eq!(request_line.next(), Some("HTTP/1.1"));
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(key, value)| (key.to_ascii_lowercase(), value.trim().to_owned()))
        .collect();
    CapturedRequest {
        method,
        path,
        headers,
        body: request[body_start..].to_vec(),
    }
}

fn response_items(index: usize, tool_call: bool) -> (Value, Value) {
    let reasoning_id = format!("wire-reasoning-{index}");
    let reasoning_summary = if index == 0 {
        json!([])
    } else {
        json!([{"type":"summary_text","text":format!("wire reasoning {index}"),"annotations":[]}])
    };
    let reasoning = json!({
        "type":"reasoning",
        "id":reasoning_id,
        "summary":reasoning_summary,
        "encrypted_content":format!("wire-encrypted-reasoning-{index}"),
        "status":"completed"
    });
    let second_item = if tool_call {
        json!({
            "type":"function_call",
            "id":"wire-function-0",
            "call_id":"wire-call-0",
            "name":"read_file",
            "arguments":"{\"path\":\"input.txt\"}",
            "status":"completed"
        })
    } else {
        json!({
            "type":"message",
            "id":format!("wire-message-{index}"),
            "role":"assistant",
            "phase":"final_answer",
            "content":[{"type":"output_text","text":format!("fixture answer {index}"),"annotations":[]}],
            "status":"completed"
        })
    };
    (reasoning, second_item)
}

fn response_stream(index: usize) -> String {
    response_stream_with_usage(index, None)
}

fn response_stream_with_usage(index: usize, usage: Option<Value>) -> String {
    let tool_call = index == 0;
    let (reasoning, second_item) = response_items(index, tool_call);

    let created = json!({
        "id":format!("wire-response-{index}"),
        "object":"response",
        "created_at":1,
        "status":"in_progress",
        "model":"gpt-6-astra",
        "output":[]
    });
    let mut events = vec![json!({
        "type":"response.created",
        "sequence_number":0,
        "response":created
    })];
    push_output_events(&mut events, index, tool_call, [&reasoning, &second_item]);
    let mut completed = json!({
        "id":format!("wire-response-{index}"),
        "object":"response",
        "created_at":1,
        "status":"completed",
        "model":"gpt-6-astra",
        "output":[]
    });
    if let Some(usage) = usage {
        completed["usage"] = usage;
    }
    events.push(json!({
        "type":"response.completed",
        "sequence_number":events.len(),
        "response":completed
    }));
    events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect()
}

fn push_output_events(events: &mut Vec<Value>, index: usize, tool_call: bool, items: [&Value; 2]) {
    for (output_index, item) in items.into_iter().enumerate() {
        let mut start = item.clone();
        if output_index == 0 {
            start["summary"] = json!([]);
            start.as_object_mut().unwrap().remove("encrypted_content");
        } else if tool_call {
            start["arguments"] = json!("");
            start["status"] = json!("in_progress");
        } else {
            start["content"] = json!([]);
            start["status"] = json!("in_progress");
        }
        events.push(json!({
            "type":"response.output_item.added",
            "sequence_number":events.len(),
            "output_index":output_index,
            "item":start
        }));
        if output_index == 0 && index != 0 {
            events.push(json!({
                "type":"response.reasoning_summary_text.delta",
                "sequence_number":events.len(),
                "item_id":format!("wire-reasoning-{index}"),
                "output_index":0,
                "summary_index":0,
                "delta":format!("wire reasoning {index}")
            }));
        }
        if output_index == 1 && tool_call {
            events.push(json!({
                "type":"response.function_call_arguments.done",
                "sequence_number":events.len(),
                "output_index":1,
                "item_id":"wire-function-0",
                "arguments":"{\"path\":\"input.txt\"}"
            }));
        } else if output_index == 1 {
            events.push(json!({
                "type":"response.output_text.delta",
                "sequence_number":events.len(),
                "output_index":1,
                "item_id":format!("wire-message-{index}"),
                "content_index":0,
                "delta":format!("fixture answer {index}")
            }));
        }
        events.push(json!({
            "type":"response.output_item.done",
            "sequence_number":events.len(),
            "output_index":output_index,
            "item":item
        }));
    }
}

// Match the earlier CLI fixtures: normalize only the one canonical workspace
// path embedded in the body, leaving every other request byte unchanged.
const WORKSPACE_TOKEN: &[u8] = b"<WIRE_IDENTITY_CWD>";

fn portable_body(body: &[u8], workspace: &std::path::Path) -> Vec<u8> {
    let canonical = std::fs::canonicalize(workspace).unwrap();
    let path = canonical.to_string_lossy();
    let path = path.as_bytes();
    let path_count = body
        .windows(path.len())
        .filter(|window| *window == path)
        .count();
    let token_count = body
        .windows(WORKSPACE_TOKEN.len())
        .filter(|window| *window == WORKSPACE_TOKEN)
        .count();
    match (path_count, token_count) {
        (1, 0) => {
            let start = body
                .windows(path.len())
                .position(|window| window == path)
                .unwrap();
            let mut normalized =
                Vec::with_capacity(body.len() - path.len() + WORKSPACE_TOKEN.len());
            normalized.extend_from_slice(&body[..start]);
            normalized.extend_from_slice(WORKSPACE_TOKEN);
            normalized.extend_from_slice(&body[start + path.len()..]);
            normalized
        }
        (0, 1) => body.to_vec(),
        _ => panic!(
            "expected one canonical workspace path or fixture token, found path={path_count}, token={token_count}"
        ),
    }
}

fn assert_replayed_reasoning(body: &Value, index: usize) {
    let input = body["input"].as_array().expect("Codex input is a list");
    let reasoning = input
        .iter()
        .find(|item| item["id"] == format!("wire-reasoning-{index}"))
        .unwrap_or_else(|| panic!("missing replayed reasoning item {index}: {input:?}"));
    assert_eq!(
        reasoning["encrypted_content"],
        format!("wire-encrypted-reasoning-{index}")
    );
    assert_eq!(reasoning["status"], "completed");
}

#[test]
fn production_codex_wire_bodies_match_fixtures_across_agent_restart() {
    let project = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let tmp = project.join("tmp");
    std::fs::create_dir_all(&tmp).unwrap();
    let root = tempfile::tempdir_in(tmp).expect("create isolated workspace");
    std::fs::write(
        root.path().join("input.txt"),
        "stable evidence from read_file\n",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let server = crate::test_loopback::spawn(listener, move |listener| {
        listener.keep_framing.set(true);
        let mut requests = Vec::new();
        for index in 0..3 {
            let (mut connection, _) = listener.accept().expect("accept Codex request");
            let request = parse_request(read_codex_request(&mut connection));
            let body = response_stream(index);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            connection
                .write_all(response.as_bytes())
                .expect("write Codex SSE response");
            requests.push(request);
        }
        requests
    });

    run_codex_fixture_turns(root.path(), port);

    let requests = server.join().expect("Codex fixture server");
    assert_eq!(requests.len(), 3);
    for (request, case) in requests.iter().zip([
        "turn-1-first.json",
        "turn-1-tool-followup.json",
        "turn-2-first.json",
    ]) {
        assert_eq!(request.method, "POST", "codex/{case}");
        assert_eq!(request.path, "/responses", "codex/{case}");
        assert_eq!(
            request.headers["content-type"], "application/json",
            "codex/{case}"
        );
        let framed = request
            .headers
            .get("transfer-encoding")
            .is_some_and(|value| value.eq_ignore_ascii_case("chunked"));
        assert!(framed, "codex/{case}: the body must be streamed chunked");
        assert!(
            !request.headers.contains_key("content-length"),
            "codex/{case}: chunked request must omit content-length"
        );
    }

    assert_codex_request_history(&requests);
    assert_wire_fixtures(project, root.path(), &requests);
}

fn assert_wire_fixtures(
    project: &std::path::Path,
    workspace: &std::path::Path,
    requests: &[CapturedRequest],
) {
    let cases = [
        "turn-1-first.json",
        "turn-1-tool-followup.json",
        "turn-2-first.json",
    ];
    let bless =
        std::env::var_os("WIRE_IDENTITY_BLESS").as_deref() == Some(std::ffi::OsStr::new("1"));
    let fixture_dir = project.join("tests/fixtures/wire-identity/codex");
    if bless {
        std::fs::create_dir_all(&fixture_dir).unwrap();
    }
    for (request, case) in requests.iter().zip(cases) {
        let fixture = fixture_dir.join(case);
        let actual = portable_body(&request.body, workspace);
        if bless {
            std::fs::write(&fixture, &actual).unwrap();
        }
        let expected = std::fs::read(&fixture).unwrap_or_else(|error| {
            panic!(
                "missing fixture {}: {error}; run with WIRE_IDENTITY_BLESS=1",
                fixture.display()
            )
        });
        let expected = portable_body(&expected, workspace);
        let first_difference = actual
            .iter()
            .zip(&expected)
            .position(|(actual, expected)| actual != expected);
        assert!(
            actual == expected,
            "wire bytes differ for codex/{case}: actual={} bytes, fixture={} bytes, first differing offset={first_difference:?}",
            actual.len(),
            expected.len()
        );
    }
}

fn run_codex_fixture_turns(workspace: &std::path::Path, port: u16) {
    let session_id = SessionId::parse("wire-identity-codex").unwrap();
    {
        let store = SessionStore::load_at(&session_id, workspace).unwrap();
        let reserved = store
            .start_request(
                None,
                None,
                "Read input.txt with read_file and report its contents.",
                workspace,
            )
            .unwrap();
        let backend = super::super::ResponsesBackend::new(
            codex_wire_fixture_model(port),
            serdes_ai::ModelSettings {
                timeout: Some(std::time::Duration::from_secs(10)),
                ..Default::default()
            },
        );
        let agent = CodingAgent::with_backend(Box::new(backend), workspace.to_owned(), false)
            .with_max_tool_calls(Some(1));
        let run = agent.run(&store, &reserved).unwrap();
        assert_eq!(run.tool_count, 1);
        assert_eq!(run.summary, "fixture answer 1");
    }
    {
        // Reload through SessionStore and construct a fresh production agent/backend:
        // the third request must use the durable conversation prefix from turn one.
        let store = SessionStore::load_at(&session_id, workspace).unwrap();
        let reserved = store
            .start_request(
                None,
                None,
                "Continue and summarize the earlier result.",
                workspace,
            )
            .unwrap();
        let backend = super::super::ResponsesBackend::new(
            codex_wire_fixture_model(port),
            serdes_ai::ModelSettings {
                timeout: Some(std::time::Duration::from_secs(10)),
                ..Default::default()
            },
        );
        let agent = CodingAgent::with_backend(Box::new(backend), workspace.to_owned(), false);
        let run = agent.run(&store, &reserved).unwrap();
        assert_eq!(run.tool_count, 0);
        assert_eq!(run.summary, "fixture answer 2");
    }
}

fn assert_codex_request_history(requests: &[CapturedRequest]) {
    let first: Value = serde_json::from_slice(&requests[0].body).unwrap();
    let followup: Value = serde_json::from_slice(&requests[1].body).unwrap();
    let restarted: Value = serde_json::from_slice(&requests[2].body).unwrap();
    assert_eq!(first["input"].as_array().unwrap().len(), 1);
    for body in [&first, &followup, &restarted] {
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], true);
        assert_eq!(body["prompt_cache_key"], "loopback-session");
        assert!(body.get("previous_response_id").is_none());
    }
    assert_replayed_reasoning(&followup, 0);
    let followup_input = followup["input"].as_array().unwrap();
    let call_pos = followup_input
        .iter()
        .position(|item| item["call_id"] == "wire-call-0" && item["type"] == "function_call")
        .expect("function call continuation identifier is replayed");
    assert_eq!(followup_input[call_pos + 1]["type"], "function_call_output");
    assert_eq!(followup_input[call_pos + 1]["call_id"], "wire-call-0");
    assert!(followup_input[call_pos + 1]["output"]
        .as_str()
        .unwrap()
        .contains("stable evidence from read_file"));
    assert_replayed_reasoning(&restarted, 0);
    assert_replayed_reasoning(&restarted, 1);
    let restarted_input = restarted["input"].as_array().unwrap();
    assert!(
        restarted_input.starts_with(followup_input),
        "a restart resends the earlier turn exactly as it was first sent"
    );
    let replayed_output = restarted_input
        .iter()
        .any(|item| item["type"] == "function_call_output" && item["call_id"] == "wire-call-0");
    assert!(replayed_output);
}

fn reported(input: u64, output: u64) -> Value {
    json!({"input_tokens":input,"output_tokens":output,"total_tokens":input + output,
        "input_tokens_details":{"cached_tokens":0},"output_tokens_details":{"reasoning_tokens":0}})
}

#[test]
fn codex_tool_follow_up_and_restart_extend_reported_usage() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("input.txt"), "stable evidence\n").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    let port = listener.local_addr().unwrap().port();
    let server = crate::test_loopback::spawn(listener, move |listener| {
        for (index, usage) in [(0, (20_000, 50)), (1, (20_300, 9)), (2, (20_400, 5))] {
            let (mut connection, _) = listener.accept().expect("accept Codex request");
            read_codex_request(&mut connection);
            let body = response_stream_with_usage(index, Some(reported(usage.0, usage.1)));
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            connection
                .write_all(response.as_bytes())
                .expect("write Codex SSE response");
        }
    });
    let session_id = SessionId::parse("codex-baseline").unwrap();
    let store = SessionStore::load_at(&session_id, root.path()).unwrap();
    let turn = |prompt: &str, tools: Option<usize>| {
        let reserved = store
            .start_request(None, None, prompt, root.path())
            .unwrap();
        let backend = super::super::ResponsesBackend::new(
            codex_wire_fixture_model(port),
            serdes_ai::ModelSettings {
                timeout: Some(std::time::Duration::from_secs(10)),
                ..Default::default()
            },
        );
        CodingAgent::with_backend(Box::new(backend), root.path().to_owned(), false)
            .with_max_tool_calls(tools)
            .run(&store, &reserved)
            .unwrap()
            .telemetry
            .unwrap()
            .rounds
    };
    let first = turn(
        "Read input.txt with read_file and report its contents.",
        Some(1),
    );
    let second = turn("Continue and summarize the earlier result.", None);
    server.join().expect("Codex fixture server");
    assert!(first[0].request_token_estimate < 20_000);
    assert_eq!(first[1].reported_input_tokens, Some(20_300));
    // The tool follow-up adds its result to the first reply's reported count.
    assert!(
        (20_050..22_050).contains(&first[1].request_token_estimate),
        "{first:?}"
    );
    // A new process resumes from the last reply's reported count.
    assert!(
        (20_309..22_309).contains(&second[0].request_token_estimate),
        "{second:?}"
    );
}
