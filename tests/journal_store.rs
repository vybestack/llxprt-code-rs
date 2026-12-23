pub mod log_fixture;
use llxprt_code_rs::session::log_file::RecordKind;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, StoreError, STORE_VERSION};
use log_fixture::Fixture;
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
        .finish(&r, &round.assistant, std::slice::from_ref(&round))
        .unwrap();
    r.branch_id
}

fn damage_first(store: &SessionStore, kind: RecordKind) {
    use llxprt_code_rs::session::log_file::format::*;
    let path = store.session_dir().with_extension("0001.log");
    let mut bytes = fs::read(&path).unwrap();
    let mut at = FILE_HEADER_SIZE;
    loop {
        let h =
            RecordHeader::decode(bytes[at..at + RECORD_HEADER_SIZE].try_into().unwrap()).unwrap();
        if h.kind == kind {
            bytes[at + RECORD_HEADER_SIZE] ^= 1;
            break;
        }
        at += h.frame_len();
    }
    fs::write(path, bytes).unwrap();
}

#[test]
fn prior_text_reads_authenticate_only_the_requested_record() {
    for damaged in [RecordKind::TurnStart, RecordKind::TurnEnd] {
        let root = tempfile::tempdir().unwrap();
        let store = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
        let prompt = "日";
        finish(&store, root.path(), prompt);
        let next = store
            .start_request(None, None, "next", root.path())
            .unwrap();
        let turn = &next.history[0];
        assert_eq!(turn.prompt_len, prompt.len());
        assert_eq!(turn.summary_len, prompt.len() * 2048);
        damage_first(&store, damaged);
        if damaged == RecordKind::TurnStart {
            assert!(matches!(
                turn.read_prompt(&store),
                Err(StoreError::Corrupt(_))
            ));
            assert_eq!(turn.read_summary(&store).unwrap(), prompt.repeat(2048));
        } else {
            assert_eq!(turn.read_prompt(&store).unwrap(), prompt);
            assert!(matches!(
                turn.read_summary(&store),
                Err(StoreError::Corrupt(_))
            ));
        }
    }
}

#[test]
fn prior_offsets_are_bound_to_their_log() {
    let root = tempfile::tempdir().unwrap();
    let first = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
    let other = SessionStore::load_at(&SessionId::fresh(), root.path()).unwrap();
    finish(&first, root.path(), "one");
    finish(&other, root.path(), "two");
    let next = first
        .start_request(None, None, "next", root.path())
        .unwrap();
    let turn = &next.history[0];
    assert!(matches!(turn.read_prompt(&other), Err(StoreError::Stale)));
    assert!(matches!(turn.read_summary(&other), Err(StoreError::Stale)));
}

#[test]
fn normal_resume_never_reads_inactive_payloads() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let old = finish(&store, root.path(), "old");
    damage_first(&store, RecordKind::Reply);
    let selected = finish(&store, root.path(), "new");
    drop(store);
    let reopened = SessionStore::load_at(&id, root.path()).unwrap();
    let next = reopened
        .start_request(None, Some(&selected), "next", root.path())
        .unwrap();
    assert_eq!(next.history.len(), 1);
    assert_eq!(
        next.history[0].read_summary(&reopened).unwrap(),
        "new".repeat(2048)
    );

    assert!(matches!(
        reopened.read_archived_round(&old, 0),
        Err(StoreError::Corrupt(_))
    ));
    drop(reopened);
    assert!(matches!(
        SessionStore::read_transcript_at(&id, root.path()),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn selected_corruption_fails_before_send() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let selected = finish(&store, root.path(), "selected");
    damage_first(&store, RecordKind::Reply);
    drop(store);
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

/// A format-12 session laid out as format 12 wrote it. `padding` grows the snapshot, which
/// format 12 allowed up to about 36 MiB.
fn format_12_session(root: &std::path::Path, id: &SessionId, padding: usize) -> std::path::PathBuf {
    let dir = root.join("code-rs-sessions").join(&id.id);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(
        dir.join("session.manifest.json"),
        serde_json::json!({"format_version":12,"current":{"snapshot":"snapshot-old.json"}})
            .to_string(),
    )
    .unwrap();
    fs::write(
        dir.join("snapshot-old.json"),
        serde_json::json!({"state":{"version":12,"padding":"p".repeat(padding)}}).to_string(),
    )
    .unwrap();
    dir
}

fn assert_refused_unchanged(root: &std::path::Path, id: &SessionId, dir: &std::path::Path) {
    let before = inventory(dir);
    assert!(
        matches!(SessionStore::load_at(id, root), Err(StoreError::UnsupportedFormat{found}) if found == 12)
    );
    assert!(
        matches!(SessionStore::read_transcript_at(id, root), Err(StoreError::UnsupportedFormat{found}) if found == 12)
    );
    assert_eq!(before, inventory(dir));
}

#[test]
fn format_12_refusal_leaves_tree_unchanged() {
    assert_eq!(STORE_VERSION, 17);
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let dir = format_12_session(root.path(), &id, 0);
    assert_refused_unchanged(root.path(), &id, &dir);
}

/// Format 12 snapshots could exceed format 13's own 256 KiB snapshot limit. Such a
/// session must still get the refusal, not a corruption error.
#[test]
fn large_format_12_snapshot_is_refused_not_reported_corrupt() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let dir = format_12_session(root.path(), &id, 4 * 1024 * 1024);
    assert_refused_unchanged(root.path(), &id, &dir);
}

#[test]
fn format_13_directory_is_refused_before_key_or_log_creation() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let sessions = root.path().join("code-rs-sessions");
    let dir = sessions.join(&id.id);
    fs::create_dir_all(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(
        dir.join("session.manifest.json"),
        br#"{"format_version":13}"#,
    )
    .unwrap();
    fs::write(dir.join("journal-locator"), b"retained").unwrap();
    let before = inventory(&dir);
    assert!(matches!(
        SessionStore::load_at(&id, root.path()),
        Err(StoreError::UnsupportedFormat { found: 13 })
    ));
    assert!(matches!(
        SessionStore::read_transcript_at(&id, root.path()),
        Err(StoreError::UnsupportedFormat { found: 13 })
    ));
    assert_eq!(before, inventory(&dir));
    assert_eq!(fs::read_dir(sessions).unwrap().count(), 1);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn format_14_log_is_refused_without_writes() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let path = store.session_dir().with_extension("0001.log");
    finish(&store, root.path(), "old");
    drop(store);
    let mut bytes = fs::read(&path).unwrap();
    bytes[8..10].copy_from_slice(&14u16.to_le_bytes());
    fs::write(&path, bytes).unwrap();
    let sessions = path.parent().unwrap();
    let before = inventory(sessions);
    assert!(matches!(
        SessionStore::load_at(&id, root.path()),
        Err(StoreError::UnsupportedFormat { found: 14 })
    ));
    assert!(matches!(
        SessionStore::read_transcript_at(&id, root.path()),
        Err(StoreError::UnsupportedFormat { found: 14 })
    ));
    assert_eq!(before, inventory(sessions));
}
