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

#[test]
fn context_publication_never_accepts_a_generation_its_reader_refuses() {
    let (_root, store, mut state) = prepared_store("context-publication-reader-bounds");
    let retained = state.store.vault_put(b"prior generation", "probe").unwrap();
    context_publish::persist_context(&store, &state).unwrap();

    let extra = state.store.vault_put(b"next generation", "probe").unwrap();
    let mut count_limits = context_publish::TestPublicationLimits::reader();
    count_limits.live_slots = 1;
    let error = context_publish::persist_context_with_limits_for_test(&store, &state, count_limits)
        .expect_err("live count over the reader limit is refused");
    assert_eq!(
        error,
        context_publish::ContextPublishError::SlotCountLimit {
            artifact: "vault-manifest.json".to_string(),
            limit: 1,
        }
    );
    assert!(!store.session_dir.join("context/.stage").exists());
    let reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(
        reopened.store.vault_get(&retained).unwrap(),
        b"prior generation"
    );
    assert!(reopened.store.vault_get(&extra).is_err());

    let oversized = state.store.vault_put(&[b'x'; 64], "probe").unwrap();
    let slot_len = state.store.vault_slot_file(&oversized).unwrap().len();
    let mut slot_limits = context_publish::TestPublicationLimits::reader();
    slot_limits.slot = slot_len - 1;
    let error = context_publish::persist_context_with_limits_for_test(&store, &state, slot_limits)
        .expect_err("a slot larger than its read bound is refused");
    let exceeded_slot_limit = match error {
        context_publish::ContextPublishError::ArtifactLimit {
            ref artifact,
            limit,
        } => artifact.starts_with("vault/") && limit == slot_len - 1,
        _ => false,
    };
    assert!(exceeded_slot_limit);
    assert!(!store.session_dir.join("context/.stage").exists());
    let reopened = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(
        reopened.store.vault_get(&retained).unwrap(),
        b"prior generation"
    );
    assert!(reopened.store.vault_get(&extra).is_err());
    assert!(reopened.store.vault_get(&oversized).is_err());

    check_exact_publication_bounds();

    let (_tombstone_root, tombstone_store, mut tombstones) =
        prepared_store("context-publication-tombstones");
    for _ in 0..100_001 {
        let handle = tombstones.store.vault_put(b"x", "probe").unwrap();
        tombstones.store.vault_erase(&handle).unwrap();
    }
    context_publish::persist_context(&tombstone_store, &tombstones).unwrap();
    let reopened = context_recover::recover_context_state(&tombstone_store)
        .expect("short tombstones are bounded by manifest bytes, not the live-slot count");
    let manifest = reopened.store.vault_manifest();
    assert_eq!(manifest.slots.len(), 100_001);
    assert!(manifest.slots.iter().all(|slot| slot.erased));
}

fn check_exact_publication_bounds() {
    let (_exact_root, exact_store, mut exact_state) =
        prepared_store("context-publication-exact-bounds");
    exact_state
        .store
        .sanitized_append(b"at each configured artifact boundary")
        .unwrap();
    let exact_handle = exact_state.store.vault_put(b"exact", "probe").unwrap();
    context_publish::persist_context(&exact_store, &exact_state).unwrap();
    let committed = exact_store
        .session_dir
        .join("context")
        .join(context_persist::CONTEXT_COMMITTED_DIR);
    let mut exact_limits = context_publish::TestPublicationLimits::reader();
    exact_limits.spine = std::fs::metadata(committed.join("sanitized"))
        .unwrap()
        .len() as usize;
    exact_limits.live_slots = 1;
    exact_limits.slot = std::fs::metadata(slot_path(&exact_store, &exact_handle))
        .unwrap()
        .len() as usize;
    exact_limits.vault_manifest = std::fs::metadata(committed.join("vault-manifest.json"))
        .unwrap()
        .len() as usize;
    exact_limits.manifest = std::fs::metadata(committed.join("manifest.json"))
        .unwrap()
        .len() as usize;
    exact_limits.events = std::fs::metadata(committed.join("events.log"))
        .unwrap()
        .len() as usize;
    exact_limits.checkpoints = std::fs::metadata(committed.join("checkpoints"))
        .unwrap()
        .len() as usize;
    exact_limits.epochs = std::fs::metadata(committed.join("epochs.json"))
        .unwrap()
        .len()
        .max(
            std::fs::metadata(committed.join("request-prefixes.json"))
                .unwrap()
                .len(),
        ) as usize;
    exact_limits.kernel_chain = std::fs::metadata(committed.join("kernel-chain"))
        .unwrap()
        .len() as usize;
    context_publish::persist_context_with_limits_for_test(&exact_store, &exact_state, exact_limits)
        .expect("artifacts exactly at their read bounds are accepted");
    let reopened = context_recover::recover_context_state(&exact_store).unwrap();
    assert_eq!(reopened.store.vault_get(&exact_handle).unwrap(), b"exact");
    let spine = b"at each configured artifact boundary";
    assert_eq!(
        reopened
            .store
            .read_page(0..spine.len() as u64, usize::MAX)
            .unwrap()
            .bytes,
        spine
    );
}

#[test]
fn oversized_vault_slot_is_refused_at_the_real_reader_limit() {
    // A slot file is nonce (12) + ciphertext (plaintext + 16-byte tag). One byte
    // over the reader's slot limit must be refused before it is committed.
    let (_root, store, mut state) = prepared_store("oversized-slot");
    let kept = state.store.vault_put(b"kept evidence", "probe").unwrap();
    context_publish::persist_context(&store, &state).unwrap();
    let plaintext = context_persist::VAULT_SLOT_RELOAD_MAX - 28 + 1;
    state
        .store
        .vault_put(&vec![b'x'; plaintext], "probe")
        .unwrap();
    assert!(
        context_publish::persist_context(&store, &state).is_err(),
        "a slot the reader refuses must not be published"
    );
    assert!(!store.session_dir.join("context/.stage").exists());
    let recovered = context_recover::recover_context_state(&store).unwrap();
    assert_eq!(recovered.store.vault_get(&kept).unwrap(), b"kept evidence");
    assert_eq!(recovered.store.vault_live_slots(), 1);
}
