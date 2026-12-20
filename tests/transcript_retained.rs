//! Read-only selection must not publish the retained recovery set.
pub mod log_fixture;
use llxprt_code_rs::session::{RoundRecord, SessionId, SessionStore};
use log_fixture::Fixture;

#[test]
fn last_complete_turn_is_selected_without_tail_repair() {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse("retained").unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let request = store
        .start_request(None, None, "prompt", root.path())
        .unwrap();
    store
        .finish(
            &request,
            "done",
            &[RoundRecord {
                thinking: String::new(),
                continuation: None,
                assistant: "done".into(),
                calls: vec![],
            }],
        )
        .unwrap();
    let path = store.session_dir().with_extension("0001.log");
    let dir = store.session_dir().parent().unwrap().to_owned();
    drop(store);
    use std::io::Write;
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(&[64, 0, 0])
        .unwrap();
    let before: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .map(|path| {
            (
                path.clone(),
                std::fs::read(&path).unwrap(),
                std::fs::metadata(&path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let read = SessionStore::read_transcript_at(&id, root.path()).unwrap();
    assert_eq!(read.branches[0].summary, "done");
    for (path, bytes, modified) in before {
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(path).unwrap().modified().unwrap(),
            modified
        );
    }
}
