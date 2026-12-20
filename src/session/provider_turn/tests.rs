use super::*;
use gateway::{ProviderClass, TurnKind};
fn fixture() -> (tempfile::TempDir, SessionStore, ReservedRequest) {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    (root, store, reserved)
}
fn intent(r: &ReservedRequest, kind: TurnKind) -> SendIntent {
    SendIntent {
        identity: "stable".into(),
        branch: r.branch_id.clone(),
        owner: r.owner.clone(),
        epoch: 1,
        context_version: 1,
        request_hash: gateway::digest(b"request"),
        contract_hash: gateway::digest(b"contract"),
        class: ProviderClass::AtMostOneAttempt,
        kind,
        allowance: 4096,
    }
}
fn reopen(root: &tempfile::TempDir, store: &SessionStore) -> SessionStore {
    SessionStore::load_at(
        &SessionId::parse(&store.snapshot().unwrap().session_id).unwrap(),
        root.path(),
    )
    .unwrap()
}
fn reclaim(root: &tempfile::TempDir, store: &SessionStore) -> (SessionStore, ReservedRequest) {
    let other = reopen(root, store);
    let mut snapshot = other.snapshot().unwrap();
    snapshot.branches[0].reserved_at = 1;
    snapshot.branches[0].lease_expiry = 2;
    other.replace_snapshot(&snapshot).unwrap();
    let reserved = other.start_request(None, None, "P", root.path()).unwrap();
    (other, reserved)
}
fn call(id: &str) -> ExecutionIntent {
    ExecutionIntent {
        id: id.into(),
        tool: "write_file".into(),
        args: "{}".into(),
        read_only: false,
        completion: None,
    }
}
#[test]
fn unresolved_send_and_pending_stage_never_authorize_reissue() {
    for stage in [false, true] {
        let (root, store, reserved) = fixture();
        let permit = store
            .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
            .unwrap();
        let id = permit.intent().identity.clone();
        if stage {
            store
                .provider_command(
                    &reserved,
                    Command::Stage {
                        identity: id.clone(),
                        bytes: b"reply".to_vec(),
                    },
                )
                .unwrap();
        }
        let (fresh, new) = reclaim(&root, &store);
        assert_ne!(reserved.owner, new.owner);
        assert!(matches!(
            store.admit_send(&reserved, permit),
            Err(StoreError::Stale)
        ));
        assert!(fresh
            .recover_provider_turns(&new)
            .err()
            .unwrap()
            .to_string()
            .contains("indeterminate"));
        let mut records = reopen(&root, &fresh).committed_provider_turns().unwrap();
        let record = records.remove(0);
        assert_eq!(record.intent.identity, id);
        assert_eq!(record.status, Status::Indeterminate);
        assert!(record.response.is_none());
        assert!(record.executions.is_empty());
        assert!(fresh.recover_provider_turns(&new).is_err());
    }
}
#[test]
fn admission_and_tool_prefix_survive_without_repeating_effects() {
    let (root, store, reserved) = fixture();
    let id = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap()
        .consume()
        .identity;
    store
        .admit_provider_response(
            &reserved,
            &id,
            b"reply".to_vec(),
            vec![call("a"), call("b")],
        )
        .unwrap();
    store
        .provider_command(
            &reserved,
            Command::Complete {
                identity: id.clone(),
                call: "a".into(),
                ok: true,
                result: "kept".into(),
            },
        )
        .unwrap();
    let (fresh, new) = reclaim(&root, &store);
    let recovered = fresh.recover_provider_turns(&new).unwrap();
    assert_eq!(recovered.rounds.len(), 1);
    assert_eq!(recovered.rounds[0].calls[0].result, "kept");
    assert!(recovered.rounds[0].calls[0].ok);
    assert!(!recovered.rounds[0].calls[1].ok);
    assert!(recovered.rounds[0].calls[1]
        .result
        .contains("indeterminate"));
    let turns = reopen(&root, &fresh).committed_provider_turns().unwrap();
    assert_eq!(
        turns[0].executions[0].completion,
        Some((true, "kept".into()))
    );
    assert!(turns[0].executions[1].completion.is_some());
    assert!(store
        .provider_command(
            &reserved,
            Command::Complete {
                identity: id,
                call: "b".into(),
                ok: true,
                result: "late".into()
            }
        )
        .is_err());
}
#[test]
fn late_reply_suppressed_under_strictly_newer_epoch() {
    let (root, store, reserved) = fixture();
    let id = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap()
        .consume()
        .identity;
    let epoch = store.snapshot().unwrap().provider_epoch;
    let (fresh, new) = reclaim(&root, &store);
    assert!(fresh.snapshot().unwrap().provider_epoch > epoch);
    assert!(store
        .admit_provider_response(&reserved, &id, b"late".to_vec(), vec![call("bad")])
        .is_err());
    let record = fresh.committed_provider_turns().unwrap().remove(0);
    assert!(record.response.is_none());
    assert!(record.executions.is_empty());
    assert!(
        fresh
            .provider_intent(&new, intent(&new, TurnKind::Conversation))
            .unwrap()
            .intent()
            .epoch
            > epoch
    );
}
#[test]
fn identity_bounds_and_cross_branch_commands_fail_closed() {
    let (_root, store, reserved) = fixture();
    let mut send = intent(&reserved, TurnKind::Management);
    send.allowance = 2;
    let id = store
        .provider_intent(&reserved, send.clone())
        .unwrap()
        .consume()
        .identity;
    assert!(store.provider_intent(&reserved, send).is_err());
    assert!(store
        .provider_command(
            &reserved,
            Command::Stage {
                identity: id.clone(),
                bytes: vec![0; 3]
            }
        )
        .is_err());
    assert_eq!(
        store.committed_provider_turns().unwrap()[0].status,
        Status::Intent
    );
    assert!(store
        .provider_command(
            &reserved,
            Command::Recover {
                branch: "other".into()
            }
        )
        .is_err());
    store
        .provider_command(
            &reserved,
            Command::Stage {
                identity: id.clone(),
                bytes: vec![0; 2],
            },
        )
        .unwrap();
    assert!(store
        .provider_command(
            &reserved,
            Command::Admit {
                identity: id,
                executions: vec![call("a"), call("a")]
            }
        )
        .is_err());
    assert_eq!(
        store.committed_provider_turns().unwrap()[0].status,
        Status::Pending
    );
}

