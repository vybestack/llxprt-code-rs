use super::hex;
use crate::session::log_file::{format::*, LogError};

pub(super) fn header() -> FileHeader {
    FileHeader {
        version: 19,
        salt: std::array::from_fn(|i| i as u8),
        generation: 0x0102030405060708,
        created: 0x1112131415161718,
    }
}

#[test]
fn layout_vectors() {
    let bytes = hex(concat!(
        "4c4c58534c4f47001300000000000000",
        "000102030405060708090a0b0c0d0e0f",
        "08070605040302011817161514131211",
        "00000000000000000000000000000000"
    ));
    assert_eq!(header().encode().as_slice(), bytes);
    assert_eq!(
        FileHeader::decode(bytes.try_into().unwrap()).unwrap(),
        header()
    );
    let record = RecordHeader::new(
        5,
        RecordKind::Message,
        Some(Offset::FIRST),
        std::array::from_fn(|i| i as u8),
    )
    .unwrap();
    let raw = hex("05000000030000004000000000000000000102030405060708090a0b");
    assert_eq!(record.encode().as_slice(), raw);
    assert_eq!(
        RecordHeader::decode(raw.try_into().unwrap()).unwrap(),
        record
    );
    assert_eq!(record.trailer(), *b"\x05\0\0\0SL19");
    assert_eq!(trailer_len(record.trailer()).unwrap(), 5);
    assert_eq!(record.frame_len(), 57);
}

#[test]
fn kinds_have_stable_numbers() {
    use RecordKind::*;
    let kinds = [
        Seed, TurnStart, Message, SendIntent, Reply, ToolStart, ToolResult, Policy, Telemetry,
        TurnEnd, Head, Nudge,
    ];
    for (n, kind) in (1u8..).zip(kinds) {
        assert_eq!(n, kind as u8);
        assert_eq!(RecordKind::try_from(n).unwrap(), kind);
    }
    for byte in [0, 13, 255] {
        assert!(matches!(
            RecordKind::try_from(byte),
            Err(LogError::UnknownKind(_))
        ));
    }
}

#[test]
fn rejects_invalid_file_fields() {
    for i in (0..16).chain(48..64) {
        let mut raw = header().encode();
        raw[i] ^= 1;
        assert!(FileHeader::decode(raw).is_err(), "byte {i}");
    }
    let mut raw = header().encode();
    raw[32..40].fill(0);
    assert!(matches!(FileHeader::decode(raw), Err(LogError::Generation)));
}

#[test]
fn flags_and_padding_are_reserved() {
    for index in 5..8 {
        let mut raw = [0; 28];
        raw[4] = 1;
        raw[index] = 1;
        assert!(matches!(RecordHeader::decode(raw), Err(LogError::Reserved)));
    }
}

#[test]
fn bounds_are_checked_without_allocating_a_body() {
    assert_eq!(MAX_BODY_SIZE, 64 * 1024 * 1024);
    assert!(RecordHeader::new(MAX_BODY_SIZE, RecordKind::Head, None, [0; 12]).is_ok());
    for len in [MAX_BODY_SIZE + 1, u32::MAX as usize, usize::MAX] {
        assert!(matches!(
            RecordHeader::new(len, RecordKind::Head, None, [0; 12]),
            Err(LogError::TooLarge(_))
        ));
    }
    let mut raw = [0; 28];
    raw[4] = 1;
    raw[..4].fill(255);
    assert!(matches!(
        RecordHeader::decode(raw),
        Err(LogError::TooLarge(_))
    ));
    assert!(matches!(
        trailer_len(*b"\xff\xff\xff\xffSL19"),
        Err(LogError::TooLarge(_))
    ));
    for invalid in [0, 63, u64::MAX] {
        assert!(Offset::new(invalid).is_err());
    }
}
