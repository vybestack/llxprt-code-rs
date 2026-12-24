use crate::session::log_file::*;
use std::fs;
use tempfile::tempdir;

#[test]
fn names_are_exact_and_generations_sort_numerically() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for name in [
        "a.b.10000.log",
        "a.b.0002.log",
        "a.b-other.0001.log",
        "a.b.c.0001.log",
        "other",
        ".key",
    ] {
        fs::write(root.join(name), []).unwrap();
    }
    assert_eq!(discover(root, "a.b").unwrap(), [2, 10000]);
    assert!(discover(root, "a").unwrap().is_empty());
    for digits in [
        "0000",
        "001",
        "00001",
        "",
        "-001",
        "+001",
        "nope",
        "18446744073709551616",
    ] {
        let path = root.join(format!("a.b.{digits}.log"));
        fs::write(&path, []).unwrap();
        assert!(matches!(discover(root, "a.b"), Err(LogError::Generation)));
        fs::remove_file(path).unwrap();
    }
}

#[test]
fn rollover_locks_current_file_and_keeps_every_generation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"first").unwrap();
    let mut snapshots = Vec::new();
    for n in 1..=4 {
        let mut next = create_next(&log).unwrap();
        assert_eq!(
            discover(root, "a").unwrap(),
            (1..=n + 1).collect::<Vec<_>>()
        );
        assert!(matches!(
            LogFile::open_latest(root, "a"),
            Err(LogError::Busy)
        ));
        assert!(matches!(LogFile::open(root, "a", n), Err(LogError::Busy)));
        assert!(matches!(create_next(&log), Err(LogError::Stale)));
        snapshots.push((n, fs::read(root.join(format!("a.{n:04}.log"))).unwrap()));
        next.append(None, RecordKind::Seed, b"history").unwrap();
        next.append(None, RecordKind::Head, b"next").unwrap();
        next.sync().unwrap();
        drop(log);
        log = next;
    }
    drop(log);
    let final_before = fs::read(root.join("a.0005.log")).unwrap();
    let mut reopened = LogFile::open_latest(root, "a").unwrap();
    assert_eq!(reopened.generation(), 5);
    reopened
        .append(None, RecordKind::Head, b"continued")
        .unwrap();
    reopened.sync().unwrap();
    drop(reopened);
    for (generation, bytes) in snapshots {
        assert_eq!(
            fs::read(root.join(format!("a.{generation:04}.log"))).unwrap(),
            bytes,
            "generation {generation} changed after it stopped being current"
        );
    }
    assert!(fs::read(root.join("a.0005.log"))
        .unwrap()
        .starts_with(&final_before));
    assert_eq!(discover(root, "a").unwrap(), [1, 2, 3, 4, 5]);
}

#[test]
fn headless_successor_requires_both_locks_for_fallback() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"previous").unwrap();
    let mut next = create_next(&log).unwrap();
    next.append(None, RecordKind::Seed, b"summary").unwrap();
    drop(next);
    assert!(matches!(
        LogFile::open_latest(root, "a"),
        Err(LogError::Busy)
    ));
    drop(log);
    assert!(matches!(
        LogFile::open_latest_read_only(root, "a"),
        Err(LogError::IncompleteRollover(2))
    ));
    assert_eq!(discover(root, "a").unwrap(), [1, 2]);
    let previous = LogFile::open_latest(root, "a").unwrap();
    assert_eq!(previous.last().unwrap().unwrap().body, b"previous");
    assert_eq!(discover(root, "a").unwrap(), [1]);
    drop(create_next(&previous).unwrap());
    drop(previous);
    assert_eq!(LogFile::open_latest(root, "a").unwrap().generation(), 1);
}

