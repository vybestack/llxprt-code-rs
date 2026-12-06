use super::*;

fn tool_round(id: &str) -> RoundRecord {
    let mut round = indexed_test_round();
    round.calls.push(ToolCallRecord {
        id: id.into(),
        name: "read_file".into(),
        args: "{}".into(),
        ok: true,
        refused: false,
        result: "payload".repeat(32),
        result_live: String::new(),
    });
    round
}

fn rotated_round_fixture(root: &Path) -> (SessionId, SessionStore, openat::Dir, LoadedStore) {
    let (session, store, dir) = recovery_fixture(root);
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = log::round_archive::with_test_segment_limit(512, || {
        ["old-a", "old-b", "old-c"]
            .into_iter()
            .fold(loaded, |loaded, id| {
                append(&dir, loaded, vec![checkpoint_event(tool_round(id))]).unwrap()
            })
    });
    assert_eq!(
        loaded.sidecar_frontier.branches[0]
            .rounds
            .last_location
            .unwrap()
            .segment,
        2
    );
    compact(&dir, &mut loaded).unwrap();
    (session, store, dir, loaded)
}

fn early_round_segment(store: &SessionStore) -> std::path::PathBuf {
    std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-s00000000.dat")
        })
        .unwrap()
}

fn replace_round_segment(path: &Path, change: impl FnOnce(&mut [u8])) {
    let mut bytes = std::fs::read(path).unwrap();
    change(&mut bytes);
    let replacement = path.with_extension("replacement");
    std::fs::write(&replacement, bytes).unwrap();
    std::fs::rename(replacement, path).unwrap();
}

#[test]
fn rotated_round_archive_missing_early_segment_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    std::fs::remove_file(early_round_segment(&store)).unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "missing early round segment");
}

#[test]
fn rotated_round_archive_changed_early_frame_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    replace_round_segment(&early_round_segment(&store), |bytes| bytes[80] ^= 1);
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "same-length changed round frame");
}

#[test]
fn round_probe_metadata_only_replacement_audits_without_refusing() {
    use log::round_archive::take_payload_reads;

    let root = tempfile::tempdir().unwrap();
    let (session, store, _, _) = rotated_round_fixture(root.path());
    replace_round_segment(&early_round_segment(&store), |_| {});
    let before = artifact_inventory(store.session_dir());
    let syncs = log::recovery_sync_calls();
    take_payload_reads();
    assert_eq!(
        read_transcript(&session, root.path()).unwrap().branches[0].round_count,
        3
    );
    assert_eq!(
        take_payload_reads(),
        [0, 1, 2],
        "read-only open must audit on a changed inode"
    );
    assert!(artifact_inventory(store.session_dir()) == before);

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert_eq!(take_payload_reads(), [0, 1, 2]);
    let after = artifact_inventory(store.session_dir());
    assert_eq!(after.len(), before.len());
    for ((name, before), (after_name, after)) in before.iter().zip(&after) {
        assert_eq!(name, after_name);
        if name.to_string_lossy().ends_with("-head.json") {
            let mut before: serde_json::Value = serde_json::from_slice(before).unwrap();
            let mut after: serde_json::Value = serde_json::from_slice(after).unwrap();
            let before_probe = before.as_object_mut().unwrap().remove("probe").unwrap();
            let after_probe = after.as_object_mut().unwrap().remove("probe").unwrap();
            assert_ne!(before_probe, after_probe);
            assert_eq!(before, after);
        } else {
            assert_eq!(before, after, "{name:?} changed");
        }
    }
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert!(
        take_payload_reads().is_empty(),
        "a refreshed probe must skip the audit"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);
}

#[test]
fn clean_open_only_reads_referenced_round_frames() {
    use log::round_archive::take_payload_reads;

    let root = tempfile::tempdir().unwrap();
    let (session, store, dir, loaded) = rotated_round_fixture(root.path());
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    take_payload_reads();
    let syncs = log::recovery_sync_calls();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 3);
    assert!(
        take_payload_reads().is_empty(),
        "no active references after rotation"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);

    append(&dir, loaded, vec![checkpoint_event(tool_round("new"))]).unwrap();
    take_payload_reads();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 4);
    assert_eq!(
        take_payload_reads(),
        [3],
        "only the active reference should read a round payload"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);

    replace_round_segment(&early_round_segment(&store), |_| {});
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, 4);
    assert_eq!(
        take_payload_reads(),
        [0, 1, 2, 3],
        "warm open must audit on a changed inode"
    );
    assert_eq!(log::recovery_sync_calls() - syncs, 0);
}

