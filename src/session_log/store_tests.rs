use super::{records::*, *};
use crate::{
    adapter::{LlmResult, ToolCall},
    context_gateway::{ExecutionIntent, ProviderClass, TurnKind},
    session::ToolCallRecord,
};
use std::{fs, path::Path};

fn open(root: &Path) -> Store {
    Store::open(root, "chat", root).unwrap()
}
fn start(store: &mut Store, root: &Path) -> Request {
    store.start_request(None, None, "hello", root).unwrap()
}
fn intent(r: &Request, id: &str) -> SendIntent {
    SendIntent {
        identity: id.into(),
        branch: r.branch_id.clone(),
        epoch: 1,
        context_version: 0,
        allowance: 4096,
        class: ProviderClass::StatelessAttested,
        kind: TurnKind::Conversation,
        attempt: r.attempt,
        request_hash: "a".repeat(64),
        contract_hash: "b".repeat(64),
        size: 42,
    }
}
fn reply(ids: &[&str]) -> LlmResult {
    LlmResult {
        continuation: None,
        thinking: String::new(),
        text: "answer".into(),
        calls: ids
            .iter()
            .map(|id| ToolCall {
                id: id.to_string(),
                name: "read".into(),
                args_json: "{}".into(),
            })
            .collect(),
        finish_reason: None,
        usage: Default::default(),
    }
}
fn admit(s: &mut Store, r: &Request, id: &str, ids: &[&str]) -> Result<(), StoreError> {
    let result = reply(ids);
    let calls = result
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
    s.admit_reply(r, id, &result, calls)
}
fn tool(id: &str) -> ToolCallRecord {
    ToolCallRecord {
        id: id.into(),
        name: "read".into(),
        args: "{}".into(),
        ok: true,
        refused: false,
        result: "stub".into(),
        result_live: "sanitized output".into(),
    }
}
fn finish(s: &mut Store, r: &Request) {
    let permit = s.send_intent(r, intent(r, "last")).unwrap();
    admit(s, r, &permit.consume().identity, &[]).unwrap();
    s.finalize(r, "answer", Some(Telemetry(serde_json::json!({"ms":20}))))
        .unwrap();
}
#[test]
fn two_syncs_and_replay_without_writes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    assert!(matches!(
        Store::open(root, "chat", root),
        Err(StoreError::Busy)
    ));
    assert!(matches!(
        Store::open_read_only(root, "chat", root),
        Err(StoreError::Busy)
    ));
    let r = start(&mut s, root);
    assert_eq!(s.sync_count(), 0);
    finish(&mut s, &r);
    assert_eq!(s.sync_count(), 2);
    s.finalize(&r, "answer", None).unwrap();
    assert!(s.fail(&r, "late", None).is_err());
    assert_eq!(s.sync_count(), 2);
    drop(s);
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    let path = root.join("chat.0001.log");
    let before = fs::read(&path).unwrap();
    let mut s = open(root);
    let replay = s.start_request(Some(1), None, "hello", root).unwrap();
    assert!(replay.replay);
    assert_eq!(replay.summary, "answer");
    assert_eq!(replay.round_count, 1);
    assert_eq!(s.sync_count(), 0);
    assert_eq!(before, fs::read(path).unwrap());
}
#[test]
fn single_tool_round_has_five_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    assert!(s.finalize(&r, "answer", None).is_err());
    assert!(admit(&mut s, &r, "first", &[]).is_err());
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    assert_eq!(s.sync_count(), 1);
    assert!(s.send_intent(&r, intent(&r, "again")).is_err());
    assert!(admit(&mut s, &r, "other", &[]).is_err());
    assert!(admit(&mut s, &r, "first", &["a", "a"]).is_err());
    admit(&mut s, &r, "first", &["a"]).unwrap();
    assert_eq!(s.sync_count(), 2);
    assert!(s.complete_tool(&r, &tool("other")).is_err());
    assert!(s.send_intent(&r, intent(&r, "again")).is_err());
    s.complete_tool(&r, &tool("a")).unwrap();
    assert_eq!(s.sync_count(), 3);
    assert!(s.complete_tool(&r, &tool("a")).is_err());
    finish(&mut s, &r);
    assert_eq!(s.sync_count(), 5);
    assert_eq!(s.head().totals.rounds, 2);
    assert_eq!(s.head().totals.tool_entries, 1);
}
#[test]
fn retry_failed_and_interrupted_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    s.fail(&r, "failed", None).unwrap();
    drop(s);
    let mut s = open(root);
    let next = start(&mut s, root);
    assert!(next.retry);
    assert_eq!(next.attempt, 2);
    assert!(s.fail(&r, "oops", None).is_err());
    let _permit = s.send_intent(&next, intent(&next, "first")).unwrap();
    drop(s);
    let mut s = open(root);
    assert_eq!(s.sync_count(), 1);
    assert_eq!(
        s.last_end().unwrap().unwrap().outcome,
        Outcome::Interrupted {
            reason: Some(Interruption::SendIntent("first".into()))
        }
    );
    let retry = start(&mut s, root);
    assert!(retry.retry);
    assert_eq!(retry.attempt, 3);
    assert_eq!(retry.branch_id, "b3");
    finish(&mut s, &retry);
}
#[test]
fn partial_tool_batch_reports_only_unmatched_starts() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    admit(&mut s, &r, "first", &["a", "b"]).unwrap();
    s.complete_tool(&r, &tool("a")).unwrap();
    drop(s);
    let s = open(root);
    let end = s.last_end().unwrap().unwrap();
    assert_eq!(
        end.outcome,
        Outcome::Interrupted {
            reason: Some(Interruption::ToolStart(vec!["b".into()]))
        }
    );
    assert_eq!(end.totals.tool_entries, 1);
}
#[test]
fn every_append_boundary_recovers_only_missing_close_records() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    admit(&mut s, &r, "first", &["a"]).unwrap();
    s.complete_tool(&r, &tool("a")).unwrap();
    finish(&mut s, &r);
    drop(s);
    let path = root.join("chat.0001.log");
    let bytes = fs::read(&path).unwrap();
    let log = LogFile::open_latest_read_only(root, "chat").unwrap();
    let frames = log.scan_back_to(RecordKind::Seed).unwrap().suffix;
    drop(log);
    assert_eq!(frames.len(), 14);
    for (index, frame) in frames.iter().enumerate() {
        let n = frame.offset.get() as usize + frame.body.len() + format::OVERHEAD;
        fs::write(&path, &bytes).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(n as u64)
            .unwrap();
        let mut view = Store::open_read_only(root, "chat", root).unwrap();
        assert!(view.start_request(None, None, "another", root).is_err());
        let expected = view.last_end().unwrap().unwrap();
        drop(view);
        assert_eq!(fs::read(&path).unwrap(), &bytes[..n]);
        let s = open(root);
        let end = s.last_end().unwrap().unwrap();
        assert!(expected == end);
        assert_eq!(s.sync_count(), usize::from(frame.kind != RecordKind::Head));
        let reason = match index {
            2 => Some(Interruption::SendIntent("first".into())),
            5 => Some(Interruption::ToolStart(vec!["a".into()])),
            8 => Some(Interruption::SendIntent("last".into())),
            _ => None,
        };
        let outcome = if index >= 12 {
            Outcome::Completed {
                summary: "answer".into(),
            }
        } else {
            Outcome::Interrupted { reason }
        };
        assert_eq!(end.outcome, outcome, "{index}");
        assert_eq!(end.totals.tool_entries, usize::from(index >= 6));
        drop(s);
        let s = open(root);
        assert_eq!(s.sync_count(), 0);
        assert!(s.last_end().unwrap().unwrap() == end);
    }
}
