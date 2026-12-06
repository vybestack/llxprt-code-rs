use super::*;

#[test]
fn rotated_ledger_manifest_loss_or_rollback_preserves_committed_bytes() {
    for rollback in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let path = store.session_dir();
        let manifest = path.join(LEDGER_MANIFEST);
        let loaded = load_state(&dir, &session.id).unwrap();
        let segment = path.join(&loaded.manifest.current.segment);
        let offset = loaded.cursor.offset;
        {
            let _guard = log::AppendSyncFailureGuard::install();
            assert!(matches!(
                append(&dir, loaded, vec![indexed_provider_intent_event()]),
                Err(StoreError::AppendDurabilityUnknown(_))
            ));
        }
        let older_manifest = std::fs::read(&manifest).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&segment)
            .unwrap()
            .set_len(offset)
            .unwrap();
        let loaded = load_state(&dir, &session.id).unwrap();
        let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let mut loaded = append(&dir, loaded, vec![unrelated_renewal()]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let generation = loaded.sidecar_frontier.ledger.generation;
        let cursor = ledger::replay_from(
            &dir,
            generation,
            Default::default(),
            &mut Vec::new(),
            &mut |_, _| Ok(()),
        )
        .unwrap();
        assert_eq!(cursor.sequence, 1);
        let manifest = path.join(ledger::manifest_name(generation));
        if rollback {
            std::fs::write(&manifest, older_manifest).unwrap();
        } else {
            std::fs::remove_file(&manifest).unwrap();
        }
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(
            &fresh,
            if rollback {
                "rollback"
            } else {
                "manifest loss"
            },
        );
    }
}

#[test]
fn active_short_tail_repairs_only_before_sidecar_commit() {
    for provider in [false, true] {
        for cut in [0, 5, 100] {
            for warm in [false, true] {
                for published in [false, true] {
                    check_active_short_tail(provider, cut, warm, published);
                }
            }
        }
    }
}

fn check_active_short_tail(provider: bool, cut: usize, warm: bool, published: bool) {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    let reader = if warm {
        store.snapshot().unwrap();
        &store
    } else {
        &fresh
    };
    let loaded = load_state(&dir, &session.id).unwrap();
    let offset = loaded.cursor.offset as usize;
    let segment = store.session_dir().join(&loaded.manifest.current.segment);
    let event = if provider {
        indexed_provider_intent_event()
    } else {
        checkpoint_event(indexed_test_round())
    };
    {
        let _guard = log::AppendSyncFailureGuard::install();
        assert!(matches!(
            append(&dir, loaded, vec![event]),
            Err(StoreError::AppendDurabilityUnknown(_))
        ));
    }
    let bytes = std::fs::read(&segment).unwrap();
    assert!(bytes.len() > offset + cut);
    if published {
        let publisher = SessionStore::load_at(&session, root.path()).unwrap();
        publisher.snapshot().unwrap();
        assert_eq!(std::fs::read(&segment).unwrap(), bytes);
    }
    std::fs::write(&segment, &bytes[..offset + cut]).unwrap();
    let case = format!("provider={provider} cut={cut} warm={warm} published={published}");
    if published {
        assert_refusal_preserves_artifacts(reader, &case);
    } else {
        assert_eq!(
            reader.snapshot().unwrap().branches[0].round_count,
            0,
            "{case}"
        );
        assert_eq!(std::fs::read(&segment).unwrap(), bytes[..offset], "{case}");
        if provider {
            assert_eq!(
                std::fs::metadata(store.session_dir().join(LEDGER_LOG))
                    .unwrap()
                    .len(),
                0,
                "{case}"
            );
        } else {
            assert!(
                artifact_inventory(store.session_dir())
                    .iter()
                    .all(|(name, _)| !name.to_string_lossy().starts_with("round-")),
                "{case}: staged rounds remain"
            );
        }
    }
}

#[test]
fn earlier_valid_reference_does_not_publish_before_later_refusal() {
    for invalid_frame in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let loaded = load_state(&dir, &session.id).unwrap();
        {
            let _guard = log::AppendSyncFailureGuard::install();
            assert!(matches!(
                append(&dir, loaded, vec![indexed_provider_intent_event()]),
                Err(StoreError::AppendDurabilityUnknown(_))
            ));
        }
        let manifest = store.session_dir().join(LEDGER_MANIFEST);
        let unpublished = std::fs::read(&manifest).unwrap();
        let loaded = load_state(&dir, &session.id).unwrap();
        let provider_end = loaded.cursor.offset as usize;
        let segment = store.session_dir().join(&loaded.manifest.current.segment);
        append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
        std::fs::write(&manifest, unpublished).unwrap();
        let mut bytes = std::fs::read(&segment).unwrap();
        if invalid_frame {
            *bytes.last_mut().unwrap() ^= 1;
        } else {
            bytes.truncate(provider_end);
        }
        std::fs::write(&segment, bytes).unwrap();
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(
            &fresh,
            if invalid_frame {
                "bad later frame"
            } else {
                "ahead round head"
            },
        );
    }
}

#[test]
fn retained_set_with_older_frontier_is_not_promoted() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let mut loaded = load_state(&dir, &session.id).unwrap();
    compact(&dir, &mut loaded).unwrap();
    let loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
    let current = store.session_dir().join(&loaded.manifest.current.snapshot);
    std::fs::write(current, b"damaged snapshot").unwrap();
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_refusal_preserves_artifacts(&fresh, "older retained frontier");
}

#[test]
fn retained_set_cannot_truncate_newer_committed_archive() {
    for case in ["existing branch", "new branch", "ledger only"] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let mut loaded = load_state(&dir, &session.id).unwrap();
        loaded = append(&dir, loaded, vec![checkpoint_event(indexed_test_round())]).unwrap();
        compact(&dir, &mut loaded).unwrap();
        let event = match case {
            "existing branch" => checkpoint_event(indexed_test_round()),
            "new branch" => {
                let mut event = reservation_event("new branch");
                if let log::Event::BranchReserved {
                    branch,
                    next_branch_seq,
                    ..
                } = &mut event
                {
                    branch.branch_id = "b2".into();
                    *next_branch_seq = 2;
                }
                loaded = append(&dir, loaded, vec![event]).unwrap();
                let mut event = checkpoint_event(indexed_test_round());
                if let log::Event::Checkpoint { branch_id, .. } = &mut event {
                    *branch_id = "b2".into();
                }
                event
            }
            _ => indexed_provider_intent_event(),
        };
        let loaded = append(&dir, loaded, vec![event]).unwrap();
        std::fs::write(
            store.session_dir().join(&loaded.manifest.current.snapshot),
            b"damaged snapshot",
        )
        .unwrap();
        let before = artifact_inventory(store.session_dir());
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(&fresh, case);
        let rejected_both_sets = match read_transcript(&session, root.path()) {
            Err(StoreError::Corrupt(message)) => {
                message.contains("current recovery set failed")
                    && message.contains("retained sidecar validation failed")
            }
            _ => false,
        };
        assert!(rejected_both_sets, "{case}");
        assert!(
            artifact_inventory(store.session_dir()) == before,
            "{case}: read-only selection changed artifacts"
        );
    }
}
