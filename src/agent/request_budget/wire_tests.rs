//! Check the conservative framing charge against the production send converters.
use super::*;
use crate::adapter::{
    assistant_request, system_request, tool_return_request, user_request, ToolCall,
};
use serdes_ai::models::{telemetry::Collector, Model};
use std::io::{BufRead, Write};

fn requests() -> Vec<serdes_ai::core::ModelRequest> {
    let mut requests = vec![system_request("instructions"), user_request("prompt")];
    for index in 0..120 {
        let id = format!("wire-{index}");
        requests.push(assistant_request(&LlmResult {
            continuation: None,
            thinking: String::new(),
            text: "assistant 界 narration \"quoted\"\n".repeat(10),
            calls: vec![ToolCall {
                id: id.clone(),
                name: "read_file".into(),
                args_json: serde_json::json!({"path":"evidence.txt","max_output_bytes":100})
                    .to_string(),
            }],
            finish_reason: None,
            usage: Default::default(),
        }));
        requests.push(tool_return_request(
            "read_file",
            &id,
            index % 2 == 0,
            "evidence 界 \"quoted\"\n",
        ));
    }
    requests
}

fn models(base: &str) -> Vec<Box<dyn Model>> {
    let client = || reqwest::Client::builder().no_proxy().build().unwrap();
    vec![
        Box::new(crate::adapter::openai_chat_model(
            "test-model",
            "fixture-key",
            &format!("{base}/v1"),
            std::time::Duration::from_secs(5),
        )),
        Box::new(
            serdes_ai::models::anthropic::AnthropicModel::new("test-model", "fixture-key")
                .with_base_url(base),
        ),
        Box::new(
            serdes_ai::models::openai::OpenAIResponsesModel::new("test-model", "fixture-key")
                .with_base_url(format!("{base}/v1")),
        ),
        Box::new(
            serdes_ai_responses::client::OpenResponsesModel::new(
                "test-model",
                format!("{base}/responses"),
            )
            .with_http_client(client()),
        ),
        Box::new(
            serdes_ai_responses::client::OpenResponsesModel::new(
                "test-model",
                format!("{base}/responses"),
            )
            .codex_http()
            .with_http_client(client()),
        ),
    ]
}

/// A peer that reads one chunked request, answers 400 and reports the body length.
fn spawn_peer() -> (String, std::thread::JoinHandle<usize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let peer = std::thread::spawn(move || {
        let (stream, _) = listener.accept().unwrap();
        let mut reader = std::io::BufReader::new(stream);
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let body = crate::test_loopback::dechunk_body(&mut reader).unwrap();
        write!(
            reader.get_mut(),
            "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        body.len()
    });
    (base, peer)
}

#[test]
fn long_turn_overhead_is_conservative_against_actual_send_projections() {
    let requests = crate::context_kernel::security::quote_requests(&requests());
    let tools = crate::tools::tool_specs(true);
    let params = crate::model::SerdeAiParams {
        tools: std::sync::Arc::new(tools.iter().map(crate::adapter::schema_for).collect()),
    }
    .to_model_request_parameters();
    let estimate =
        estimate_request_bytes(&requests) + crate::adapter::estimate_tool_schema_bytes(&tools);
    let parts = requests
        .iter()
        .flat_map(|r| &r.parts)
        .map(|p| serde_json::to_vec(p).unwrap().len())
        .sum::<usize>();
    let framing = estimate_request_bytes(&requests) - parts;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let model_count = models("http://127.0.0.1:9").len();
    for index in 0..model_count {
        // The exact production body for each route is what a loopback peer receives.
        let (base, peer) = spawn_peer();
        let model = models(&base).swap_remove(index);
        let collector = Collector::default();
        runtime
            .block_on(collector.scope(model.request(&requests, &Default::default(), &params)))
            .unwrap_err();
        let wire_len = peer.join().unwrap();
        let wire = collector.snapshot().request.unwrap();
        assert_eq!(wire.bytes as usize, wire_len);
        println!(
            "{}: wire={} estimated={} typed_parts={} framing={}",
            model.system(),
            wire_len,
            estimate,
            parts,
            framing
        );
        assert!(
            wire_len <= estimate,
            "the complete admission guard must remain conservative"
        );
        assert!(
            framing > 120_000,
            "fixture reproduces the issue's large explicit overhead category"
        );
    }
}
