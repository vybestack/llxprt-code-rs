use super::{records::*, *};
use crate::{
    context_gateway::{ExecutionIntent, ProviderClass, TurnKind},
    session::conversation::{LlmResult, ToolCall},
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
        nudge_ids: Vec::new(),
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
        estimated_input: 0,
        retry: 0,
        prefix: None,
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
    let mut result = reply(ids);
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
    s.admit_reply(r, id, &mut result, calls)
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
    let call = tool("a");
    let admission = admission_for(&s, &call.result_live);
    s.complete_admitted_tool(&r, &call, Some(admission))
        .unwrap();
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
            5 | 6 => Some(Interruption::ToolStart(vec!["a".into()])),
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
        assert_eq!(end.totals.tool_entries, usize::from(index >= 7));
        if frame.kind == RecordKind::ToolResult {
            assert_eq!(end.totals.result_bytes, 0);
            assert!(s.recovery(&r).unwrap().rounds.is_empty());
            assert_eq!(s.context().checkpoint.spine_len, 0);
            assert!(s.context().evidence_tip.is_none());
        }
        drop(s);
        let s = open(root);
        assert_eq!(s.sync_count(), 0);
        assert!(s.last_end().unwrap().unwrap() == end);
    }
}

#[test]
fn fork_replay_and_forward_cursor_follow_only_the_selected_chain() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let first = start(&mut s, root);
    finish(&mut s, &first);
    let old = s.start_request(None, None, "old", root).unwrap();
    finish(&mut s, &old);
    let third = s.start_request(None, None, "third", root).unwrap();
    finish(&mut s, &third);
    let fork = s.start_request(Some(2), None, "new", root).unwrap();
    assert_eq!(fork.attempt, 2);
    let history = s.history(&fork).unwrap();
    assert_eq!(history.offsets().len(), 3);
    assert!(history.offsets().windows(2).all(|pair| pair[0] < pair[1]));
    for &offset in history.offsets() {
        assert!(!(old.start..fork.start).contains(&offset));
    }
    let messages = history.cursor().collect::<Result<Vec<_>, _>>().unwrap();
    assert_eq!(messages.len(), 3);
    assert!(String::from_utf8(messages[2].encode().unwrap())
        .unwrap()
        .contains("new"));
    finish(&mut s, &fork);
    let selected = s
        .start_request(Some(2), Some(&third.branch_id), "old", root)
        .unwrap();
    assert!(selected.replay);
    assert_eq!(selected.start, old.start);
    assert_eq!(s.history(&selected).unwrap().offsets().len(), 4);
    let fresh = s.start_request(Some(2), None, "old", root).unwrap();
    assert!(!fresh.replay);
    assert_eq!(fresh.attempt, 3);
}

#[test]
fn abandoned_bodies_are_skipped_but_verify_reports_damage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let first = start(&mut s, root);
    finish(&mut s, &first);
    let old = s.start_request(None, None, "gone", root).unwrap();
    finish(&mut s, &old);
    let fork = s.start_request(Some(2), None, "kept", root).unwrap();
    finish(&mut s, &fork);
    drop(s);
    let path = root.join("chat.0001.log");
    let mut bytes = fs::read(&path).unwrap();
    let mut pos = old.start.get() as usize;
    while pos < fork.start.get() as usize {
        let size = u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
        bytes[pos + format::RECORD_HEADER_SIZE] ^= 1;
        pos += size + format::OVERHEAD;
    }
    fs::write(path, bytes).unwrap();
    let mut s = open(root);
    let next = s.start_request(None, None, "next", root).unwrap();
    assert_eq!(next.turn, 3);
    let messages = s
        .history(&next)
        .unwrap()
        .cursor()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(messages.len(), 5);
    finish(&mut s, &next);
    drop(s);
    let Err(LogError::At { offset, source, .. }) = verify(root, "chat") else {
        panic!("expected damage");
    };
    assert_eq!(offset, old.start.get());
    assert!(matches!(*source, LogError::Authentication));
}

