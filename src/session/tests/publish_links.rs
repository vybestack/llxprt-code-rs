//! Unchanged large context artifacts are linked, not re-encoded, between
//! publications, and a recovered process reads the linked generation back.

use super::*;
use std::os::unix::fs::MetadataExt as _;

fn committed(store: &SessionStore, name: &str) -> std::path::PathBuf {
    store
        .session_dir
        .join("context")
        .join(context_persist::CONTEXT_COMMITTED_DIR)
        .join(name)
}

fn inode(path: &std::path::Path) -> u64 {
    std::fs::metadata(path).unwrap().ino()
}

#[test]
fn unchanged_vault_and_spine_are_linked_and_recover_intact() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse("publish-links").unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let key = context_persist::ensure_vault_key(&store).unwrap();
    let mut state = context_persist::new_context_state(key);
    let handle = state.store.vault_put(b"first prefix", "probe").unwrap();
    state.store.sanitized_append(b"first spine record").unwrap();

    context_publish::persist_context(&store, &state).unwrap();
    let vault_first = inode(&committed(&store, "vault"));
    let spine_first = inode(&committed(&store, "sanitized"));
    let vault_bytes = std::fs::read(committed(&store, "vault")).unwrap();

    // No change to the vault or spine: both are linked, so the inode survives
    // the generation swap and the bytes are identical.
    context_publish::persist_context(&store, &state).unwrap();
    assert_eq!(inode(&committed(&store, "vault")), vault_first);
    assert_eq!(inode(&committed(&store, "sanitized")), spine_first);
    assert_eq!(
        std::fs::read(committed(&store, "vault")).unwrap(),
        vault_bytes
    );

    // A vault mutation re-encodes the vault; the unchanged spine stays linked.
    let second = state.store.vault_put(b"second prefix", "probe").unwrap();
    context_publish::persist_context(&store, &state).unwrap();
    assert_ne!(inode(&committed(&store, "vault")), vault_first);
    assert_eq!(inode(&committed(&store, "sanitized")), spine_first);

    // A spine append re-encodes the spine.
    state
        .store
        .sanitized_append(b"second spine record")
        .unwrap();
    context_publish::persist_context(&store, &state).unwrap();
    assert_ne!(inode(&committed(&store, "sanitized")), spine_first);

    // A fresh process recovers every published value from the linked layout.
    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.store.vault_get(&handle).unwrap(), b"first prefix");
    assert_eq!(
        recovered.store.vault_get(&second).unwrap(),
        b"second prefix"
    );
    assert_eq!(recovered.store.spine_ref().records().len(), 2);
    assert_eq!(recovered.published.get(), None, "recovery starts unmarked");
}
