//! Release-only, network-free history-growth benchmark for `--mem-profile`.
//!
//! Run with:
//! `cargo test --offline --locked --release --test lazy_context_memory -- --ignored --nocapture`
//! Override cases with `LAZY_CONTEXT_BENCH_CASES=turns:payload_kib,...` and providers
//! with `LAZY_CONTEXT_BENCH_PROVIDERS=openai,openai-responses,anthropic`.
#[path = "../src/test_loopback.rs"]
mod loopback;

use serde_json::{json, Value};
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output};

#[derive(Clone, Copy)]
struct Case {
    turns: usize,
    payload_bytes: usize,
}

fn cases() -> Vec<Case> {
    let value = std::env::var("LAZY_CONTEXT_BENCH_CASES")
        .unwrap_or_else(|_| "4:2,10:4,20:8,7:64".to_string());
    value
        .split(',')
        .map(|item| {
            let (turns, kib) = item
                .split_once(':')
                .unwrap_or_else(|| panic!("invalid benchmark case {item:?}, expected turns:kib"));
            let turns = turns.parse().expect("turn count must be an integer");
            let kib: usize = kib.parse().expect("payload size must be an integer");
            assert!(turns > 0 && kib > 0, "benchmark values must be positive");
            Case {
                turns,
                payload_bytes: kib * 1024,
            }
        })
        .collect()
}

fn providers() -> Vec<String> {
    std::env::var("LAZY_CONTEXT_BENCH_PROVIDERS")
        .unwrap_or_else(|_| "openai,openai-responses,anthropic".to_string())
        .split(',')
        .map(str::to_owned)
        .collect()
}

fn payload(size: usize) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(size);
    while bytes.len() < size {
        let remaining = size - bytes.len();
        let line_len = remaining.min(256);
        bytes.extend(std::iter::repeat_n(b'x', line_len.saturating_sub(1)));
        if bytes.len() < size {
            bytes.push(b'\n');
        }
    }
    bytes
}

fn profile(work: &Path, address: std::net::SocketAddr, provider: &str) {
    std::fs::create_dir_all(work.join("profiles")).unwrap();
    let base_url = match provider {
        "openai-responses" => format!("http://{address}/v1/responses"),
        "openai" | "anthropic" => format!("http://{address}/v1"),
        other => panic!("unsupported loopback provider {other:?}"),
    };
    std::fs::write(
        work.join("profiles/memory.json"),
        json!({
            "provider": provider,
            "model": "lazy-context-loopback",
            "ephemeralSettings": {
                "base-url": base_url,
                "auth-key": "lazy-context-benchmark-key"
            }
        })
        .to_string(),
    )
    .unwrap();
}

/// Read one provider request, framed by `Content-Length` or chunked transfer
/// coding, and return its exact raw body bytes plus the parsed JSON.
fn read_request(stream: &mut loopback::Connection) -> (usize, Value) {
    let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
    let mut length = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "incomplete HTTP headers"
        );
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            let value = value.trim();
            if key.eq_ignore_ascii_case("content-length") {
                length = Some(value.parse::<usize>().unwrap());
            }
            if key.eq_ignore_ascii_case("transfer-encoding")
                && value.eq_ignore_ascii_case("chunked")
            {
                chunked = true;
            }
        }
    }
    let body = if chunked {
        loopback::dechunk_body(&mut reader).unwrap()
    } else {
        let mut body = vec![0; length.expect("request has content-length")];
        reader.read_exact(&mut body).unwrap();
        body
    };
    (body.len(), serde_json::from_slice(&body).unwrap())
}

