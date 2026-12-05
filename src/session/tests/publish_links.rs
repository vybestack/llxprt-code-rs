//! Unchanged vault slots and the sanitized spine are linked between publications.

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn committed(store: &SessionStore, name: &str) -> std::path::PathBuf {
    store
        .session_dir
        .join("context")
        .join(context_persist::CONTEXT_COMMITTED_DIR)
        .join(name)
}

fn slot_path(store: &SessionStore, handle: &str) -> std::path::PathBuf {
    committed(store, "vault").join(crate::context_store::vault::slot_file_name(handle))
}

fn inode(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).unwrap().ino()
}

fn prepared_store(
    id: &str,
) -> (
    tempfile::TempDir,
    SessionStore,
    context_persist::ContextState,
) {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse(id).unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let key = context_persist::ensure_vault_key(&store).unwrap();
    let state = context_persist::new_context_state(key);
    (root, store, state)
}

#[test]
fn changed_vault_slots_are_written_and_unchanged_slots_are_linked() {
    let (_root, store, mut state) = prepared_store("publish-links");
    let first = state.store.vault_put(b"first prefix", "probe").unwrap();
    let erased = state.store.vault_put(b"to erase", "probe").unwrap();
    state.store.sanitized_append(b"first spine record").unwrap();

    context_publish::persist_context(&store, &state).unwrap();
    let first_inode = inode(&slot_path(&store, &first));
    let erased_path = slot_path(&store, &erased);
    let spine_first = inode(&committed(&store, "sanitized"));

    let second = state.store.vault_put(b"second prefix", "probe").unwrap();
    state.store.vault_erase(&erased).unwrap();
    context_publish::persist_context(&store, &state).unwrap();

    assert_eq!(
        inode(&slot_path(&store, &first)),
        first_inode,
        "unchanged slot file remains hard-linked"
    );
    assert_ne!(
        inode(&slot_path(&store, &second)),
        first_inode,
        "new slot has its own file"
    );
    assert!(
        !erased_path.exists(),
        "erased slot file is omitted from the new generation"
    );
    assert_eq!(
        inode(&committed(&store, "sanitized")),
        spine_first,
        "unchanged spine stays linked"
    );

    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.store.vault_get(&first).unwrap(), b"first prefix");
    assert_eq!(
        recovered.store.vault_get(&second).unwrap(),
        b"second prefix"
    );
    assert!(recovered.store.vault_get(&erased).is_err());
    let manifest: crate::context_store::vault::VaultManifest =
        serde_json::from_slice(&std::fs::read(committed(&store, "vault-manifest.json")).unwrap())
            .unwrap();
    assert!(
        manifest
            .slots
            .iter()
            .find(|item| item.handle == erased)
            .unwrap()
            .erased
    );
    assert_eq!(manifest.next, 3, "the slot counter survives recovery");
    assert_eq!(recovered.published.get(), None, "recovery starts unmarked");
}

#[test]
fn alternating_live_siblings_never_mix_prefix_metadata_and_vault_slots() {
    let (root, store, parent) = prepared_store("alternating-live-siblings");
    context_publish::persist_context(&store, &parent).unwrap();
    let id = SessionId::parse(&store.session_id).unwrap();
    let store_b = SessionStore::load_at(&id, root.path()).unwrap();

    let mut a = context_recover::recover_context_state(&store).unwrap();
    let mut b = context_recover::recover_context_state(&store_b).unwrap();
    let a_handle = a.store.vault_put(b"A prefix", "request-prefix").unwrap();
    let b_handle = b.store.vault_put(b"B prefix", "request-prefix").unwrap();
    assert_eq!(
        a_handle, b_handle,
        "sibling contexts allocate the same slot"
    );

    context_publish::persist_context(&store, &a).unwrap();
    context_publish::persist_context(&store_b, &b).unwrap();
    context_publish::persist_context(&store, &a).unwrap();

    let cold = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(cold.store.vault_get(&a_handle).unwrap(), b"A prefix");
}

#[test]
fn recovered_process_writes_each_live_slot_before_linking_it() {
    let (_root, store, mut state) = prepared_store("publish-links-restart");
    let handle = state.store.vault_put(b"retained", "probe").unwrap();
    context_publish::persist_context(&store, &state).unwrap();
    let first_inode = inode(&slot_path(&store, &handle));

    let recovered = context_recover::recover_context_state(&store).unwrap();
    context_publish::persist_context(&store, &recovered).unwrap();
    assert_ne!(
        inode(&slot_path(&store, &handle)),
        first_inode,
        "recovery has no committed-slot marks and writes a fresh slot file"
    );
    assert_eq!(recovered.store.vault_get(&handle).unwrap(), b"retained");
}

#[test]
fn missing_or_truncated_vault_slot_fails_recovery() {
    for truncated in [false, true] {
        let (_root, store, mut state) = prepared_store(if truncated {
            "truncated-slot"
        } else {
            "missing-slot"
        });
        let handle = state.store.vault_put(b"payload", "probe").unwrap();
        context_publish::persist_context(&store, &state).unwrap();
        let path = slot_path(&store, &handle);
        if truncated {
            std::fs::write(path, [0u8; 12]).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
        let error = context_recover::recover_context_state(&store)
            .err()
            .expect("corrupt slot is refused");
        let expected = if truncated {
            "context vault corrupt: slot "
        } else {
            "context vault unreadable: slot "
        };
        assert!(
            error.contains(expected),
            "typed vault slot corruption: {error}"
        );
    }
}

#[test]
fn invalid_vault_manifest_handle_fails_recovery() {
    let (_root, store, mut state) = prepared_store("invalid-slot-handle");
    let handle = state.store.vault_put(b"payload", "probe").unwrap();
    context_publish::persist_context(&store, &state).unwrap();
    let path = committed(&store, "vault-manifest.json");
    let mut manifest: crate::context_store::vault::VaultManifest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    manifest.slots[0].handle = "vault-../0".to_string();
    std::fs::write(path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = context_recover::recover_context_state(&store)
        .err()
        .expect("invalid manifest handle is refused");
    assert!(
        error.contains("invalid handle"),
        "invalid manifest handle is typed corruption: {error}"
    );
    assert!(slot_path(&store, &handle).exists());
}
