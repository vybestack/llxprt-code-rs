use super::*;

#[test]
fn rotation_carries_exact_sidecar_ends() {
    let root = tempfile::tempdir().unwrap();
    let (dir, mut loaded) = loaded_reserved_session(root.path());
    loaded = append(
        &dir,
        loaded,
        vec![log::Event::Checkpoint {
            branch_id: "b1".into(),
            owner: "owner".into(),
            rounds: vec![indexed_test_round(), indexed_test_round()],
            lease_expiry: 4,
        }],
    )
    .unwrap();
    for _ in 0..2 {
        loaded = append(
            &dir,
            loaded,
            vec![log::Event::Provider {
                branch_id: "b1".into(),
                owner: "owner".into(),
                command: crate::context_gateway::Command::Recover {
                    branch: "b1".into(),
                },
            }],
        )
        .unwrap();
    }
    compact(&dir, &mut loaded).unwrap();
    let mut metadata = loaded.state.clone();
    metadata.branches[0].prompt = "metadata-only change".into();
    metadata.branches[0].digest = crate::limits::prompt_digest("metadata-only change");
    let before_replace = loaded;
    let loaded = replace_materialized(&dir, &metadata).unwrap();

    let branch = loaded.sidecar_frontier.branches[0].branch;
    let digest = expected_round_digest(&dir, branch);
    let round_frontier = &loaded.sidecar_frontier.branches[0].rounds;
    assert_eq!(round_frontier.round_count, 2);
    assert_eq!(round_frontier.index_digest, digest);

    let snapshot_bytes =
        std::fs::read(root.path().join(&loaded.manifest.current.snapshot)).unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(&snapshot_bytes).unwrap();
    let snapshot_frontier = &snapshot["sidecar_frontier"];
    assert_eq!(snapshot_frontier["ledger"]["sequence"], 2);
    assert_eq!(
        snapshot_frontier["ledger"]["end_offset"],
        loaded.sidecar_frontier.ledger.end_offset
    );
    assert_eq!(
        snapshot_frontier["branches"][0]["rounds"]["index_digest"],
        serde_json::to_value(digest).unwrap()
    );

    assert_round_head_digest(root.path(), digest);

    let retained = load_set(
        &dir,
        &loaded.manifest,
        loaded.manifest.previous.as_ref().unwrap(),
        false,
    )
    .unwrap();
    // The retained set still proves the exact frontier it had before replacement.
    let loaded = before_replace;
    assert_eq!(
        retained.sidecar_frontier.ledger,
        loaded.sidecar_frontier.ledger
    );
    assert_eq!(
        retained.sidecar_frontier.branches,
        loaded.sidecar_frontier.branches
    );
}

fn assert_round_head_digest(root: &Path, digest: [u8; 16]) {
    let head_name = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("round-index-") && name.ends_with("-head.json"))
        .unwrap();
    let head: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join(head_name)).unwrap()).unwrap();
    assert_eq!(
        head["frontier"]["index_digest"],
        serde_json::to_value(digest).unwrap()
    );
}

fn expected_round_digest(dir: &openat::Dir, branch: records::RecordHandle) -> [u8; 16] {
    use sha2::{Digest as _, Sha256};

    let mut digest = [0; 16];
    for ordinal in 0..2 {
        let location = log::round_archive::lookup_round(dir, branch, ordinal)
            .unwrap()
            .unwrap();
        let mut bytes = b"llxprt-round-frontier-v1".to_vec();
        bytes.extend_from_slice(&digest);
        bytes.extend_from_slice(&branch.0);
        bytes.extend_from_slice(&ordinal.to_le_bytes());
        bytes.extend_from_slice(&location.handle.0);
        bytes.extend_from_slice(&location.segment.to_le_bytes());
        bytes.extend_from_slice(&location.offset.to_le_bytes());
        bytes.extend_from_slice(&location.frame_len.to_le_bytes());
        bytes.extend_from_slice(&location.digest);
        let full = Sha256::digest(&bytes);
        digest.copy_from_slice(&full[..16]);
    }
    digest
}

#[test]
fn uncommitted_round_sidecar_tail_is_removed_during_recovery() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let event = checkpoint_event(indexed_test_round());
    let sequence = loaded.cursor.seq + 1;
    let (_stored, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none()
    );

    let recovered = load_set(&dir, &loaded.manifest, &loaded.manifest.current, true).unwrap();
    assert!(recovered.state.branches[0].round_count == 0);
    assert!(log::round_archive::read_round_at(
        &dir,
        reference.branch,
        reference.ordinal,
        reference.location,
    )
    .is_err());
}

#[test]
fn read_round_through_accepts_only_verified_unpublished_ordinals() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let round = indexed_test_round();
    let event = checkpoint_event(round.clone());
    let sequence = loaded.cursor.seq + 1;
    let (stored_events, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let frame = log::encode_frame(sequence, loaded.cursor.digest, &stored_events).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none()
    );

    let mut replayed = loaded.state.clone();
    let mut replayed_frontier = loaded.sidecar_frontier.clone();
    let mut segment =
        crate::session::open_regular_at(&dir, &loaded.manifest.current.segment, libc::O_RDONLY, 0)
            .unwrap();
    log::scan(
        &dir,
        &mut segment,
        &mut replayed,
        &mut replayed_frontier,
        loaded.cursor,
        true,
    )
    .unwrap();
    assert_eq!(replayed.branches[0].round_count, 1);

    let before = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .collect::<Vec<_>>();
    for _mode in ["human", "json"] {
        let bytes = log::round_archive::read_round_through(
            &dir,
            reference.branch,
            reference.ordinal,
            replayed.branches[0].round_count as u64,
        )
        .unwrap();
        let rendered_round: RoundRecord = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            serde_json::to_value(rendered_round).unwrap(),
            serde_json::to_value(&round).unwrap()
        );
    }
    let after = std::fs::read_dir(root.path())
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .collect::<Vec<_>>();
    assert_eq!(after, before);
}

#[test]
fn committed_round_reference_recovers_before_head_publication() {
    let root = tempfile::tempdir().unwrap();
    let (dir, loaded) = loaded_reserved_session(root.path());
    let round = indexed_test_round();
    let event = checkpoint_event(round.clone());
    let sequence = loaded.cursor.seq + 1;
    let (stored_events, references) = bind_round_references(
        &dir,
        &loaded.sidecar_frontier,
        sequence,
        loaded.cursor.digest,
        &[event],
    )
    .unwrap();
    let frame = log::encode_frame(sequence, loaded.cursor.digest, &stored_events).unwrap();
    log::append_frame(
        &dir,
        &loaded.manifest.current.segment,
        loaded.cursor.offset,
        &frame,
    )
    .unwrap();
    let reference = &references[0];
    assert!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal)
            .unwrap()
            .is_none(),
        "head must remain unpublished at the simulated crash boundary"
    );

    let mut loaded = loaded;
    catch_up(&dir, &mut loaded).unwrap();
    let recovered_round: RoundRecord = serde_json::from_slice(
        &log::round_archive::read_round_at(
            &dir,
            reference.branch,
            reference.ordinal,
            reference.location,
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        serde_json::to_value(&recovered_round).unwrap(),
        serde_json::to_value(&round).unwrap()
    );
    assert_eq!(
        log::round_archive::lookup_round(&dir, reference.branch, reference.ordinal).unwrap(),
        Some(reference.location),
    );
    assert_eq!(
        log::round_archive::read_round_at(
            &dir,
            reference.branch,
            reference.ordinal,
            reference.location,
        )
        .unwrap(),
        serde_json::to_vec(&round).unwrap(),
    );
}