#[test]
fn repeated_cursors_stream_the_live_projection_and_reauthenticate_each_message() {
    use std::os::unix::fs::FileExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "first")).unwrap();
    admit(&mut s, &r, "first", &["a"]).unwrap();
    s.complete_tool(&r, &tool("a")).unwrap();
    let history = s.history(&r).unwrap();
    let mut cursor = history.cursor();
    let output = cursor.nth(2).unwrap().unwrap();
    assert!(String::from_utf8(output.encode().unwrap())
        .unwrap()
        .contains("sanitized output"));
    assert!(cursor.next().is_none());
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("chat.0001.log"))
        .unwrap();
    let pos = history.offsets()[1].get() + format::RECORD_HEADER_SIZE as u64;
    let mut byte = [0];
    file.read_exact_at(&mut byte, pos).unwrap();
    file.write_all_at(&[byte[0] ^ 1], pos).unwrap();
    let mut cursor = history.cursor();
    assert!(cursor.next().unwrap().is_ok());
    assert!(matches!(
        cursor.next(),
        Some(Err(StoreError::File(LogError::Authentication)))
    ));
    assert!(cursor.next().is_none());
}

#[test]
fn opaque_json_must_fit_the_recovery_decoder_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let deep = (0..140).fold(serde_json::Value::Null, |v, _| {
        serde_json::Value::Array(vec![v])
    });
    assert!(s.configure([0; 32], Some(Policy(deep.clone()))).is_err());
    let r = start(&mut s, root);
    let before = s.log.end;
    assert!(s.fail(&r, "error", Some(Telemetry(deep))).is_err());
    assert_eq!(s.log.end, before);
    assert_eq!(s.sync_count(), 0);
    s.fail(&r, "error", None).unwrap();
}

#[test]
fn pending_settings_survive_a_second_crash_during_interruption_repair() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let value = serde_json::json!({"floor":120});
    s.configure([7; 32], Some(Policy(value.clone()))).unwrap();
    let r = start(&mut s, root);
    let frame = s.log.read_at(r.start).unwrap();
    assert_eq!(TurnStart::decode(&frame).unwrap().settings_digest, [7; 32]);
    assert_eq!(s.sync_count(), 0);
    drop(s);
    let s = open(root);
    let head = s.log.last().unwrap().unwrap();
    assert_eq!(head.kind, RecordKind::Head);
    drop(s);
    let path = root.join("chat.0001.log");
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_len(head.offset.get())
        .unwrap();
    let s = open(root);
    assert_eq!(s.head().policy.0, value);
    assert_eq!(s.head().turn_count, 1);
    assert_eq!(s.log.last().unwrap().unwrap().body, head.body);
    assert_eq!(
        s.last_end().unwrap().unwrap().outcome,
        Outcome::Interrupted { reason: None }
    );
}

#[test]
fn invalid_turn_branch_prompt_and_workspace_do_not_append() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    finish(&mut s, &r);
    let failed = start(&mut s, root);
    s.fail(&failed, "oops", None).unwrap();
    let before = s.log.end;
    for n in [0, 3] {
        assert!(s.start_request(Some(n), None, "p", root).is_err());
    }
    for label in ["b2", "b99"] {
        assert!(s.start_request(None, Some(label), "p", root).is_err());
    }
    let large = "a".repeat(crate::session::MAX_PROMPT_BYTES + 1);
    assert!(s.start_request(None, None, &large, root).is_err());
    assert!(s.start_request(None, None, "p", other.path()).is_err());
    assert_eq!(s.log.end, before);
    drop(s);
    assert!(Store::open(root, "chat", other.path()).is_err());
}
mod continuation;
mod policy;
mod reply_memory;
mod views;

