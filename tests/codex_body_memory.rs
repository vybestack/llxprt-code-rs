#![cfg(any(target_os = "macos", target_os = "linux"))]

// Only the counting allocator is used here; the lib-test probe helpers are not.
#[allow(dead_code)]
#[path = "../src/allocation_counters.rs"]
mod allocation_counters;
#[path = "../src/memory_profile/sample.rs"]
mod memory_sample;

use serdes_ai::core::messages::{
    ModelRequest, ModelRequestPart, ModelResponse, ModelResponsePart, TextPart, ToolCallPart,
    ToolReturnPart,
};
use serdes_ai::models::history::SharedHistory;
use serdes_ai::models::{telemetry::Collector, Model};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;

#[global_allocator]
static ALLOCATOR: allocation_counters::CountingAllocator = allocation_counters::CountingAllocator;

fn history() -> Vec<ModelRequest> {
    let text = "evidence \"line\"\n".repeat(512);
    (0..80)
        .flat_map(|turn| {
            let mut user = ModelRequest::new();
            user.add_user_prompt("read fixture.txt and report its contents");
            let id = format!("call-{turn}");
            let response = ModelResponse::with_parts(vec![
                ModelResponsePart::ToolCall(
                    ToolCallPart::new("lookup", "{\"path\":\"fixture.txt\"}")
                        .with_tool_call_id(&id),
                ),
                ModelResponsePart::Text(TextPart::new(&text)),
            ]);
            [
                user,
                ModelRequest::with_parts(vec![
                    ModelRequestPart::ModelResponse(Box::new(response)),
                    ModelRequestPart::ToolReturn(
                        ToolReturnPart::success("lookup", text.clone()).with_tool_call_id(id),
                    ),
                ]),
            ]
        })
        .collect()
}

#[tokio::test]
#[ignore = "release-only folded Codex transport memory benchmark"]
async fn release_codex_http_body_memory() {
    let history = SharedHistory::new(history());
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/responses", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream);
        let mut length = None;
        let mut line = String::new();
        loop {
            assert!(reader.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                if key.eq_ignore_ascii_case("content-length") {
                    length = Some(value.trim().parse::<u64>().unwrap());
                }
            }
            line.clear();
        }
        assert!(length.is_none(), "the body is streamed without a length");
        let mut len = 0u64;
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let size = u64::from_str_radix(line.trim(), 16).unwrap();
            if size == 0 {
                break;
            }
            assert_eq!(
                std::io::copy(&mut (&mut reader).take(size + 2), &mut std::io::sink()).unwrap(),
                size + 2
            );
            len += size;
        }
        reader.read_line(&mut line).unwrap();
        assert!(len > 1_300_000);
        let event = concat!(
            "data: {\"type\":\"response.created\",\"sequence_number\":0,\"response\":{\"id\":\"result\",",
            "\"object\":\"response\",\"created_at\":1,\"model\":\"codex-fixture\",",
            "\"status\":\"in_progress\",\"output\":[]}}\n\n",
            "data: {\"type\":\"response.completed\",\"sequence_number\":1,\"response\":{\"id\":\"result\",",
            "\"object\":\"response\",\"created_at\":1,\"model\":\"codex-fixture\",",
            "\"status\":\"completed\",\"output\":[]}}\n\n"
        );
        write!(reader.get_mut(), "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{event}", event.len()).unwrap();
        len
    });
    let model = serdes_ai_responses::client::OpenResponsesModel::new("codex-fixture", endpoint)
        .codex_http();
    let collector = Collector::default();
    let before = allocation_counters::snapshot();
    let response = collector
        .scope(model.request_shared(&history, &Default::default(), &Default::default()))
        .await
        .unwrap();
    assert_eq!(response.vendor_id.as_deref(), Some("result"));
    let len = server.join().unwrap();
    assert_eq!(collector.snapshot().request.unwrap().bytes, len);
    let after = allocation_counters::snapshot();
    let rss = memory_sample::sample().unwrap();
    println!("LAZY_CONTEXT_BENCH_Codex peak_rss_bytes={} heap_peak_live_bytes={} heap_allocated_bytes={} heap_freed_bytes={} heap_live_start_bytes={} heap_live_end_bytes={} wire_bytes={len}",
        rss.peak_rss_bytes, after.peak_live, after.allocated - before.allocated,
        after.freed - before.freed, before.live, after.live);
}
