use super::*;

#[test]
fn interrupted_ledger_rotation_keeps_old_generation_and_cleans_stage() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
    let manifest = store.session_dir().join(MANIFEST);
    let installed = std::fs::read(&manifest).unwrap();
    let count_ledger_files = || {
        artifact_inventory(store.session_dir())
            .iter()
            .filter(|(name, _)| name.to_str().unwrap().starts_with("provider-turn-ledger"))
            .count()
    };
    assert_eq!(count_ledger_files(), 2);
    let blocker = store.session_dir().join(MANIFEST_TEMP);
    std::fs::create_dir(&blocker).unwrap();
    assert!(compact(&dir, &mut loaded).is_err());
    std::fs::remove_dir(&blocker).unwrap();
    assert_eq!(std::fs::read(&manifest).unwrap(), installed);
    assert_eq!(
        count_ledger_files(),
        4,
        "new ledger was staged before the switch"
    );
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(fresh.committed_provider_turns().unwrap().len(), 1);
    assert_eq!(count_ledger_files(), 2);
    assert_eq!(std::fs::read(&manifest).unwrap(), installed);
    store.replace_snapshot(&fresh.snapshot().unwrap()).unwrap();
    assert_eq!(fresh.committed_provider_turns().unwrap().len(), 1);
    assert_ne!(std::fs::read(&manifest).unwrap(), installed);
}

#[test]
fn missing_referenced_ledger_generation_refuses_without_writes() {
    for retained in [false, true] {
        let root = tempfile::tempdir().unwrap();
        let (session, store, dir) = recovery_fixture(root.path());
        let loaded = load_state(&dir, &session.id).unwrap();
        let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
        let before = artifact_inventory(store.session_dir());
        compact(&dir, &mut loaded).unwrap();
        let after = artifact_inventory(store.session_dir());
        let (name, _) = after
            .iter()
            .find(|(name, bytes)| {
                let existed = before.iter().any(|(old, _)| old == name);
                name.to_str().unwrap().starts_with("provider-turn-ledger")
                    && name.to_str().unwrap().ends_with(".log")
                    && !bytes.is_empty()
                    && existed == retained
            })
            .expect("referenced generation log");
        std::fs::remove_file(store.session_dir().join(name)).unwrap();
        let fresh = SessionStore::load_at(&session, root.path()).unwrap();
        assert_refusal_preserves_artifacts(&fresh, "missing referenced ledger generation");
    }
}

#[test]
fn retained_fallback_reads_agreeing_ledger_generations() {
    let root = tempfile::tempdir().unwrap();
    let (session, store, dir) = recovery_fixture(root.path());
    let loaded = load_state(&dir, &session.id).unwrap();
    let mut loaded = append(&dir, loaded, vec![indexed_provider_intent_event()]).unwrap();
    let expected = serde_json::to_vec(&store.committed_provider_turns().unwrap()).unwrap();
    compact(&dir, &mut loaded).unwrap();
    let ledger_count = artifact_inventory(store.session_dir())
        .iter()
        .filter(|(name, _)| {
            name.to_str().unwrap().starts_with("provider-turn-ledger")
                && name.to_str().unwrap().ends_with(".log")
        })
        .count();
    assert_eq!(ledger_count, 2);
    std::fs::write(
        store.session_dir().join(&loaded.manifest.current.snapshot),
        b"broken snapshot",
    )
    .unwrap();
    let before = artifact_inventory(store.session_dir());
    read_transcript(&session, root.path()).unwrap();
    assert_eq!(artifact_inventory(store.session_dir()), before);
    let fresh = SessionStore::load_at(&session, root.path()).unwrap();
    assert_eq!(
        serde_json::to_vec(&fresh.committed_provider_turns().unwrap()).unwrap(),
        expected
    );
}
