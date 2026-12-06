use super::*;

#[test]
fn failed_append_discards_cache_without_reloading() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::fresh();
    let store = SessionStore::load_at(&session, root.path()).unwrap();
    store
        .start_request(None, None, "prompt", root.path())
        .unwrap();

    let result = store.append_event(log::Event::BranchReclaimed {
        branch_id: "missing".into(),
        prompt: "changed".into(),
        owner: "new-owner".into(),
        reserved_at: 2,
        lease_expiry: 3,
    });
    assert!(result.is_err());
    assert_eq!(store.profile_branch_count(), None);

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    let state = fresh.read().unwrap();
    assert_eq!(state.branches.len(), 1);
    assert_eq!(state.branches[0].prompt, "prompt");
    assert_ne!(state.branches[0].owner, "new-owner");
}

#[test]
fn complete_frame_sync_failure_cannot_publish_sidecar() {
    use crate::context_gateway::{Command, ProviderClass, SendIntent, TurnKind};

    for provider in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (dir, mut loaded) = loaded_reserved_session(root.path());
        let identity = "sync-failure";
        let intent = SendIntent {
            identity: identity.into(),
            branch: "b1".into(),
            owner: "owner".into(),
            epoch: loaded.state.provider_epoch,
            context_version: 1,
            request_hash: crate::context_gateway::digest(b"request"),
            contract_hash: crate::context_gateway::digest(b"contract"),
            class: ProviderClass::AtMostOneAttempt,
            kind: TurnKind::Conversation,
            allowance: 4096,
        };
        if provider {
            loaded = append(
                &dir,
                loaded,
                vec![log::Event::Provider {
                    branch_id: "b1".into(),
                    owner: "owner".into(),
                    command: Command::Intent(intent),
                }],
            )
            .unwrap();
        }
        let event = if provider {
            log::Event::Provider {
                branch_id: "b1".into(),
                owner: "owner".into(),
                command: Command::Stage {
                    identity: identity.into(),
                    bytes: b"provider response".to_vec(),
                },
            }
        } else {
            checkpoint_event(indexed_test_round())
        };
        let sidecars = || installed_sidecars(root.path());
        let before = sidecars();
        let cursor = log::ReplayCursor {
            seq: loaded.cursor.seq,
            offset: loaded.cursor.offset,
            digest: loaded.cursor.digest,
            events: loaded.cursor.events,
        };
        let _guard = log::AppendSyncFailureGuard::install();
        let result = append(&dir, loaded, vec![event]);
        assert!(matches!(
            result,
            Err(StoreError::AppendDurabilityUnknown(_))
        ));
        assert_eq!(sidecars(), before);

        let segment = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("segment-")
            })
            .unwrap();
        let bytes = std::fs::read(segment).unwrap();
        let frame = &bytes[cursor.offset as usize..];
        log::validate_complete_frame(frame, &cursor).unwrap();
    }
}

fn installed_sidecars(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    std::fs::read_dir(root)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .filter(|(path, _)| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.ends_with("-head.json") || name == "provider-turn-ledger.manifest"
        })
        .collect::<Vec<_>>()
}

#[test]
fn append_sync_failure_discards_cached_store() {
    let root = tempfile::tempdir().unwrap();
    let session = SessionId::fresh();
    let store = SessionStore::load_at(&session, root.path()).unwrap();
    let reserved = store
        .start_request(None, None, "prompt", root.path())
        .unwrap();
    let (cursor, segment) = {
        let cache = store.cache.lock().unwrap();
        let loaded = cache.as_ref().unwrap();
        (
            log::ReplayCursor {
                seq: loaded.cursor.seq,
                offset: loaded.cursor.offset,
                digest: loaded.cursor.digest,
                events: loaded.cursor.events,
            },
            loaded.manifest.current.segment.clone(),
        )
    };
    let dir = store.session_dir();
    let sidecars_before = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .filter(|(path, _)| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-head.json")
        })
        .collect::<Vec<_>>();

    let _guard = log::AppendSyncFailureGuard::install();
    let result = store.checkpoint(&reserved, &[indexed_test_round()]);
    assert!(matches!(
        result,
        Err(StoreError::AppendDurabilityUnknown(_))
    ));
    assert_eq!(store.profile_branch_count(), None);
    let sidecars_after = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            (path.clone(), std::fs::read(path).unwrap_or_default())
        })
        .filter(|(path, _)| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("-head.json")
        })
        .collect::<Vec<_>>();
    assert_eq!(sidecars_after, sidecars_before);
    let bytes = std::fs::read(dir.join(segment)).unwrap();
    log::validate_complete_frame(&bytes[cursor.offset as usize..], &cursor).unwrap();

    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.read().unwrap().branches[0].round_count, 1);
}
