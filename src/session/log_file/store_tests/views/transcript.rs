use super::*;
use crate::session::log_file::TranscriptSelection::{All, Branch, Selected};
use std::{os::unix::fs::FileExt, path::PathBuf, time::SystemTime};

fn inventory(root: &Path) -> Vec<(PathBuf, u64, SystemTime)> {
    let mut files: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            let meta = entry.metadata().unwrap();
            (entry.path(), meta.len(), meta.modified().unwrap())
        })
        .collect();
    files.sort();
    files
}
fn labels(view: &TranscriptView) -> Vec<&str> {
    view.branches
        .iter()
        .map(|branch| branch.branch_id.as_str())
        .collect()
}

#[test]
fn only_the_physical_listing_and_explicit_sibling_read_a_damaged_attempt() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let parent = start(&mut s, root);
    finish(&mut s, &parent);
    let old = start(&mut s, root);
    send(&mut s, &old, "discarded", &mut reply(&[]));
    let message = s.log.last().unwrap().unwrap();
    let damaged = message.back.unwrap().get() + format::RECORD_HEADER_SIZE as u64;
    s.finalize(&old, "answer", None).unwrap();
    let fork = s.start_request(Some(2), None, "replacement", root).unwrap();
    finish(&mut s, &fork);
    drop(s);
    let s = read(root);
    assert_eq!(labels(&s.transcript(All).unwrap()), ["b1", "b2", "b3"]);
    let old_view = s.transcript(Branch("b2")).unwrap();
    assert_eq!(labels(&old_view), ["b2"]);
    assert_eq!(old_view.branches[0].parent_branch.as_deref(), Some("b1"));
    assert!(s.transcript(Branch("b77")).is_err());
    drop(s);
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("chat.0001.log"))
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, damaged).unwrap();
    file.write_all_at(&[byte[0] ^ 1], damaged).unwrap();
    drop(file);
    let s = read(root);
    let view = s.transcript(Selected).unwrap();
    assert_eq!(labels(&view), ["b1", "b3"]);
    let branch = &view.branches[1];
    assert_eq!((branch.parent_turn, branch.parent_attempt), (1, 1));
    assert_eq!((branch.turn, branch.attempt), (2, 2));
    assert!(!branch.retry);
    assert_eq!(branch.summary, "answer");
    assert_eq!(branch.prompt, "replacement");
    assert_eq!(branch.rounds[0].assistant, "answer");
    assert_eq!(branch.lifecycle, TranscriptLifecycle::Completed);
    assert_eq!(s.inspect().unwrap().len(), 2);
    assert_eq!(s.rounds(&fork).unwrap().len(), 1);
    assert_eq!(s.read_round("b3", 0).unwrap().assistant, "answer");
    for mode in [All, Branch("b2")] {
        assert!(matches!(
            s.transcript(mode),
            Err(StoreError::File(LogError::Authentication))
        ));
    }
}

#[test]
fn transcript_distinguishes_retries_from_forks_and_omits_private_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let first = start(&mut s, root);
    s.fail(&first, "transport error", None).unwrap();
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "lost")).unwrap();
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
    send(&mut s, &r, "ok", &mut reasoning(&["a"]));
    s.complete_tool(&r, &tool("a")).unwrap();
    finish(&mut s, &r);
    drop(s);
    let s = read(root);
    let view = s.transcript(All).unwrap();
    let failed = &view.branches[0];
    assert_eq!(failed.error, "transport error");
    assert_eq!(failed.lifecycle, TranscriptLifecycle::Failed);
    let branch = &view.branches[1];
    assert!(branch.retry);
    assert_eq!(branch.stream_retries[0].events, 3);
    assert_eq!(branch.telemetry.as_ref().unwrap()["ms"], 20);
    assert_eq!(branch.round_count, 2);
    assert_eq!(branch.rounds[0].thinking, "readable");
    assert!(branch.rounds[0].continuation.is_none());
    assert!(branch.rounds[0].calls[0].result_live.is_empty());
    assert_eq!(branch.rounds[0].calls[0].result, "stub");
    assert_eq!(s.inspect().unwrap()[0].status, Status::Rejected);
}

