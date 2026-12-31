use super::*;
use crate::{session::conversation::user_request, session::StreamRetryRecord};

fn round(s: &mut Store, r: &Request, id: &str) {
    let _permit = s.send_intent(r, intent(r, id)).unwrap();
    admit(s, r, id, &[id]).unwrap();
    s.complete_tool(r, &tool(id)).unwrap();
}
#[test]
fn three_cuts_keep_every_file_and_the_completed_frontier() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let floor = s.digest_size_floor() + 1;
    s.set_digest_size_floor(floor).unwrap();
    let mut r = start(&mut s, root);
    assert_eq!(s.journal_id(), "initial");
    s.start_epoch(&r).unwrap();
    for n in 1..=3 {
        round(&mut s, &r, &format!("tool{n}"));
        let candidate = vec![user_request("hello")];
        let old = r;
        r = s.promote(&old, candidate, SeedCarry::default()).unwrap();
        assert_eq!(s.generation(), n);
        assert_eq!(s.seed_progress(&r), Some((n as usize, 1)));
        assert_eq!(
            fs::read_dir(root).unwrap().count(),
            usize::try_from(n).unwrap() + 2
        );
        assert_eq!(s.history(&r).unwrap().offsets().len(), 1);
        assert!(s.history(&old).is_err());
        assert_eq!(s.rounds(&r).unwrap().len(), n as usize);
        assert!(s
            .promote(&r, vec![user_request("hello")], SeedCarry::default())
            .is_err());
        let cache = s.epoch_cache().unwrap();
        assert_eq!(cache.records()[0].invalidations, 1);
        assert!(cache.records()[0].bytes_reclaimed > 0);
    }
    let journal = s.journal_id().to_owned();
    let _permit = s.send_intent(&r, intent(&r, "last")).unwrap();
    assert!(admit(&mut s, &r, "last", &["tool1"]).is_err());
    admit(&mut s, &r, "last", &[]).unwrap();
    s.finalize(&r, "answer", None).unwrap();
    let cache = s.epoch_cache().unwrap();
    drop(s);
    verify(root, "chat").unwrap();
    let mut s = open(root);
    assert_eq!(s.journal_id(), journal);
    assert_eq!(s.digest_size_floor(), floor);
    assert_eq!(s.epoch_cache().unwrap(), cache);
    let replay = s.start_request(Some(1), Some("b1"), "hello", root).unwrap();
    assert!(replay.replay);
    assert_eq!(s.history(&replay).unwrap().offsets().len(), 2);
    let next = start(&mut s, root);
    finish(&mut s, &next);
    assert_eq!(s.head().totals.tool_entries, 3);
}
#[test]
fn every_promotion_boundary_reopens_and_accepts_a_send() {
    for stage in 1..=4 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut s = open(root);
        let r = start(&mut s, root);
        round(&mut s, &r, "one");
        let result = s.publish_seed(
            &r,
            vec![user_request("hello")],
            SeedCarry::default(),
            |point| {
                if point == stage {
                    Err(StoreError::Stale)
                } else {
                    Ok(())
                }
            },
        );
        assert!(result.is_err());
        drop(s);
        let mut s = open(root);
        assert_eq!(s.generation(), u64::from(stage == 4));
        assert!(fs::read_dir(root).unwrap().count() <= 3);
        let retry = start(&mut s, root);
        assert!(retry.retry);
        finish(&mut s, &retry);
    }
}
#[test]
fn valid_append_to_predecessor_breaks_seed_link() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    round(&mut s, &r, "one");
    s.promote(&r, vec![user_request("hello")], SeedCarry::default())
        .unwrap();
    drop(s);
    let mut old = LogFile::open(root, "chat", 1).unwrap();
    old.append(None, RecordKind::Telemetry, b"{}").unwrap();
    drop(old);
    assert!(verify(root, "chat").is_err());
    assert!(Store::open(root, "chat", root).is_err());
}
fn measure(s: &mut Store, r: &Request, count: u64) {
    let mut send = intent(r, "send");
    send.estimated_input = 12;
    let _permit = s.send_intent(r, send).unwrap();
    let mut result = reply(&[]);
    result.usage.request_tokens = Some(count);
    s.admit_reply(r, "send", &mut result, vec![]).unwrap();
    s.finalize(r, "answer", None).unwrap();
}
#[test]
fn calibration_and_baseline_ignore_abandoned_siblings() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let a = start(&mut s, root);
    measure(&mut s, &a, 10);
    let b = start(&mut s, root);
    measure(&mut s, &b, 20);
    drop(s);
    let mut s = open(root);
    let c = s.start_request(Some(2), None, "fork", root).unwrap();
    assert!(s.last_admitted_call("b2").unwrap().is_none());
    assert_eq!(
        s.last_admitted_call("b1").unwrap().unwrap().input_tokens,
        Some(10)
    );
    let prefix = s.inherited_prefix("b3", "b1").unwrap().unwrap();
    assert_eq!(prefix.requests, 1);
    assert_eq!(
        prefix.array_len,
        serde_json::to_vec(&vec![user_request("hello")])
            .unwrap()
            .len() as u64
    );
    measure(&mut s, &c, 30);
    drop(s);
    let s = open(root);
    let pairs = s.calibration_pairs().unwrap();
    assert_eq!(pairs.len(), 2);
    assert_eq!(pairs[0].observed_input, 10);
    assert_eq!(pairs[1].observed_input, 30);
}
#[test]
fn stream_retry_only_syncs_with_reissue() {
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
            delay_ms: 250,
            events: 3,
        },
    )
    .unwrap();
    assert_eq!(s.sync_count(), 1);
    assert_eq!(s.log.last().unwrap().unwrap().kind, RecordKind::Telemetry);
    let permit = s.send_intent(&r, intent(&r, "second")).unwrap();
    assert_eq!(permit.intent().retry, 1);
    drop(s);
    let s = open(root);
    assert_eq!(
        s.last_end().unwrap().unwrap().outcome,
        Outcome::Interrupted {
            reason: Some(Interruption::SendIntent("second".into()))
        }
    );
}

