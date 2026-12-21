pub mod log_fixture;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore, StoreError};
use log_fixture::Fixture;
#[test]
fn exclusive_lock_covers_readers_and_writers_until_drop() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::fresh();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    assert!(matches!(
        SessionStore::load_at(&id, root.path()),
        Err(StoreError::Busy)
    ));
    assert!(matches!(
        SessionStore::read_transcript_at(&id, root.path()),
        Err(StoreError::Busy)
    ));
    drop(store);
    SessionStore::read_transcript_at(&id, root.path()).unwrap();
}
#[test]
fn identical_session_ids_in_injected_roots_do_not_share_state() {
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();
    let id = SessionId::parse("same-id").unwrap();
    let a = SessionStore::load_at(&id, first.path()).unwrap();
    let b = SessionStore::load_at(&id, second.path()).unwrap();
    let reserved = a.start_request(None, None, "first", first.path()).unwrap();
    assert!(b.snapshot().unwrap().branches.is_empty());
    assert!(matches!(
        SessionStore::load_at(&id, first.path()),
        Err(StoreError::Busy)
    ));
    a.finish(
        &reserved,
        "done",
        &[RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: "done".into(),
            calls: Vec::new(),
        }],
    )
    .unwrap();
    drop(a);

    let reopened = SessionStore::load_at(&id, first.path()).unwrap();
    assert!(
        reopened
            .start_request(Some(1), None, "first", first.path())
            .unwrap()
            .replay
    );
    assert_eq!(reopened.snapshot().unwrap().branches[0].summary, "done");
    assert!(b.snapshot().unwrap().branches.is_empty());
}