#[test]
fn previous_reads_the_locked_predecessor_and_never_falls_back_to_current() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    assert!(s.previous_transcript(Selected).is_err());
    let parent = start(&mut s, root);
    finish(&mut s, &parent);
    let r = start(&mut s, root);
    let _permit = s.send_intent(&r, intent(&r, "lost")).unwrap();
    s.record_stream_retry(
        &r,
        StreamRetryRecord {
            round: 1,
            retry: 1,
            delay_ms: 500,
            events: 4,
        },
    )
    .unwrap();
    send(&mut s, &r, "call", &mut reply(&["a"]));
    s.complete_tool(&r, &tool("a")).unwrap();
    let next = s
        .promote(
            &r,
            vec![crate::session::conversation::user_request("short")],
            SeedCarry::default(),
        )
        .unwrap();
    finish(&mut s, &next);
    drop(s);
    let before = inventory(root);
    let s = read(root);
    let now = s.transcript(Selected).unwrap();
    assert_eq!(labels(&now), ["b2"]);
    assert_eq!(now.generation, 1);
    assert_eq!(now.branches[0].round_count, 2);
    assert_eq!(now.branches[0].stream_retries[0].events, 4);
    let old = s.previous_transcript(Selected).unwrap();
    assert_eq!(labels(&old), ["b1", "b2"]);
    assert_eq!(old.generation, 0);
    assert_eq!(old.journal_id, "initial");
    assert_eq!(old.session_id, "chat");
    assert_eq!(old.branches[1].round_count, 1);
    assert_eq!(old.branches[1].lifecycle, TranscriptLifecycle::Pending);
    assert!(old.branches[1].cancellation.is_none());
    assert_eq!(old.branches[1].rounds[0].calls[0].id, "a");
    drop(s);
    assert_eq!(inventory(root), before);
}

#[test]
fn busy_then_all_read_views_leave_a_crash_suffix_and_key_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let r = start(&mut s, root);
    send(&mut s, &r, "call", &mut reply(&["a"]));
    assert!(matches!(
        Store::open_read_only(root, "chat", root),
        Err(StoreError::Busy)
    ));
    drop(s);
    let before = inventory(root);
    let s = read(root);
    assert!(s.current_request().unwrap().is_some());
    assert_eq!(s.rounds(&r).unwrap().len(), 1);
    assert!(s.read_round("b1", 0).unwrap().calls.is_empty());
    assert!(s.in_flight().unwrap().is_some());
    assert_eq!(s.inspect().unwrap().len(), 1);
    assert!(s.recovery(&r).unwrap().rounds.is_empty());
    for mode in [Selected, All, Branch("b1")] {
        let view = s.transcript(mode).unwrap();
        let branch = &view.branches[0];
        assert_eq!(branch.lifecycle, TranscriptLifecycle::Interrupted);
        assert_eq!(branch.cancellation.as_ref().unwrap().tools[0].id, "a");
    }
    assert_eq!(s.sync_count(), 0);
    drop(s);
    assert_eq!(inventory(root), before);
}

#[test]
fn journal_transcript_finds_a_journal_several_generations_back() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut s = open(root);
    let mut journals = Vec::new();
    journals.push(s.journal_id().to_owned());
    let r = start(&mut s, root);
    finish(&mut s, &r);
    for _ in 0..3 {
        let mut next = start(&mut s, root);
        send(&mut s, &next, "call", &mut reply(&["a"]));
        s.complete_tool(&next, &tool("a")).unwrap();
        next = s
            .promote(
                &next,
                vec![crate::session::conversation::user_request("short")],
                SeedCarry::default(),
            )
            .unwrap();
        journals.push(s.journal_id().to_owned());
        finish(&mut s, &next);
    }
    assert_eq!(s.generation(), 3);
    drop(s);
    let s = read(root);
    assert_eq!(
        s.journal_transcript(&journals[0], All).unwrap().journal_id,
        "initial"
    );
    let oldest = s.journal_transcript(&journals[0], All).unwrap();
    assert_eq!(oldest.generation, 0);
    assert_eq!(labels(&oldest), ["b1", "b2"]);
    let middle = s.journal_transcript(&journals[1], Selected).unwrap();
    assert_eq!(middle.generation, 1);
    assert_eq!(middle.journal_id, journals[1]);
    let current = s.journal_transcript(&journals[3], Selected).unwrap();
    assert_eq!(current.generation, 3);
    assert!(matches!(
        s.journal_transcript("missing", Selected),
        Err(StoreError::Invalid("journal not retained"))
    ));
    drop(s);
    verify(root, "chat").unwrap();
}

#[test]
fn an_unknown_journal_in_a_single_generation_is_not_retained() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(dir.path());
    let r = start(&mut s, dir.path());
    finish(&mut s, &r);
    assert!(matches!(
        s.journal_transcript("missing", Selected),
        Err(StoreError::Invalid("journal not retained"))
    ));
}