/// The selected offsets and prefix digest must match a walk that starts with nothing cached.
fn assert_matches_uncached_walk(s: &mut Store, r: &Request) {
    let selected = |s: &Store| {
        let history = s.history(r).unwrap();
        let prefix = history.prefix(0).unwrap();
        let (offsets, encoded_bytes) = history.into_pin();
        (offsets, encoded_bytes, prefix.array_len, prefix.tail_digest)
    };
    let cached = selected(s);
    s.pinned = Default::default();
    assert_eq!(cached, selected(s));
}
fn large_round(s: &mut Store, r: &Request, id: &str) {
    let _permit = s.send_intent(r, intent(r, id)).unwrap();
    admit(s, r, id, &[id]).unwrap();
    let mut call = tool(id);
    // Three of these exceed the frame cache, so rereading older messages costs log reads.
    call.result_live = "x".repeat(100 * 1024);
    s.complete_tool(r, &call).unwrap();
}
#[test]
fn later_history_walks_read_only_the_records_added_since() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    let mut reads = Vec::new();
    for n in 0..8 {
        large_round(&mut s, &r, &format!("tool{n}"));
        let before = s.io().payload_read_bytes;
        s.history(&r).unwrap().prefix(0).unwrap();
        let first = s.io().payload_read_bytes;
        s.history(&r).unwrap().prefix(0).unwrap();
        assert_eq!(s.io().payload_read_bytes, first, "nothing was appended");
        reads.push(first - before);
    }
    // Early rounds fill the frame cache. After that each walk costs one round, not all.
    let one_round = reads[4];
    for later in &reads[5..] {
        assert!(later.abs_diff(one_round) < 1024, "{reads:?}");
    }
    assert_matches_uncached_walk(&mut s, &r);
}
#[test]
fn cached_walks_match_uncached_ones_across_late_system_and_cut() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    // Cache the bare prompt before the system message that must precede it is bound.
    let bare = s.history(&r).unwrap();
    bare.prefix(0).unwrap();
    let prompt = bare.offsets()[0];
    s.bind_root_system(&r, || crate::adapter::system_request("instructions"))
        .unwrap();
    assert_eq!(s.history(&r).unwrap().offsets()[1], prompt);
    assert_matches_uncached_walk(&mut s, &r);
    s.history(&r).unwrap().prefix(0).unwrap();
    round(&mut s, &r, "one");
    assert_matches_uncached_walk(&mut s, &r);
    let r = s
        .promote(&r, vec![user_request("hello")], SeedCarry::default())
        .unwrap();
    assert_eq!(s.history(&r).unwrap().offsets().len(), 1);
    round(&mut s, &r, "two");
    assert_matches_uncached_walk(&mut s, &r);
}