#[test]
fn cached_turns_follow_appends_from_another_handle() {
    let (root, store, reserved) = fixture();
    let permit = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap();
    let id = permit.intent().identity.clone();
    // The first handle has now cached one record; a second handle on the same
    // session appends to the ledger behind its back.
    let (other, new) = reclaim(&root, &store);
    let second = other
        .provider_intent(&new, intent(&new, TurnKind::Conversation))
        .unwrap();
    let seen = store.committed_provider_turns().unwrap();
    assert_eq!(seen.len(), 2, "the cache reads frames appended elsewhere");
    assert_eq!(seen[0].intent.identity, id);
    assert_eq!(seen[1].intent.identity, second.intent().identity);
    assert_eq!(
        seen.iter()
            .map(|r| r.intent.identity.clone())
            .collect::<Vec<_>>(),
        reopen(&root, &store)
            .committed_provider_turns()
            .unwrap()
            .iter()
            .map(|r| r.intent.identity.clone())
            .collect::<Vec<_>>(),
        "incremental and full replay agree"
    );
    // Conversation identities keep counting committed turns across handles.
    assert!(second.intent().identity.ends_with(":2"));
}

#[test]
fn a_rejected_command_does_not_change_cached_turns() {
    let (_root, store, reserved) = fixture();
    let permit = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap();
    let id = permit.intent().identity.clone();
    let oversized = Command::Stage {
        identity: id.clone(),
        bytes: vec![0; 4097],
    };
    assert!(store.provider_command(&reserved, oversized).is_err());
    let unknown = Command::Reject {
        identity: "never-sent".into(),
    };
    assert!(store.provider_command(&reserved, unknown).is_err());
    let turns = store.committed_provider_turns().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, Status::Intent);
    assert!(turns[0].response.is_none());
}

#[test]
fn ledger_damage_after_caching_fails_closed() {
    let (root, store, reserved) = fixture();
    let permit = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap();
    store
        .provider_command(
            &reserved,
            Command::Stage {
                identity: permit.intent().identity.clone(),
                bytes: b"reply".to_vec(),
            },
        )
        .unwrap();
    let session_dir = store.session_dir.clone();
    let log = session_dir.join("provider-turn-ledger.log");
    let mut bytes = std::fs::read(&log).unwrap();
    // Truncating the committed tail while the manifest still names it.
    bytes.truncate(bytes.len() - 1);
    std::fs::write(&log, &bytes).unwrap();
    assert!(matches!(
        store.committed_provider_turns(),
        Err(StoreError::Corrupt(_))
    ));
    drop(root);
}

