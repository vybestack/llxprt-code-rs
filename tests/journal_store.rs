use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, StoreError, STORE_VERSION};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn finish(store: &SessionStore, root: &Path, prompt: &str) -> String {
    let r = store.start_request(Some(1), None, prompt, root).unwrap();
    let round = RoundRecord {
        assistant: prompt.repeat(2048),
        thinking: String::new(),
        continuation: None,
        calls: vec![],
    };
    store
        .finalize(&r, &round.assistant, std::slice::from_ref(&round))
        .unwrap();
    r.branch_id
}

fn damage_only_round(store: &SessionStore) {
    let paths: Vec<_> = fs::read_dir(store.session_dir())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("round-data-")
        })
        .collect();
    assert_eq!(paths.len(), 1);
    let mut bytes = fs::read(&paths[0]).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 1;
    fs::write(&paths[0], bytes).unwrap();
}

#[test]
fn normal_resume_never_reads_inactive_payloads() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let old = finish(&store, root.path(), "old");
    damage_only_round(&store);
    let selected = finish(&store, root.path(), "new");
    drop(store);
    let reopened = SessionStore::load_at(&id, root.path()).unwrap();
    let next = reopened
        .start_request(None, Some(&selected), "next", root.path())
        .unwrap();
    assert_eq!(next.history.len(), 1);
    assert_eq!(next.history[0].summary, "new".repeat(2048));
    reopened.renew_lease(&next).unwrap();
    assert!(matches!(
        reopened.read_archived_round(&old, 0),
        Err(StoreError::Corrupt(_))
    ));
    assert!(matches!(
        SessionStore::read_transcript_at(&id, root.path()),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn rotation_replays_only_bounded_tail() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let r = store
        .start_request(None, None, "turn", root.path())
        .unwrap();
    for _ in 0..130 {
        store.renew_lease(&r).unwrap();
    }
    let manifest: serde_json::Value = serde_json::from_slice(
        &fs::read(store.session_dir().join("session.manifest.json")).unwrap(),
    )
    .unwrap();
    assert!(manifest["current"]["base_seq"].as_u64().unwrap() >= 128);
    drop(store);
    SessionStore::load_at(&id, root.path())
        .unwrap()
        .renew_lease(&r)
        .unwrap();
}

#[test]
fn selected_corruption_fails_before_send() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let selected = finish(&store, root.path(), "selected");
    damage_only_round(&store);
    let fresh = SessionStore::load_at(&id, root.path()).unwrap();
    assert!(matches!(
        fresh.start_request(None, Some(&selected), "next", root.path()),
        Err(StoreError::Corrupt(_))
    ));
}

fn inventory(dir: &Path) -> Vec<(PathBuf, u32, Vec<u8>)> {
    let mut rows = vec![(
        dir.to_owned(),
        dir.metadata().unwrap().permissions().mode(),
        vec![],
    )];
    for item in fs::read_dir(dir).unwrap() {
        let path = item.unwrap().path();
        rows.push((
            path.clone(),
            path.metadata().unwrap().permissions().mode(),
            fs::read(path).unwrap(),
        ));
    }
    rows.sort();
    rows
}

/// Only the version probes may be needed to reject a foreign session.
fn foreign_session(
    root: &std::path::Path,
    id: &SessionId,
    version: u32,
    padding: usize,
) -> std::path::PathBuf {
    let dir = root.join("code-rs-sessions").join(&id.id);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(
        dir.join("session.manifest.json"),
        serde_json::json!({"format_version":version,"current":{"snapshot":"snapshot-old.json"}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("snapshot-old.json"),
        serde_json::json!({"state":{"version":version,"padding":"p".repeat(padding)}}).to_string(),
    )
    .unwrap();
    dir
}

fn assert_refused_unchanged(
    root: &std::path::Path,
    id: &SessionId,
    dir: &std::path::Path,
    version: u32,
) {
    let before = inventory(dir);
    assert!(
        matches!(SessionStore::load_at(id, root), Err(StoreError::UnsupportedFormat{found}) if found == version)
    );
    assert!(
        matches!(SessionStore::read_transcript_at(id, root), Err(StoreError::UnsupportedFormat{found}) if found == version)
    );
    assert_eq!(before, inventory(dir));
}

#[test]
fn format_13_refusal_leaves_tree_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let dir = foreign_session(root.path(), &id, 13, 0);
    assert_refused_unchanged(root.path(), &id, &dir, 13);
    assert_eq!(STORE_VERSION, 14);
}

#[test]
fn format_12_refusal_leaves_tree_unchanged() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let dir = foreign_session(root.path(), &id, 12, 0);
    assert_refused_unchanged(root.path(), &id, &dir, 12);
}

/// Format 12 snapshots could exceed format 13's own 256 KiB snapshot limit. Such a
/// session must still get the refusal, not a corruption error.
#[test]
fn large_format_12_snapshot_is_refused_not_reported_corrupt() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let dir = foreign_session(root.path(), &id, 12, 4 * 1024 * 1024);
    assert_refused_unchanged(root.path(), &id, &dir, 12);
}