/// A seed read from the log it replaces. `changed` alters one message on its second read.
struct FromLog {
    generation: u64,
    offsets: Vec<Offset>,
    changed: Option<usize>,
    reads: std::cell::RefCell<Vec<usize>>,
}
impl FromLog {
    /// The prompt and the newest round.
    fn newest_round(s: &Store, r: &Request) -> Self {
        let history = s.history(r).unwrap();
        let all = history.offsets();
        let mut offsets = vec![all[0]];
        offsets.extend(&all[all.len() - 2..]);
        Self {
            generation: s.generation(),
            offsets,
            changed: None,
            reads: Default::default(),
        }
    }
}
impl SeedMessages for FromLog {
    fn count(&self) -> usize {
        self.offsets.len()
    }
    fn message(
        &self,
        store: &Store,
        at: usize,
    ) -> Result<std::borrow::Cow<'_, Message>, StoreError> {
        let again = self.reads.borrow().contains(&at);
        self.reads.borrow_mut().push(at);
        if again && self.changed == Some(at) {
            return Ok(std::borrow::Cow::Owned(user_request("changed")));
        }
        store
            .pinned_message(self.generation, self.offsets[at])
            .map(std::borrow::Cow::Owned)
    }
}
fn encoded(s: &Store, offsets: &[Offset]) -> Vec<Vec<u8>> {
    offsets
        .iter()
        .map(|&at| {
            let message = s.pinned_message(s.generation(), at).unwrap();
            message.encode().unwrap()
        })
        .collect()
}
#[test]
fn a_seed_read_from_the_log_continues_with_the_same_messages() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    for id in ["one", "two", "three"] {
        large_round(&mut s, &r, id);
    }
    let seed = FromLog::newest_round(&s, &r);
    let kept = encoded(&s, &seed.offsets);
    let r = s.promote(&r, seed, SeedCarry::default()).unwrap();
    let offsets = s.history(&r).unwrap().offsets().to_vec();
    assert_eq!(encoded(&s, &offsets), kept);
    assert_matches_uncached_walk(&mut s, &r);
    finish(&mut s, &r);
    drop(s);
    verify(root, "chat").unwrap();
    assert_eq!(encoded(&open(root), &offsets), kept);
}
#[test]
fn a_seed_that_changes_while_it_is_written_is_not_published() {
    for changed in 0..3 {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut s = open(root);
        let r = start(&mut s, root);
        for id in ["one", "two", "three"] {
            large_round(&mut s, &r, id);
        }
        let mut seed = FromLog::newest_round(&s, &r);
        seed.changed = Some(changed);
        assert!(matches!(
            s.promote(&r, seed, SeedCarry::default()),
            Err(StoreError::Corrupt)
        ));
        drop(s);
        let mut s = open(root);
        assert_eq!(s.generation(), 0);
        let retry = start(&mut s, root);
        assert!(retry.retry);
        finish(&mut s, &retry);
    }
}

#[test]
fn followups_continue_completed_tip_across_journal_promotion() {
    for promote in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut store = open(root);
        let first = start(&mut store, root);
        finish(&mut store, &first);
        let mut busy = store
            .start_request(None, Some(&first.branch_id), "busy", root)
            .unwrap();
        round(&mut store, &busy, "tool");
        if promote {
            busy = store
                .promote(&busy, vec![user_request("busy")], SeedCarry::default())
                .unwrap();
        }
        finish(&mut store, &busy);
        drop(store);
        let mut tip = busy.branch_id;
        for turn in 3..=4 {
            let mut store = open(root);
            let next = store
                .start_request(None, Some(&tip), &format!("follow {turn}"), root)
                .unwrap();
            assert_eq!(next.turn, turn);
            finish(&mut store, &next);
            tip = next.branch_id;
        }
    }
}