#[test]
fn fully_warmed_ledger_refuses_truncation_without_manifest_change() {
    for damage in ["truncate", "delete", "replace"] {
        let (root, store, reserved) = fixture();
        let permit = store
            .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
            .unwrap();
        store
            .provider_command(
                &reserved,
                Command::Stage {
                    identity: permit.intent().identity.clone(),
                    bytes: b"reply".to_vec(),
                },
            )
            .unwrap();
        assert_eq!(store.committed_provider_turns().unwrap().len(), 1);
        let log = store.session_dir.join("provider-turn-ledger.log");
        match damage {
            "truncate" => {
                let mut bytes = std::fs::read(&log).unwrap();
                bytes.truncate(bytes.len() - 1);
                std::fs::write(&log, bytes).unwrap();
            }
            "delete" => std::fs::remove_file(&log).unwrap(),
            "replace" => {
                let replacement = store.session_dir.join("replacement-ledger");
                let bytes = std::fs::read(&log).unwrap();
                std::fs::write(&replacement, bytes).unwrap();
                std::fs::rename(replacement, &log).unwrap();
            }
            _ => unreachable!(),
        }
        assert!(
            matches!(
                store.committed_provider_turns(),
                Err(StoreError::Corrupt(_)) | Err(StoreError::Io(_))
            ),
            "{damage} must invalidate a fully warmed cursor"
        );
        drop(root);
    }
}

#[test]
fn commands_cannot_target_a_previous_owners_intent() {
    let (root, store, reserved) = fixture();
    let old = store
        .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
        .unwrap()
        .consume()
        .identity;
    let (fresh, new) = reclaim(&root, &store);
    assert_eq!(new.branch_id, reserved.branch_id);
    assert_ne!(new.owner, reserved.owner);
    let ledger = fresh.session_dir.join("provider-turn-ledger.log");
    let before = std::fs::read(&ledger).unwrap();
    for command in [
        Command::Stage {
            identity: old.clone(),
            bytes: b"reply".to_vec(),
        },
        Command::Reject {
            identity: old.clone(),
        },
    ] {
        let error = fresh.provider_command(&new, command).unwrap_err();
        let crosses_fence = match &error {
            StoreError::Corrupt(message) => message.contains("crosses owner or branch fence"),
            _ => false,
        };
        assert!(crosses_fence, "{error}");
    }
    assert_eq!(
        std::fs::read(&ledger).unwrap(),
        before,
        "refusal appends nothing"
    );
    let turns = reopen(&root, &fresh).committed_provider_turns().unwrap();
    assert_eq!(turns.len(), 1);
    assert_eq!(turns[0].status, Status::Intent);
}

fn marker_files(store: &SessionStore, marker: &[u8]) -> Vec<std::ffi::OsString> {
    let encoded = String::from_utf8(serde_json::to_vec(marker).unwrap()).unwrap();
    std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap())
        .filter(|entry| entry.file_type().unwrap().is_file())
        .filter(|entry| {
            let name = entry.file_name();
            let bytes = ledger::tests::decoded_log_bytes(&store.dir, &name.to_string_lossy())
                .unwrap_or_else(|| std::fs::read(entry.path()).unwrap());
            // A frame's JSON can be surrounded by binary headers and digests.
            bytes.windows(marker.len()).any(|window| window == marker)
                || bytes.windows(encoded.len()).any(|window| {
                    window == encoded.as_bytes()
                        && serde_json::from_slice::<Vec<u8>>(window).unwrap() == marker
                })
        })
        .map(|entry| entry.file_name())
        .collect()
}

/// The page extent and path of the reply staged by a branch's first provider turn.
fn first_stage(store: &SessionStore, branch_id: &str) -> (pages::Id, std::path::PathBuf) {
    let extent = store
        .locked(|| {
            store.with_loaded(|l| {
                Ok(
                    index::at(&store.dir, &l.sidecar_frontier.root.provider, branch_id, 0)?
                        .stage
                        .unwrap()
                        .1,
                )
            })
        })
        .unwrap();
    let path = store
        .session_dir
        .join("journal-pages")
        .join(pages::name(&extent));
    (extent, path)
}

#[test]
fn cleared_staged_reply_is_absent_after_recovery_sets_rotate() {
    let mut leaks = Vec::new();
    for recover in [false, true] {
        let (root, store, reserved) = fixture();
        let marker = format!("cleared-provider-reply-{}", SessionId::fresh().id);
        let identity = store
            .provider_intent(&reserved, intent(&reserved, TurnKind::Conversation))
            .unwrap()
            .consume()
            .identity;
        store
            .provider_command(
                &reserved,
                Command::Stage {
                    identity: identity.clone(),
                    bytes: marker.as_bytes().to_vec(),
                },
            )
            .unwrap();
        let (extent, path) = first_stage(&store, &reserved.branch_id);
        assert_eq!(
            pages::open_bytes(&store.dir, &extent, 4096).unwrap(),
            marker.as_bytes()
        );
        let store = if recover {
            let (fresh, new) = reclaim(&root, &store);
            assert!(fresh.recover_provider_turns(&new).is_err());
            fresh
        } else {
            store
                .provider_command(&reserved, Command::Reject { identity })
                .unwrap();
            store
        };
        let turns = store.committed_provider_turns().unwrap();
        assert_eq!(turns.len(), 1);
        let expected_status = if recover {
            Status::Indeterminate
        } else {
            Status::Rejected
        };
        assert_eq!(turns[0].status, expected_status);
        assert!(turns[0].response.is_none());
        let expected = serde_json::to_vec(&turns).unwrap();
        let snapshot = store.snapshot().unwrap();
        store.replace_snapshot(&snapshot).unwrap();
        assert!(path.is_file());
        store.replace_snapshot(&snapshot).unwrap();
        assert_eq!(
            serde_json::to_vec(&reopen(&root, &store).committed_provider_turns().unwrap()).unwrap(),
            expected
        );
        assert!(!path.exists());
        leaks.extend(
            marker_files(&store, marker.as_bytes())
                .into_iter()
                .map(|name| (recover, name)),
        );
    }
    assert!(
        leaks.is_empty(),
        "cleared staged reply remains on disk (reclaim, file): {leaks:?}"
    );
}

