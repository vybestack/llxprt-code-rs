use llxprt_code_rs::session::{SessionId, SessionStore};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt},
};
#[test]
fn neither_reader_nor_writer_follows_log_or_key_links() {
    for name in [".key", "confined.0001.log"] {
        let root = tempfile::tempdir().unwrap();
        let id = SessionId::parse("confined").unwrap();
        let store = SessionStore::load_at(&id, root.path()).unwrap();
        let path = store.session_dir().parent().unwrap().join(name);
        drop(store);
        let outside = root.path().join("outside");
        fs::rename(&path, &outside).unwrap();
        symlink(&outside, &path).unwrap();
        let bytes = fs::read(&outside).unwrap();
        let mode = fs::metadata(&outside).unwrap().mode();
        assert!(SessionStore::load_at(&id, root.path()).is_err());
        assert!(SessionStore::read_transcript_at(&id, root.path()).is_err());
        assert_eq!(fs::read_link(path).unwrap(), outside);
        assert_eq!(fs::read(&outside).unwrap(), bytes);
        assert_eq!(fs::metadata(&outside).unwrap().mode(), mode);
    }
}