#[test]
fn verify_reads_skipped_payloads_in_older_generations_first() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    let first = log.append(None, RecordKind::Message, b"older").unwrap();
    log.append(None, RecordKind::Head, b"last").unwrap();
    let mut next = create_next(&log).unwrap();
    next.append(None, RecordKind::Seed, b"seed").unwrap();
    next.append(None, RecordKind::Head, b"latest").unwrap();
    drop((log, next));
    verify(root, "a").unwrap();
    let path = root.join("a.0001.log");
    let mut bytes = fs::read(&path).unwrap();
    bytes[first.get() as usize + format::RECORD_HEADER_SIZE] ^= 1;
    fs::write(&path, &bytes).unwrap();
    LogFile::open_read_only(root, "a", 1).unwrap();
    LogFile::open_latest(root, "a").unwrap();
    assert!(matches!(
        verify(root, "a"),
        Err(LogError::At {
            generation: 1,
            offset: 64,
            ..
        })
    ));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn verify_does_not_repair_tails_or_trust_interior_links() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Message, b"msg").unwrap();
    let at = log
        .append(Some(Offset::new(65).unwrap()), RecordKind::Head, b"bad")
        .unwrap();
    assert!(matches!(verify(root, "a"), Err(LogError::Busy)));
    drop(log);
    let Err(LogError::At { offset, .. }) = verify(root, "a") else {
        panic!("expected verification to fail at the second frame");
    };
    assert_eq!(offset, at.get());
    let path = root.join("a.0001.log");
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(at.get() + 1).unwrap();
    let Err(LogError::At { offset, .. }) = verify(root, "a") else {
        panic!("expected verification to fail at the second frame");
    };
    assert_eq!(offset, at.get());
    assert_eq!(file.metadata().unwrap().len(), at.get() + 1);
}

#[test]
fn headless_successor_refuses_to_roll_over_the_only_complete_generation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"complete").unwrap();
    let next = create_next(&log).unwrap();
    drop(log);
    assert!(matches!(
        create_next(&next),
        Err(LogError::IncompleteRollover(2))
    ));
    assert_eq!(discover(root, "a").unwrap(), [1, 2]);
}

#[test]
fn gap_in_generation_numbers_is_refused() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    log.append(None, RecordKind::Head, b"first").unwrap();
    let mut next = create_next(&log).unwrap();
    next.append(None, RecordKind::Seed, b"history").unwrap();
    next.append(None, RecordKind::Head, b"next").unwrap();
    next.sync().unwrap();
    drop((log, next));
    fs::remove_file(root.join("a.0002.log")).unwrap();
    let mut third = LogFile::create(root, "a", 3).unwrap();
    third.append(None, RecordKind::Head, b"third").unwrap();
    drop(third);
    assert_eq!(discover(root, "a").unwrap(), [1, 3]);
    assert!(matches!(
        LogFile::open_latest(root, "a"),
        Err(LogError::Generation)
    ));
    assert!(matches!(
        LogFile::open_latest_read_only(root, "a"),
        Err(LogError::Generation)
    ));
}

#[test]
fn verify_catches_a_damaged_byte_in_the_oldest_generation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let mut log = LogFile::create(root, "a", 1).unwrap();
    let first = log.append(None, RecordKind::Message, b"oldest").unwrap();
    log.append(None, RecordKind::Head, b"last").unwrap();
    for _ in 1..=3 {
        let mut next = create_next(&log).unwrap();
        next.append(None, RecordKind::Seed, b"seed").unwrap();
        next.append(None, RecordKind::Head, b"next").unwrap();
        next.sync().unwrap();
        log = next;
    }
    drop(log);
    verify(root, "a").unwrap();
    let path = root.join("a.0001.log");
    let mut bytes = fs::read(&path).unwrap();
    bytes[first.get() as usize + format::RECORD_HEADER_SIZE] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        verify(root, "a"),
        Err(LogError::At {
            generation: 1,
            offset: 64,
            ..
        })
    ));
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn retained_run_need_not_start_at_one() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    for n in 5..=7 {
        let mut log = LogFile::create(root, "a", n).unwrap();
        log.append(None, RecordKind::Head, b"head").unwrap();
        log.sync().unwrap();
        drop(log);
    }
    let log = LogFile::open_latest(root, "a").unwrap();
    assert_eq!(log.generation(), 7);
    drop(log);
    verify(root, "a").unwrap();
}