#[test]
fn nudge_boundary_version_and_pairing_are_enforced_before_append() {
    for version in [19, 20] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut s = Store::open_version(root, "chat", root, version).unwrap();
        let r = start(&mut s, root);
        let input = [nudge::Input {
            id: "n".into(),
            nudge: "steer".into(),
        }];
        let messages = [input[0].message()];
        assert!(s.record_inputs(&r, &input, Some(&messages)).is_err());
        s.send_intent(&r, intent(&r, "first")).unwrap().consume();
        admit(&mut s, &r, "first", &["a", "b"]).unwrap();
        s.complete_tool(&r, &tool("a")).unwrap();
        assert!(s.record_inputs(&r, &input, Some(&messages)).is_err());
        s.complete_tool(&r, &tool("b")).unwrap();
        let log = root.join("chat.0001.log");
        let before = fs::read(&log).unwrap();
        assert!(s
            .record_inputs(&r, &input, Some(&[user_request("not the nudge")]))
            .is_err());
        if version == 19 {
            assert!(s.record_inputs(&r, &input, Some(&messages)).is_err());
            assert!(s.record_inputs(&r, &input, None).is_err());
        }
        assert_eq!(before, fs::read(&log).unwrap());
        if version == 20 {
            s.record_inputs(&r, &input, Some(&messages)).unwrap();
            let before = fs::read(&log).unwrap();
            assert!(s.record_inputs(&r, &input, Some(&messages)).is_err());
            assert_eq!(before, fs::read(&log).unwrap());
        }
    }
}
#[test]
fn nudge_compression_replay_and_crash_recovery() {
    use nudge::Status;
    for status in [Status::Unsent, Status::Unknown, Status::Sent] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut s = Store::open_version(root, "chat", root, 20).unwrap();
        let r = start(&mut s, root);
        s.start_epoch(&r).unwrap();
        round(&mut s, &r, "a");
        let input = [nudge::Input {
            id: "n".into(),
            nudge: "steer".into(),
        }];
        let m = input[0].message();
        s.record_inputs(&r, &input, Some(std::slice::from_ref(&m)))
            .unwrap();
        let r = s
            .promote(&r, vec![user_request("hello"), m], SeedCarry::default())
            .unwrap();
        assert_eq!(s.version(), 20);
        assert!(s.record_inputs(&r, &input, None).is_err());
        if status != Status::Unsent {
            let send = s.send_intent(&r, intent(&r, "next")).unwrap().consume();
            assert_eq!(send.nudge_ids, ["n"]);
        }
        if status == Status::Sent {
            admit(&mut s, &r, "next", &[]).unwrap();
            s.finalize(&r, "answer", None).unwrap();
        }
        drop(s);
        verify(root, "chat").unwrap();
        let mut s = open(root);
        let deliveries = s.latest_nudges().unwrap();
        assert_eq!(deliveries.len(), 1);
        assert_eq!(deliveries[0].input.nudge, "steer");
        assert_eq!(deliveries[0].status, status);
        assert_eq!(deliveries[0].intent.is_some(), status != Status::Unsent);
        if status == Status::Sent {
            let replay = s.start_request(Some(1), None, "hello", root).unwrap();
            assert!(replay.replay);
            assert_eq!(s.sync_count(), 0);
        }
        let next = start(&mut s, root);
        let copies = s
            .history(&next)
            .unwrap()
            .cursor()
            .filter(|m| m.as_ref().unwrap().kind == nudge::MARKER)
            .count();
        assert_eq!(copies, usize::from(status == Status::Sent));
    }
}

#[test]
fn nudge_inspection_before_reserving_crash_admitted_answer() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = Store::open_version(root, "chat", root, 20).unwrap();
    let r = start(&mut s, root);
    s.send_intent(&r, intent(&r, "done")).unwrap().consume();
    let mut answer = reply(&[]);
    answer.finish_reason = Some(serdes_ai::core::messages::FinishReason::Stop);
    s.admit_reply(&r, "done", &mut answer, vec![]).unwrap();
    s.record_inputs(
        &r,
        &[nudge::Input {
            id: "n".into(),
            nudge: "late".into(),
        }],
        None,
    )
    .unwrap();
    drop(s);
    let s = open(root);
    let deliveries = s.latest_nudges().unwrap();
    assert_eq!(deliveries[0].status, nudge::Status::TooLate);
    assert_eq!(s.sync_count(), 0);
}
