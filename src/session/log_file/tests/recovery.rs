use crate::session::log_file::{format::RECORD_HEADER_SIZE, *};
use std::fs;
use tempfile::tempdir;

#[test]
fn short_tail_every_byte() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("a.0001.log");
    let mut log = LogFile::create(root, "a", 1).unwrap();
    let head = log.append(None, RecordKind::Head, b"previous").unwrap();
    let next = log
        .append(Some(head), RecordKind::Message, b"a partial append")
        .unwrap();
    drop(log);
    let bytes = fs::read(&path).unwrap();
    for cut in next.get() as usize + 1..bytes.len() {
        fs::write(&path, &bytes[..cut]).unwrap();
        let Err(LogError::IncompleteTail(at)) = LogFile::open_read_only(root, "a", 1) else {
            panic!("expected incomplete append at cut {cut}");
        };
        assert_eq!(at, next);
        assert_eq!(fs::read(&path).unwrap(), bytes[..cut]);
        let mut log = LogFile::open(root, "a", 1).unwrap();
        assert_eq!(log.last().unwrap().unwrap().offset, head);
        assert_eq!(fs::read(&path).unwrap(), bytes[..next.get() as usize]);
        assert_eq!(
            log.append(Some(head), RecordKind::Reply, b"ok").unwrap(),
            next
        );
        assert_eq!(log.last().unwrap().unwrap().body, b"ok");
    }
}

#[test]
fn complete_frame_damage_never_truncates() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("a.0001.log");
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"head").unwrap();
    let next = log
        .append(None, RecordKind::Reply, b"result")
        .unwrap()
        .get() as usize;
    drop(log);
    let mut bytes = fs::read(&path).unwrap();
    for i in next..bytes.len() {
        bytes[i] ^= 1;
        fs::write(&path, &bytes).unwrap();
        let err = LogFile::open(root, "a", 1).err().unwrap();
        if i == next + RECORD_HEADER_SIZE {
            assert!(matches!(err, LogError::Authentication));
        }
        assert_eq!(fs::read(&path).unwrap(), bytes);
        bytes[i] ^= 1;
    }
}

#[test]
fn suffix_is_physical_and_in_append_order() {
    use RecordKind::*;
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    let first = log.append(None, Head, b"first").unwrap();
    let last = log.append(Some(first), Head, b"latest").unwrap();
    log.append(Some(first), TurnStart, b"start").unwrap();
    log.append(None, SendIntent, b"send").unwrap();
    assert!(matches!(
        LogFile::open_read_only(root, "a", 1),
        Err(LogError::Busy)
    ));
    drop(log);
    let mut log = LogFile::open_read_only(root, "a", 1).unwrap();
    let scan = log.scan_back_to(Head).unwrap();
    assert_eq!(scan.found.unwrap().offset, last);
    assert_eq!(
        scan.suffix.iter().map(|r| r.kind).collect::<Vec<_>>(),
        [TurnStart, SendIntent]
    );
    assert!(log.scan_back_to(Seed).unwrap().found.is_none());
    assert!(matches!(
        log.append(None, Head, b""),
        Err(LogError::ReadOnly)
    ));
}

#[test]
fn damaged_length_before_a_short_append_is_not_a_torn_frame() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let path = root.join("a.0001.log");
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"head").unwrap();
    let pos = log.append(None, RecordKind::Reply, b"result").unwrap();
    drop(log);
    let mut bytes = fs::read(&path).unwrap();
    bytes[pos.get() as usize] ^= 128;
    bytes.push(1);
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(LogFile::open(root, "a", 1), Err(LogError::Length)));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn recovery_finds_a_trailer_across_a_block_boundary() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    let first = log.append(None, RecordKind::Head, b"head").unwrap();
    let second = log
        .append(None, RecordKind::Reply, &vec![1; 65536])
        .unwrap();
    drop(log);
    let file = fs::OpenOptions::new()
        .write(true)
        .open(root.join("a.0001.log"))
        .unwrap();
    file.set_len(second.get() + 65540).unwrap();
    let log = LogFile::open(root, "a", 1).unwrap();
    assert_eq!(log.last().unwrap().unwrap().offset, first);
    assert_eq!(file.metadata().unwrap().len(), second.get());
}