fn append_unpublished_checkpoints(dir: &openat::Dir, loaded: &LoadedStore, ids: &[&str]) {
    use log::round_archive::{branch_handle, round_handle, stage_round};

    let mut cursor = loaded.cursor;
    let branch = branch_handle("b1");
    let first = loaded.sidecar_frontier.branches[0].rounds.round_count;
    for (ordinal, id) in (first..).zip(ids) {
        let location = stage_round(
            dir,
            branch,
            ordinal,
            round_handle(branch, ordinal),
            &serde_json::to_vec(&tool_round(id)).unwrap(),
        )
        .unwrap();
        let mut event = checkpoint_event(tool_round(id));
        let log::Event::Checkpoint { rounds, .. } = &mut event else {
            unreachable!()
        };
        rounds.clear();
        let sequence = cursor.seq + 1;
        let event = log::Event::IndexedHistory {
            sequence,
            previous_digest: cursor.digest,
            round_references: vec![log::RoundReference {
                branch_id: "b1".into(),
                branch,
                ordinal,
                location,
            }],
            event: Box::new(event),
        };
        let frame = log::encode_frame(sequence, cursor.digest, &[event]).unwrap();
        log::append_frame(dir, &loaded.manifest.current.segment, cursor.offset, &frame).unwrap();
        cursor.seq = sequence;
        cursor.offset += frame.bytes.len() as u64;
        cursor.digest = frame.digest;
    }
}

fn assert_duplicate_replay_is_read_only(ids: &[&str]) {
    let root = tempfile::tempdir().unwrap();
    let (_, store, dir, loaded) = rotated_round_fixture(root.path());
    append_unpublished_checkpoints(&dir, &loaded, ids);
    let before = artifact_inventory(store.session_dir());
    log::round_archive::take_payload_reads();
    let calls = log::recovery_sync_calls();
    // Inspect the current set directly so a valid retained set cannot mask the replay result.
    let result = load_set(&dir, &loaded.manifest, &loaded.manifest.current, true);
    let duplicate_rejected = match &result {
        Err(StoreError::Corrupt(message)) => message.contains("duplicate tool call id"),
        _ => false,
    };
    assert!(
        duplicate_rejected,
        "expected duplicate rejection, got {:?}",
        result.err()
    );
    assert!(artifact_inventory(store.session_dir()) == before);
    assert_eq!(log::recovery_sync_calls() - calls, 0);
    assert_eq!(
        log::round_archive::take_payload_reads(),
        (3..3 + ids.len() as u64).collect::<Vec<_>>(),
        "duplicate validation must read only the unpublished references"
    );
}

#[test]
fn duplicate_tool_id_from_rotated_prefix_is_rejected_without_old_reads() {
    assert_duplicate_replay_is_read_only(&["old-a"]);
}

#[test]
fn duplicate_tool_id_from_complete_unpublished_references_is_rejected_without_old_reads() {
    assert_duplicate_replay_is_read_only(&["new-a", "new-b", "new-c", "new-a"]);
}

#[test]
fn rotated_round_archive_missing_sealed_page_fails_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let mut loaded = load_state(&dir, &session.id).unwrap();
    let count = records::RoundIndexPage::MAX_ENTRIES + 1;
    for _ in 0..count {
        loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
    }
    compact(&dir, &mut loaded).unwrap();
    let page = std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-p0000000000000000.json")
        })
        .unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    log::round_archive::take_payload_reads();
    assert_eq!(fresh.snapshot().unwrap().branches[0].round_count, count);
    assert!(log::round_archive::take_payload_reads().is_empty());
    std::fs::remove_file(page).unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "missing sealed round page");
}
