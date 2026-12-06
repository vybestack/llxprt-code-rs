use super::*;

fn id(byte: u8) -> [u8; 16] {
    [byte; 16]
}

fn entry(tx: u8, lease: u8, command: Command, _transient_projection: Option<&str>) -> LedgerEntry {
    LedgerEntry {
        transaction_id: TransactionId(id(tx)),
        lease_id: LeaseId(id(lease)),
        branch: "branch-a".into(),
        owner: "owner-a".into(),
        epoch: 7,
        command,
    }
}

#[test]
fn response_staging_execution_replay_omits_transient_projection() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    let intent = crate::context_gateway::SendIntent {
        identity: "turn-1".into(),
        branch: "branch-a".into(),
        owner: "owner-a".into(),
        epoch: 7,
        context_version: 1,
        request_hash: "a".repeat(64),
        contract_hash: "b".repeat(64),
        class: crate::context_gateway::ProviderClass::AtMostOneAttempt,
        kind: crate::context_gateway::TurnKind::Conversation,
        allowance: 4096,
    };
    let sequence = [
        entry(1, 9, Command::Intent(intent), None),
        entry(
            2,
            9,
            Command::Stage {
                identity: "turn-1".into(),
                bytes: b"reply".to_vec(),
            },
            None,
        ),
        entry(
            3,
            9,
            Command::Admit {
                identity: "turn-1".into(),
                executions: vec![],
            },
            None,
        ),
        entry(
            4,
            9,
            Command::Complete {
                identity: "turn-1".into(),
                call: "tool-1".into(),
                ok: true,
                result: "compact".into(),
            },
            Some("approved live evidence"),
        ),
    ];
    for record in &sequence {
        append(&dir, record).unwrap();
    }
    assert!(
        append(&dir, &sequence[3]).is_ok(),
        "last transaction retry is idempotent"
    );
    let mut replayed = Vec::new();
    assert_eq!(
        replay(&dir, |record| {
            replayed.push(record.clone());
            Ok(())
        })
        .unwrap(),
        4
    );
    assert_eq!(
        serde_json::to_vec(&replayed).unwrap(),
        serde_json::to_vec(&sequence).unwrap()
    );
    assert_eq!(replayed[1].lease_id, LeaseId(id(9)));
    assert!(
        !String::from_utf8(serde_json::to_vec(&replayed).unwrap())
            .unwrap()
            .contains("result_live"),
        "the provider ledger must not persist the transient projection"
    );
}

#[test]
fn transaction_ids_are_unique_across_committed_history() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    let first = entry(
        1,
        9,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    let second = entry(
        2,
        9,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    append(&dir, &first).unwrap();
    append(&dir, &second).unwrap();
    assert!(matches!(append(&dir, &first), Err(StoreError::Invalid(_))));
    assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 2);
}

#[test]
fn uncommitted_tail_is_ignored_then_removed_before_next_commit() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    let first = entry(
        1,
        9,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    append(&dir, &first).unwrap();
    let manifest = read_manifest(&dir, 0).unwrap().unwrap();
    let orphan = encode(
        2,
        manifest.digest,
        &entry(
            2,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        ),
    )
    .unwrap();
    let mut file = open_log(&dir, 0, libc::O_RDWR).unwrap();
    file.seek(std::io::SeekFrom::End(0)).unwrap();
    file.write_all(&orphan.bytes[..orphan.bytes.len() / 2])
        .unwrap();
    file.sync_all().unwrap();
    let mut seen = Vec::new();
    assert_eq!(
        replay(&dir, |record| {
            seen.push(record.transaction_id);
            Ok(())
        })
        .unwrap(),
        1
    );
    let next = entry(
        3,
        10,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    append(&dir, &next).unwrap();
    let mut seen = Vec::new();
    assert_eq!(
        replay(&dir, |record| {
            seen.push(record.transaction_id);
            Ok(())
        })
        .unwrap(),
        2
    );
    assert_eq!(seen, vec![first.transaction_id, next.transaction_id]);
}

#[test]
fn manifest_publication_failure_leaves_retryable_uncommitted_tail() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    let first = entry(
        1,
        9,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    let second = entry(
        2,
        9,
        Command::Recover {
            branch: "branch-a".into(),
        },
        None,
    );
    append(&dir, &first).unwrap();
    std::fs::create_dir(root.path().join(".provider-turn-ledger.manifest.tmp")).unwrap();
    assert!(append(&dir, &second).is_err());
    assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 1);
    std::fs::remove_dir(root.path().join(".provider-turn-ledger.manifest.tmp")).unwrap();
    append(&dir, &second).unwrap();
    assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 2);
}

#[test]
fn manifest_cannot_commit_a_partial_frame() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    append(
        &dir,
        &entry(
            1,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        ),
    )
    .unwrap();
    let mut manifest = read_manifest(&dir, 0).unwrap().unwrap();
    manifest.committed_offset -= 1;
    publish_manifest(&dir, &manifest).unwrap();
    assert!(matches!(
        replay(&dir, |_| Ok(())),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn committed_frame_corruption_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    let completed = entry(
        1,
        9,
        Command::Complete {
            identity: "turn".into(),
            call: "tool".into(),
            ok: true,
            result: "compact".into(),
        },
        Some("live"),
    );
    append(&dir, &completed).unwrap();
    let mut file = open_log(&dir, 0, libc::O_RDWR).unwrap();
    file.seek(std::io::SeekFrom::Start(HEADER_LEN as u64))
        .unwrap();
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).unwrap();
    file.seek(std::io::SeekFrom::Start(HEADER_LEN as u64))
        .unwrap();
    file.write_all(&[byte[0] ^ 1]).unwrap();
    file.sync_all().unwrap();
    assert!(matches!(
        replay(&dir, |_| Ok(())),
        Err(StoreError::Corrupt(_))
    ));
}