#[test]
fn inactive_stage_is_not_opened_by_intent_calibration_or_rotation() {
    use std::os::unix::fs::FileExt;
    let (root, store, first) = fixture();
    let id = store
        .provider_intent(&first, intent(&first, TurnKind::Conversation))
        .unwrap()
        .consume()
        .identity;
    let path = store.session_dir().join("provider-turn-ledger.log");
    let offset = path.metadata().unwrap().len();
    store
        .admit_provider_response(&first, &id, vec![42; 4096], vec![])
        .unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    file.write_all_at(&[0x77; 16], offset + 180).unwrap();
    let fresh =
        SessionStore::load_at(&SessionId::parse(&store.session_id).unwrap(), root.path()).unwrap();
    let second = fresh
        .start_request(None, None, "different", root.path())
        .unwrap();
    let permit = fresh
        .provider_intent(&second, intent(&second, TurnKind::Conversation))
        .unwrap();
    assert!(permit.intent().identity.ends_with(":2"));
    assert!(fresh.calibration_pairs().unwrap().is_empty());
    for _ in 0..128 {
        fresh.renew_lease(&second).unwrap();
    }
    fresh.admit_send(&second, permit).unwrap();
    assert!(matches!(
        fresh.committed_provider_turns(),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn cross_branch_observations_do_not_fetch_damaged_reply_but_baseline_does() {
    let (root, store, first) = fixture();
    let other = store
        .start_request(None, None, "sibling", root.path())
        .unwrap();
    for (r, n) in [(&first, 1), (&other, 2)] {
        let id = store
            .provider_intent(r, intent(r, TurnKind::Conversation))
            .unwrap()
            .consume()
            .identity;
        store
            .admit_provider_response(r, &id, vec![n; 2048], vec![])
            .unwrap();
        let telemetry = crate::telemetry::Telemetry {
            rounds: vec![crate::telemetry::ModelCall {
                round: 1,
                attempt: 1,
                outcome: "completed".into(),
                request_token_estimate: 42,
                input_tokens: Some(u64::from(n) * 100),
                ..Default::default()
            }],
            ..Default::default()
        };
        store.record_telemetry(r, &telemetry).unwrap();
    }
    let fresh = reopen(&root, &store);
    let (_, path) = first_stage(&store, &first.branch_id);
    assert_eq!(
        store
            .last_admitted_call(&first.branch_id)
            .unwrap()
            .unwrap()
            .reply,
        vec![1; 2048]
    );
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[100] ^= 1;
    std::fs::write(&path, bytes).unwrap();
    for handle in [&fresh, &store] {
        let observations = handle.calibration_pairs().unwrap();
        assert_eq!(
            observations
                .iter()
                .map(|r| r.observed_input)
                .collect::<Vec<_>>(),
            [100, 200]
        );
        assert_eq!(
            handle
                .last_admitted_call(&other.branch_id)
                .unwrap()
                .unwrap()
                .reply,
            vec![2; 2048]
        );
        assert!(matches!(
            handle.last_admitted_call(&first.branch_id),
            Err(StoreError::Corrupt(_))
        ));
    }
}

#[test]
fn selected_round_changed_after_reservation_refuses_intent() {
    let (root, store, first) = fixture();
    store
        .finalize(
            &first,
            "answer",
            &[RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "answer".into(),
                calls: vec![],
            }],
        )
        .unwrap();
    let second = store
        .start_request(None, None, "next", root.path())
        .unwrap();
    let path = std::fs::read_dir(store.session_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|p| p.extension().is_some_and(|e| e == "dat"))
        .unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[80] ^= 1;
    std::fs::write(path, bytes).unwrap();
    assert!(matches!(
        store.provider_intent(&second, intent(&second, TurnKind::Conversation)),
        Err(StoreError::Corrupt(_))
    ));
    assert!(store.committed_provider_turns().unwrap().is_empty());
}
