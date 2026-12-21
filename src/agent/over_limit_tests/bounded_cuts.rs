//! The retained request shape depends on recent work, not session depth.
use super::boundaries::{admitted_round, append_live};
use super::*;
use crate::agent::over_limit::request_total_bytes;
use serdes_ai::core::{ModelRequest, ModelRequestPart, ModelResponsePart};

fn field(name: &str, i: usize) -> String {
    format!("{name}-{i:02} {}-tail", "界".repeat(200))
}

fn cut(depth: usize) -> Vec<ModelRequest> {
    let cwd = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::parse("linear").unwrap(), cwd.path()).unwrap();
    for i in 0..depth {
        let prior = store
            .start_request(None, None, &field("prompt", i), cwd.path())
            .unwrap();
        let summary = field("answer", i);
        let mut round = admitted_round(&store, &format!("read-{i:02}"), &"e".repeat(1024));
        round.assistant = "narration".repeat(100);
        for r in completed_history_rounds(&summary, &[round]) {
            store.publish(&prior, &[r]).unwrap();
        }
        store
            .finalize(&prior, &summary, &Default::default())
            .unwrap();
    }
    let current = store
        .start_request(None, None, "current", cwd.path())
        .unwrap();
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![])),
        cwd.path().into(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let mut requests = agent.materialize_requests(&store, &current).unwrap();
    let live = admitted_round(&store, "live", "current evidence");
    append_live(&mut requests, &live);
    let tools = crate::tools::tool_specs(false);
    let before = requests.clone();
    assert!(
        crate::agent::history::through_history(&mut requests, |h| turn.compact_provider_context(
            &store,
            &current,
            h,
            &[live]
        ))
        .unwrap()
    );
    println!(
        "depth={depth}: {} requests, {} bytes -> {} requests, {} bytes",
        before.len(),
        request_total_bytes(&before, &tools),
        requests.len(),
        request_total_bytes(&requests, &tools)
    );
    assert!(requests.starts_with(&before[..2]));
    assert!(requests.ends_with(&before[before.len() - 3..]));
    requests
}

fn check_pairs(requests: &[ModelRequest], depth: usize) {
    let mut ids = Vec::new();
    for pair in requests.windows(2) {
        if let [ModelRequestPart::ModelResponse(r)] = pair[0].parts.as_slice() {
            for part in &r.parts {
                if let ModelResponsePart::ToolCall(call) = part {
                    let result = pair[1].tool_returns().next().unwrap();
                    assert_eq!(call.tool_call_id, result.tool_call_id);
                    ids.push(call.tool_call_id.as_deref().unwrap());
                }
            }
        }
    }
    assert_eq!(
        ids,
        [
            format!("read-{:02}", depth - 2),
            format!("read-{:02}", depth - 1),
            "live".to_string()
        ]
    );
    assert_eq!(requests.iter().flat_map(|r| r.tool_returns()).count(), 3);
}

#[test]
fn linear_cuts_bound_both_messages_and_checkpoint_bytes() {
    let samples = [3, 6, 12].map(|depth| (depth, cut(depth)));
    for (depth, requests) in samples {
        assert_eq!(requests.len(), 14);
        assert!(request_total_bytes(&requests, &crate::tools::tool_specs(false)) < 49_152);
        check_pairs(&requests, depth);
        let [ModelRequestPart::SystemPrompt(head)] = requests[2].parts.as_slice() else {
            panic!("missing checkpoint")
        };
        assert_eq!(head.dynamic_ref.as_deref(), Some("context-checkpoint"));
        let (_, earlier) = head.content.split_once("Earlier turns").unwrap();
        assert!(earlier.len() + "Earlier turns".len() <= 8192);
        let omitted = depth.saturating_sub(2 + 7);
        assert!(earlier.contains(&format!("omitted older turns: {omitted}")));
        assert!(!earlier.contains("-tail"));
        let mut rest = earlier;
        for i in (omitted..depth - 2).rev() {
            for name in ["prompt", "answer"] {
                let text = field(name, i);
                let prefix = &text[..511];
                rest = rest.split_once(prefix).unwrap().1;
            }
        }
        for i in 0..omitted {
            assert!(!earlier.contains(&format!("prompt-{i:02}")));
        }
    }
}
