use crate::session::log_file::*;
use std::{fs, os::unix::fs::FileExt, path::Path};
use tempfile::tempdir;

fn records(root: &Path) -> (LogFile, fs::File, Offset) {
    let mut log = LogFile::create(root, "alpha", 1).unwrap();
    let one = log.append(None, RecordKind::Message, b"abc").unwrap();
    let two = log.append(Some(one), RecordKind::Message, b"xyz").unwrap();
    let raw = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(root.join("alpha.0001.log"))
        .unwrap();
    (log, raw, two)
}

#[test]
fn every_frame_byte_is_checked() {
    let dir = tempdir().unwrap();
    let (log, file, two) = records(dir.path());
    let mut original = [0; 55];
    file.read_exact_at(&mut original, two.get()).unwrap();
    for (index, byte) in original.into_iter().enumerate() {
        let at = two.get() + index as u64;
        for mask in 1..=u8::MAX {
            file.write_all_at(&[byte ^ mask], at).unwrap();
            assert!(log.read_at(two).is_err(), "byte {index}, mask {mask}");
            assert!(log.last().is_err(), "last: byte {index}, mask {mask}");
        }
        file.write_all_at(&[byte], at).unwrap();
    }
    assert_eq!(log.read_at(two).unwrap().body, b"xyz");
}

#[test]
fn physical_tag_is_checked_without_reading_earlier_payload() {
    let dir = tempdir().unwrap();
    let (log, file, two) = records(dir.path());
    for pos in [92, two.get() - 24] {
        let mut byte = [0];
        file.read_exact_at(&mut byte, pos).unwrap();
        file.write_all_at(&[byte[0] ^ 1], pos).unwrap();
        if pos == 92 {
            assert!(log.read_at(two).is_ok());
        }
    }
    assert!(matches!(log.read_at(two), Err(LogError::Authentication)));
}

#[test]
fn tamper_and_reorder() {
    let dir = tempdir().unwrap();
    let (log, file, two) = records(dir.path());
    let mut pair = [0; 110];
    file.read_exact_at(&mut pair, 64).unwrap();
    // Copy both so the predecessor tag stays identical at the new location.
    file.write_all_at(&pair, 174).unwrap();
    assert!(matches!(
        log.read_at(Offset::new(229).unwrap()),
        Err(LogError::Authentication)
    ));
    pair.rotate_left(55);
    file.write_all_at(&pair, 64).unwrap();
    assert!(log.read_at(Offset::FIRST).is_err());
    assert!(matches!(log.read_at(two), Err(LogError::Authentication)));
}

#[test]
fn wrong_key_name_generation_and_changed_file_header() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    drop(records(root));
    let path = root.join("alpha.0001.log");
    fs::copy(&path, root.join("beta.0001.log")).unwrap();
    fs::copy(&path, root.join("alpha.0002.log")).unwrap();
    assert!(matches!(
        LogFile::open(root, "beta", 1),
        Err(LogError::Authentication)
    ));
    assert!(matches!(
        LogFile::open(root, "alpha", 2),
        Err(LogError::Generation)
    ));
    let mut bytes = fs::read(&path).unwrap();
    bytes[40] ^= 1;
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        LogFile::open(root, "alpha", 1),
        Err(LogError::Authentication)
    ));
    bytes[40] ^= 1;
    fs::write(&path, &bytes).unwrap();
    fs::write(root.join(".key"), [42; 32]).unwrap();
    assert!(matches!(
        LogFile::open(root, "alpha", 1),
        Err(LogError::Authentication)
    ));
}

#[test]
fn oversized_and_mismatched_lengths() {
    let dir = tempdir().unwrap();
    let (log, file, two) = records(dir.path());
    file.write_all_at(&[255; 4], 64).unwrap();
    assert!(matches!(
        log.read_at(Offset::FIRST),
        Err(LogError::TooLarge(_))
    ));
    file.write_all_at(&[4], two.get() + 47).unwrap();
    assert!(matches!(log.read_at(two), Err(LogError::Length)));
}

#[test]
fn positional_reads_never_repair_short_frames() {
    let dir = tempdir().unwrap();
    let (log, file, two) = records(dir.path());
    for size in (1..55).rev() {
        file.set_len(two.get() + size).unwrap();
        assert!(log.read_at(two).is_err());
        assert!(matches!(
            LogFile::open(dir.path(), "alpha", 1),
            Err(LogError::Busy)
        ));
        assert_eq!(file.metadata().unwrap().len(), two.get() + size);
    }
}
