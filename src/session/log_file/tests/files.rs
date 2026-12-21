use super::{hex, layout::header};
use crate::session::log_file::{frame::Frame, key, *};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
};
use tempfile::tempdir;

#[test]
fn fixed_frame_and_derivation() {
    // Independent vectors generated with Node's hkdfSync and AES-256-GCM.
    let key = std::array::from_fn(|i| i as u8);
    assert_eq!(
        key::derive(&key, &header().salt, "alpha").as_slice(),
        hex("69a9aaade3944aa6ba4c2052ddaef9e1e80beed34f88dba0fe86214ff9b9b9b5")
    );
    let frame = Frame::fixed(header(), key, std::array::from_fn(|i| i as u8)).unwrap();
    assert_eq!(
        frame.bytes,
        hex(concat!(
            "05000000030000004000000000000000000102030405060708090a0b",
            "2f67ba77aa",
            "e6e932efeeac762d6d67aea2ca83faad",
            "05000000534c3136"
        ))
    );
}

#[test]
fn positional_reads_and_reopen_preserve_physical_and_logical_links() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut file = LogFile::create(root, "alpha", 1).unwrap();
    assert!(file.last().unwrap().is_none());
    assert!(LogFile::create(root, "alpha", 1).is_err());
    let start = file.append(None, RecordKind::TurnStart, b"run").unwrap();
    assert_eq!(start, Offset::FIRST);
    let old = file
        .append(Some(start), RecordKind::Message, b"old")
        .unwrap();
    assert_eq!(old.get(), 119);
    assert_eq!(file.read_at(start).unwrap().body, b"run");
    let new = file
        .append(Some(start), RecordKind::Message, b"new")
        .unwrap();
    file.sync().unwrap();
    drop(file);
    let mut file = LogFile::open(root, "alpha", 1).unwrap();
    let last = file.last().unwrap().unwrap();
    assert_eq!(last.offset, new);
    assert_eq!(last.back, Some(start));
    assert_eq!(last.body, b"new");
    assert_eq!(file.read_at(old).unwrap().body, b"old");
    assert_eq!(file.read_at(start).unwrap().back, None);
    let head = file.append(Some(new), RecordKind::Head, b"").unwrap();
    assert_eq!(file.last().unwrap().unwrap().offset, head);
    assert_eq!(file.read_at(head).unwrap().kind, RecordKind::Head);
    assert!(file
        .append(Some(Offset::new(1000).unwrap()), RecordKind::Head, b"")
        .is_err());
    assert_eq!(
        fs::metadata(root.join("alpha.0001.log")).unwrap().len(),
        head.get() + 52
    );
}

#[test]
fn private_key_is_shared_but_salts_and_nonces_are_fresh() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("logs");
    let path = root.join(".key");
    let mut log = LogFile::create(&root, "one", 1).unwrap();
    let key = fs::read(&path).unwrap();
    assert_eq!(key.len(), 32);
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    log.append(None, RecordKind::Head, b"").unwrap();
    log.append(None, RecordKind::Head, b"").unwrap();
    LogFile::create(&root, "two", 1).unwrap();
    assert_eq!(fs::read(path).unwrap(), key);
    let one = fs::read(root.join("one.0001.log")).unwrap();
    let two = fs::read(root.join("two.0001.log")).unwrap();
    assert_ne!(&one[16..32], &two[16..32]);
    assert_ne!(&one[80..92], &one[132..144]);
}

#[test]
fn malformed_keys_are_never_replaced() {
    let dir = tempdir().unwrap();
    let path = dir.path().join(".key");
    for len in [0, 1, 31, 33, 1024] {
        let bytes = vec![1; len];
        fs::write(&path, &bytes).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            LogFile::create(dir.path(), "one", 1),
            Err(LogError::InvalidKey)
        ));
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn reject_unsafe_names_and_files() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for name in ["", "../escape", "a/b", "a\0b", ".", ".."] {
        assert!(LogFile::create(root, name, 1).is_err());
    }
    assert!(LogFile::create(root, "one", 0).is_err());
    LogFile::create(root, "one", 1).unwrap();
    let path = root.join("one.0001.log");
    symlink(&path, root.join("alias.0001.log")).unwrap();
    assert!(LogFile::open(root, "alias", 1).is_err());
    fs::hard_link(&path, root.join("link")).unwrap();
    assert!(LogFile::open(root, "one", 1).is_err());
    fs::remove_file(root.join(".key")).unwrap();
    assert!(LogFile::create(root, "other", 1).is_err());
    assert!(!root.join(".key").exists());
}
