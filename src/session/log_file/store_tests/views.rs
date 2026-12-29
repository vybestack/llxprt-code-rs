use super::*;
use crate::{
    context_gateway::Status,
    session::{RoundRecord, StreamRetryRecord},
};
use serdes_ai::core::{ModelResponse, ModelResponsePart, ThinkingPart};

fn read(root: &Path) -> Store {
    Store::open_read_only(root, "chat", root).unwrap()
}

fn send(s: &mut Store, r: &Request, id: &str, result: &mut LlmResult) {
    let mut send = intent(r, id);
    send.allowance = 65536;
    let _permit = s.send_intent(r, send).unwrap();
    let executions = result
        .calls
        .iter()
        .map(|c| ExecutionIntent {
            id: c.id.clone(),
            tool: c.name.clone(),
            args: c.args_json.clone(),
            read_only: true,
            completion: None,
        })
        .collect();
    s.admit_reply(r, id, result, executions).unwrap();
}

fn reasoning(ids: &[&str]) -> LlmResult {
    let mut response = ModelResponse::new();
    response
        .parts
        .push(ModelResponsePart::Thinking(ThinkingPart::new("private")));
    let mut result = reply(ids);
    result.thinking = "readable".into();
    result.continuation = crate::reasoning::Continuation::capture(&response);
    assert!(result.continuation.is_some());
    result
}

#[test]
fn durable_rounds_include_reasoning_refusals_and_final_text_but_not_live_results() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let mut first = reasoning(&["a", "b"]);
    send(&mut s, &r, "first", &mut first);
    let mut refused = tool("b");
    refused.ok = false;
    refused.refused = true;
    refused.result = "denied".into();
    let calls = vec![tool("a"), refused];
    for call in &calls {
        s.complete_tool(&r, call).unwrap();
    }
    finish(&mut s, &r);
    drop(s);
    let s = read(root);
    let expected = [
        RoundRecord {
            thinking: first.thinking,
            continuation: first.continuation,
            assistant: first.text,
            calls,
        },
        RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: "answer".into(),
            calls: vec![],
        },
    ];
    let rounds = s.rounds(&r).unwrap();
    assert_eq!(
        serde_json::to_value(&rounds).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert!(rounds[0].calls.iter().all(|c| c.result_live.is_empty()));
    for (i, round) in expected.iter().enumerate() {
        let got = s.read_round("b1", i).unwrap();
        assert_eq!(
            serde_json::to_value(got).unwrap(),
            serde_json::to_value(round).unwrap()
        );
    }
    assert!(s.read_round("b1", 2).is_err());
    assert!(s.read_round("b9", 0).is_err());
    assert!(s.in_flight().unwrap().is_none());
}

#[test]
fn unfinished_batch_separates_completed_pairs_from_capped_unmatched_starts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let mut first = reply(&["a", "b", "c"]);
    first.calls[1].args_json = serde_json::json!({"file": "日".repeat(3000)}).to_string();
    send(&mut s, &r, "first", &mut first);
    s.complete_tool(&r, &tool("a")).unwrap();
    drop(s);
    {
        let s = read(root);
        let request = s.current_request().unwrap().unwrap();
        let recovered = s.recovery(&request).unwrap();
        assert_eq!(recovered.replies, vec![serde_json::to_vec(&first).unwrap()]);
        assert_eq!(recovered.rounds.len(), 1);
        let calls = &recovered.rounds[0].calls;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].id, "a");
        assert_eq!(calls[0].result, "stub");
        assert!(calls[0].result_live.is_empty());
        let pending = s.in_flight().unwrap().unwrap();
        assert_eq!(
            pending.reason,
            Some(Interruption::ToolStart(vec!["b".into(), "c".into()]))
        );
        assert_eq!(pending.tools.len(), 2);
        let b = &pending.tools[0];
        assert_eq!(
            (&*b.tool, &*b.id, b.turn, b.round, b.position),
            ("read", "b", 1, 1, 1)
        );
        assert!(b.args.contains('日'));
        assert!(b.args.len() <= 8192);
        assert_eq!(pending.tools[1].position, 2);
        assert_eq!(s.inspect().unwrap()[0].executions.len(), 3);
    }
    let s = open(root);
    assert_eq!(s.in_flight().unwrap().unwrap().tools[0].id, "b");
}

#[test]
fn retry_rejects_the_first_send_and_restart_never_authorizes_the_second() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    s.record_stream_retry(
        &r,
        StreamRetryRecord {
            round: 1,
            retry: 1,
            delay_ms: 30,
            events: 2,
        },
    )
    .unwrap();
    let _permit = s.send_intent(&r, intent(&r, "second")).unwrap();
    assert_eq!(s.inspect().unwrap()[1].status, Status::Intent);
    drop(s);
    let s = read(root);
    let seen = s.inspect().unwrap();
    assert_eq!(seen[0].status, Status::Rejected);
    assert_eq!(seen[1].status, Status::Indeterminate);
    assert!(seen.iter().all(|t| t.executions.is_empty()));
    assert!(s.recovery(&r).is_err());
    let pending = s.in_flight().unwrap().unwrap();
    assert_eq!(pending.send.as_deref(), Some("second"));
    assert_eq!(
        pending.reason,
        Some(Interruption::SendIntent("second".into()))
    );
}

#[test]
fn seed_rounds_survive_a_cut_but_are_not_recovered_twice() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    send(&mut s, &r, "one", &mut reasoning(&["a"]));
    s.complete_tool(&r, &tool("a")).unwrap();
    let next = s
        .promote(
            &r,
            vec![crate::session::conversation::user_request("short")],
            SeedCarry::default(),
        )
        .unwrap();
    let mut last = reply(&[]);
    send(&mut s, &next, "last", &mut last);
    drop(s);
    let s = read(root);
    assert!(matches!(s.rounds(&r), Err(StoreError::Stale)));
    let rounds = s.rounds(&next).unwrap();
    assert_eq!(rounds.len(), 2);
    assert!(rounds[0].continuation.is_some());
    assert_eq!(rounds[0].thinking, "readable");
    let recovered = s.recovery(&next).unwrap();
    assert_eq!(recovered.replies, vec![serde_json::to_vec(&last).unwrap()]);
    assert!(recovered.rounds.is_empty());
    assert_eq!(s.inspect().unwrap()[0].status, Status::Admitted);
}
mod transcript;

#[test]
fn admitted_answer_is_only_available_to_the_matching_reservation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let original = start(&mut s, root);
    let mut answer = reply(&[]);
    answer.finish_reason = Some(serdes_ai::core::messages::FinishReason::Stop);
    send(&mut s, &original, "answer", &mut answer);
    drop(s);
    let mut s = open(root);
    let other = s.start_request(None, None, "different", root).unwrap();
    assert_ne!(original.branch_id, other.branch_id);
    assert!(s.recovery(&other).unwrap().replies.is_empty());
    assert_eq!(
        s.last_end().unwrap().unwrap().outcome,
        Outcome::Interrupted { reason: None }
    );
    finish(&mut s, &other);
    drop(s);
    assert_eq!(open(root).head().turn_count, 2);
}