#[test]
fn invalid_replies_leave_the_send_and_log_unchanged() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut store = open(root);
    let request = start(&mut store, root);
    let mut send = intent(&request, "current");
    send.allowance = 1024 * 1024;
    store.send_intent(&request, send).unwrap().consume();
    let path = root.join("chat.0001.log");
    let before = fs::read(&path).unwrap();
    let long = "x".repeat(crate::limits::MAX_TOOL_CALL_ID_BYTES + 1);
    for ids in [vec!["id", "id"], vec![""], vec![&long]] {
        assert!(matches!(
            admit(&mut store, &request, "current", &ids),
            Err(StoreError::Invalid("execution intent"))
        ));
    }
    assert!(admit(&mut store, &request, "other", &[]).is_err());
    assert!(store.finalize(&request, "answer", None).is_err());
    assert_eq!(before, fs::read(path).unwrap());
    admit(&mut store, &request, "current", &["id"]).unwrap();
    assert!(store.complete_tool(&request, &tool("other")).is_err());
    store.complete_tool(&request, &tool("id")).unwrap();
    finish(&mut store, &request);
}

fn admission_for(s: &Store, text: &str) -> Admission {
    let context = s.context();
    let mut checkpoint = context.checkpoint.clone();
    let start = checkpoint.spine_len;
    checkpoint.spine_len += text.len() as u64;
    checkpoint.revision += 1;
    checkpoint.applied += 1;
    Admission {
        previous: context.evidence_tip,
        checkpoint,
        events: vec![],
        start,
        handle: crate::context_store::spine::SpineFrame::canonical_handle(start, text.as_bytes()),
        dropped: None,
    }
}

#[test]
fn tool_output_is_stored_once_and_replays_both_projections() {
    use serdes_ai::core::ModelRequestPart::ToolReturn;
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    let r = start(&mut s, dir.path());
    s.send_intent(&r, intent(&r, "first")).unwrap().consume();
    admit(&mut s, &r, "first", &["a", "b"]).unwrap();
    let mut a = tool("a");
    a.result_live = "verbatim-output-雪".repeat(400);
    a.result.clone_from(&a.result_live);
    let mut b = tool("b");
    b.ok = false;
    for call in [&a, &b] {
        let admission = admission_for(&s, &call.result_live);
        s.complete_admitted_tool(&r, call, Some(admission)).unwrap();
    }
    let history = s.history(&r).unwrap();
    assert_eq!(history.offsets().len(), 4);
    for (i, call) in [&a, &b].into_iter().enumerate() {
        let message = history.cursor().nth(i + 2).unwrap().unwrap();
        let [ToolReturn(part)] = message.parts.as_slice() else {
            panic!("missing return")
        };
        assert_eq!(part.content.as_text(), Some(call.result_live.as_str()));
        let frame = s.log.read_at(history.offsets()[i + 2]).unwrap();
        let result = s.log.read_at(frame.back.unwrap()).unwrap();
        assert_eq!(result.kind, RecordKind::ToolResult);
        let body = std::str::from_utf8(&result.body).unwrap();
        assert!(!body.contains(&call.result_live));
        let fields: serde_json::Value = serde_json::from_str(body).unwrap();
        assert!(fields.get("live").is_none());
        if i == 0 {
            assert!(fields.get("compact").is_none());
        } else {
            assert_eq!(fields["compact"], call.result);
        }
    }
    drop(s);
    let s = open(dir.path());
    let view = s.recovery(&r).unwrap();
    let calls = &view.rounds[0].calls;
    assert_eq!(calls[0].result, a.result);
    assert_eq!(calls[1].result, b.result);
    assert!(calls.iter().all(|c| c.result_live.is_empty()));
    let totals = &s.head().totals;
    assert_eq!(totals.tool_entries, 2);
    assert_eq!(totals.result_bytes, a.result.len() + b.result.len());
    let evidence = a.result_live + &b.result_live;
    let page = s
        .context_page(0..evidence.len() as u64, evidence.len())
        .unwrap();
    assert_eq!(page.bytes, evidence.as_bytes());
}