fn response(provider: &str, tool: bool, turn: usize, assistant_bytes: usize) -> Value {
    let call_id = format!("lazy-read-{turn}");
    let arguments = json!({
        "path": "fixture.txt",
        "max_output_bytes": assistant_bytes + 8192
    })
    .to_string();
    let assistant = "a".repeat(assistant_bytes);
    match provider {
        "anthropic" => json!({
            "id": format!("msg-{turn}"),
            "type": "message",
            "role": "assistant",
            "model": "lazy-context-loopback",
            "stop_reason": if tool { "tool_use" } else { "end_turn" },
            "content": if tool {
                json!([{
                    "type": "tool_use",
                    "id": call_id,
                    "name": "read_file",
                    "input": {
                        "path": "fixture.txt",
                        "max_output_bytes": assistant_bytes + 8192
                    }
                }])
            } else {
                json!([{ "type": "text", "text": assistant }])
            },
            "usage": {
                "input_tokens": 10,
                "output_tokens": 10,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0
            }
        }),
        "openai-responses" => json!({
            "id": format!("resp-{turn}"),
            "object": "response",
            "created_at": 1,
            "model": "lazy-context-loopback",
            "status": "completed",
            "output": if tool {
                json!([{
                    "id": format!("item-{turn}"),
                    "type": "function_call",
                    "status": "completed",
                    "call_id": call_id,
                    "name": "read_file",
                    "arguments": arguments
                }])
            } else {
                json!([{
                    "id": format!("item-{turn}"),
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": assistant }]
                }])
            },
            "usage": {
                "input_tokens": 10,
                "output_tokens": 10,
                "total_tokens": 20,
                "input_tokens_details": { "cached_tokens": 0 }
            }
        }),
        "openai" => json!({
            "id": format!("chat-{turn}"),
            "object": "chat.completion",
            "created": 1,
            "model": "lazy-context-loopback",
            "choices": [{
                "index": 0,
                "finish_reason": if tool { "tool_calls" } else { "stop" },
                "message": if tool {
                    json!({
                        "role": "assistant",
                        "content": "Reading the fixture.",
                        "tool_calls": [{
                            "id": call_id,
                            "type": "function",
                            "function": {
                                "name": "read_file",
                                "arguments": arguments
                            }
                        }]
                    })
                } else {
                    json!({ "role": "assistant", "content": assistant })
                }
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 10,
                "total_tokens": 20,
                "prompt_tokens_details": { "cached_tokens": 0 }
            }
        }),
        other => panic!("unsupported loopback provider {other:?}"),
    }
}

fn run_server_turn(
    work: &Path,
    provider: &str,
    session: &str,
    turn: usize,
    payload_bytes: usize,
    profile_path: Option<&Path>,
) -> (Output, Vec<usize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    profile(work, address, provider);
    let server_provider = provider.to_owned();
    let server = loopback::spawn(listener, move |listener| -> Result<Vec<usize>, String> {
        let mut lengths = Vec::new();
        for is_tool in [true, false] {
            let (mut stream, _) = listener
                .accept()
                .map_err(|error| format!("loopback accept failed: {error}"))?;
            let (length, _request) = read_request(&mut stream);
            lengths.push(length);
            let body = response(&server_provider, is_tool, turn, payload_bytes).to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .map_err(|error| format!("loopback write failed: {error}"))?;
        }
        Ok(lengths)
    });

    let mut command = Command::new(env!("CARGO_BIN_EXE_llxprt-code-rs"));
    command
        .env("LLXPRT_CONFIG_HOME", work)
        .env("NO_PROXY", "127.0.0.1,localhost")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env_remove("ALL_PROXY")
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("all_proxy")
        .args(["--profile", "memory", "--session", session, "--cwd"])
        .arg(work)
        .args([
            "-p",
            &format!("Read fixture.txt then report benchmark turn {turn}."),
        ]);
    if let Some(path) = profile_path {
        command.arg("--mem-profile").arg(path);
    }
    let output = command.output().unwrap();
    let server_result = server.join().unwrap();
    assert!(
        output.status.success(),
        "provider={provider} turn={turn} server={server_result:?}: {}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lengths =
        server_result.unwrap_or_else(|error| panic!("provider={provider} turn={turn}: {error}"));
    let envelope: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(envelope["status"], "ok");
    assert_eq!(envelope["tool_calls"], 1);
    (output, lengths)
}

fn run_case(provider: &str, case: Case) {
    let work = tempfile::tempdir().unwrap();
    let session = format!(
        "lazy-{provider}-{}-{}",
        case.turns,
        case.payload_bytes / 1024
    );
    std::fs::write(work.path().join("fixture.txt"), payload(case.payload_bytes)).unwrap();

    // Build the on-disk conversation in separate CLI processes. The profiled probe is
    // deliberately one additional turn, so its process must recover and materialize all
    // preceding turns before sending either provider request.
    for turn in 0..case.turns {
        run_server_turn(
            work.path(),
            provider,
            &session,
            turn,
            case.payload_bytes,
            None,
        );
    }

    let profile_path = work.path().join("probe-memory.jsonl");
    let (_, request_body_bytes) = run_server_turn(
        work.path(),
        provider,
        &session,
        case.turns,
        case.payload_bytes,
        Some(&profile_path),
    );
    let events: Vec<Value> = std::fs::read_to_string(&profile_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(events.first().unwrap()["phase"], "startup_observed");
    assert_eq!(events.last().unwrap()["phase"], "profile_complete");
    assert_eq!(events.last().unwrap()["outcome"], "ok");
    assert!(events
        .iter()
        .any(|event| event["phase"] == "requests_materialized"));
    assert!(events
        .iter()
        .any(|event| event["phase"] == "tool_exec_after"));
    assert!(events
        .iter()
        .any(|event| event["phase"] == "model_call_before"));
    assert!(
        events.last().unwrap()["turn_output_bytes"]
            .as_u64()
            .unwrap()
            >= case.payload_bytes as u64,
        "loopback tool did not return the requested payload: {}",
        events.last().unwrap()
    );
    assert!(
        events.last().unwrap()["turn_assistant_bytes"]
            .as_u64()
            .unwrap()
            >= case.payload_bytes as u64,
        "loopback assistant response was not large: {}",
        events.last().unwrap()
    );

    let peak = events
        .iter()
        .map(|event| event["peak_rss_bytes"].as_u64().unwrap())
        .max()
        .unwrap();
    let last_session_write = events
        .iter()
        .rposition(|event| event["phase"] == "session_written")
        .unwrap();
    let phase_events: Vec<Value> = events
        .iter()
        .enumerate()
        .filter(|(index, event)| {
            matches!(
                event["phase"].as_str(),
                Some(
                    "startup_observed"
                        | "session_store_opened"
                        | "reservation_complete"
                        | "session_read"
                        | "requests_materialized"
                        | "model_call_before"
                        | "model_call_after"
                        | "tool_exec_after"
                        | "pre_exit"
                        | "profile_complete"
                )
            ) || (event["phase"] == "session_written" && *index == last_session_write)
        })
        .map(|(_, event)| {
            json!({
                "phase": event["phase"],
                "call_index": event["call_index"],
                "rss_bytes": event["rss_bytes"],
                "peak_rss_bytes": event["peak_rss_bytes"],
                "heap_allocated_bytes": event["heap_allocated_bytes"],
                "heap_freed_bytes": event["heap_freed_bytes"],
                "heap_live_bytes": event["heap_live_bytes"],
                "heap_peak_live_bytes": event["heap_peak_live_bytes"],
                "heap_interval_peak_live_bytes": event["heap_interval_peak_live_bytes"],
                "request_estimate_bytes": event["request_estimate_bytes"],
                "tool_result_persisted_bytes": event["tool_result_persisted_bytes"],
                "turn_output_bytes": event["turn_output_bytes"],
                "turn_assistant_bytes": event["turn_assistant_bytes"]
            })
        })
        .collect();
    println!(
        "LAZY_CONTEXT_BENCH {}",
        json!({
            "provider": provider,
            "history_turns": case.turns,
            "probe_turn": case.turns + 1,
            "payload_bytes": case.payload_bytes,
            "peak_rss_bytes": peak,
            "request_body_bytes": request_body_bytes,
            "phases": phase_events
        })
    );
}

#[test]
#[ignore = "release-only memory benchmark; invoke explicitly with cargo test --release"]
fn release_loopback_history_memory_benchmark() {
    let executable = std::env::current_exe().expect("resolve benchmark executable");
    assert!(
        executable
            .components()
            .any(|component| component.as_os_str() == "release"),
        "memory measurements must use a release build"
    );
    for provider in providers() {
        for case in cases() {
            run_case(&provider, case);
        }
    }
}
