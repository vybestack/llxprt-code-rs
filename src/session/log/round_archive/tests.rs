use super::*;

fn test_dir() -> (tempfile::TempDir, openat::Dir) {
    let root = tempfile::tempdir().unwrap();
    let dir = openat::Dir::open(root.path()).unwrap();
    crate::session::nonce_reservation::initialize(&dir).unwrap();
    (root, dir)
}

#[test]
fn immutable_frames_roundtrip_in_order_and_index_lookup_is_bounded() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0xabu8; 16]);
    for ordinal in 0..(RoundIndexPage::MAX_ENTRIES as u64 + 3) {
        let payload = format!("opaque payload {ordinal}");
        let handle = RecordHandle([ordinal as u8; 16]);
        let location = append_round(&dir, branch, ordinal, handle, payload.as_bytes()).unwrap();
        assert_eq!(lookup_round(&dir, branch, ordinal).unwrap(), Some(location));
        assert_eq!(
            read_round(&dir, branch, ordinal).unwrap().unwrap(),
            payload.as_bytes()
        );
    }
    assert_eq!(lookup_round(&dir, branch, 1000).unwrap(), None);
    assert!(
        std::fs::read_dir(dir_path_for_test(&_root))
            .unwrap()
            .count()
            > 2
    );
}

#[test]
fn index_pages_roll_over_and_locations_track_multiple_segments() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x51; 16]);
    let first = append_round_with_segment_limit(
        &dir,
        branch,
        0,
        RecordHandle([1; 16]),
        &[1; 96],
        round_frame_len(96) as u64 + 4,
        true,
    )
    .unwrap();
    let second = append_round_with_segment_limit(
        &dir,
        branch,
        1,
        RecordHandle([2; 16]),
        &[2; 96],
        round_frame_len(96) as u64 + 4,
        true,
    )
    .unwrap();
    assert_eq!(first.segment, 0);
    assert_eq!(second.segment, 1);
    assert_eq!(second.offset, 0);
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), [1; 96]);
    assert_eq!(read_round(&dir, branch, 1).unwrap().unwrap(), [2; 96]);
}

#[test]
fn maximum_round_chunk_descriptor_fits_one_bounded_frame() {
    let descriptor = RoundDescriptor {
        format_version: RoundIndexPage::FORMAT_VERSION,
        total_len: MAX_ROUND_VALUE_BYTES as u64,
        digest: [0x29; ROUND_DIGEST_LEN],
        chunks: (0..MAX_ROUND_CHUNKS)
            .map(|index| RoundChunkLocation {
                segment: (index / 64) as u32,
                offset: ((index % 64) * MAX_ROUND_FRAME_BYTES) as u64,
                frame_len: MAX_ROUND_FRAME_BYTES as u32,
                digest: [index as u8; ROUND_DIGEST_LEN],
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&descriptor).unwrap();
    assert!(bytes.len() <= MAX_ROUND_CHUNK_BYTES);
    let (_root, dir) = test_dir();
    let frame = fixture_frame(
        &dir,
        RecordHandle([0x35; 16]),
        RecordHandle([0x72; 16]),
        DESCRIPTOR_CHUNK_INDEX,
        MAX_ROUND_CHUNKS as u32,
        &bytes,
    )
    .unwrap();
    assert!(frame.len() <= MAX_ROUND_FRAME_BYTES);
}

#[test]
fn large_round_payload_is_stored_in_bounded_frames_and_replayed_exactly() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x36; 16]);
    let handle = RecordHandle([0x73; 16]);
    let payload: Vec<u8> = (0..(MAX_ROUND_CHUNK_BYTES * 3 + 17))
        .map(|index| (index % 239) as u8)
        .collect();

    let location = append_round(&dir, branch, 0, handle, &payload).unwrap();
    assert!(location.frame_len as usize <= MAX_ROUND_FRAME_BYTES);
    let descriptor = read_fixture_frame(&dir, branch, location).unwrap();
    assert_eq!(descriptor.chunk_index, DESCRIPTOR_CHUNK_INDEX);
    assert_eq!(descriptor.chunk_count, 4);
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
}

#[test]
fn retry_truncates_unindexed_chunk_tail_and_rebuilds_descriptor() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x37; 16]);
    let handle = RecordHandle([0x74; 16]);
    let payload: Vec<u8> = (0..(MAX_ROUND_CHUNK_BYTES * 2 + 31))
        .map(|index| (index % 251) as u8)
        .collect();
    let first_chunk = &payload[..MAX_ROUND_CHUNK_BYTES];
    let frame = fixture_frame(&dir, branch, handle, 0, 3, first_chunk).unwrap();
    let first_location = frame_location(handle, 0, 0, &frame).unwrap();
    append_segment_frame(&dir, branch, &first_location, &frame, true).unwrap();

    let location = append_round(&dir, branch, 0, handle, &payload).unwrap();
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
    assert_eq!(
        read_fixture_frame(&dir, branch, location)
            .unwrap()
            .chunk_index,
        DESCRIPTOR_CHUNK_INDEX
    );
}

#[test]
fn corrupt_committed_round_chunk_is_rejected() {
    use std::io::{Read as _, Seek as _, Write as _};

    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x38; 16]);
    let handle = RecordHandle([0x75; 16]);
    let payload = vec![0x5a; MAX_ROUND_CHUNK_BYTES + 19];
    let location = append_round(&dir, branch, 0, handle, &payload).unwrap();
    let descriptor_frame = read_fixture_frame(&dir, branch, location).unwrap();
    let descriptor: RoundDescriptor = serde_json::from_slice(&descriptor_frame.payload).unwrap();
    let chunk = descriptor.chunks[0];
    let mut file = crate::session::open_regular_at(
        &dir,
        &segment_name(branch, chunk.segment),
        libc::O_RDWR,
        0,
    )
    .unwrap();
    file.seek(std::io::SeekFrom::Start(
        chunk.offset + ROUND_HEADER_LEN as u64 + 7,
    ))
    .unwrap();
    let mut byte = [0];
    file.read_exact(&mut byte).unwrap();
    byte[0] ^= 0xff;
    file.seek(std::io::SeekFrom::Start(
        chunk.offset + ROUND_HEADER_LEN as u64 + 7,
    ))
    .unwrap();
    file.write_all(&byte).unwrap();
    file.sync_all().unwrap();

    assert!(matches!(
        read_round(&dir, branch, 0),
        Err(StoreError::Corrupt(_))
    ));
}

#[test]
fn chunked_index_page_without_head_is_recovered_idempotently() {
    let (root, dir) = test_dir();
    let branch = RecordHandle([0x39; 16]);
    let handle = RecordHandle([0x76; 16]);
    let payload = vec![0x6b; MAX_ROUND_CHUNK_BYTES + 23];
    let location = append_round(&dir, branch, 0, handle, &payload).unwrap();
    std::fs::remove_file(root.path().join(head_name(branch))).unwrap();

    assert_eq!(
        append_round(&dir, branch, 0, handle, &payload).unwrap(),
        location
    );
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
}

#[test]
fn frame_larger_than_segment_limit_is_rejected_before_write() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x3b; 16]);
    let payload = [0x7d; 96];
    let limit = (round_frame_len(payload.len()) - 1) as u64;
    assert!(matches!(
        append_round_with_segment_limit(
            &dir,
            branch,
            0,
            RecordHandle([0x78; 16]),
            &payload,
            limit,
            true,
        ),
        Err(StoreError::Invalid(_))
    ));
    assert!(read_head(&dir, branch).unwrap().is_none());
}

#[test]
fn chunked_round_payload_rolls_across_segments() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x3a; 16]);
    let payload = vec![0x7c; MAX_ROUND_CHUNK_BYTES * 2 + 11];
    let location = append_round_with_segment_limit(
        &dir,
        branch,
        0,
        RecordHandle([0x77; 16]),
        &payload,
        MAX_ROUND_FRAME_BYTES as u64 + 2,
        true,
    )
    .unwrap();
    assert!(location.segment >= 2);
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
}

#[test]
fn bounded_index_page_metadata_scales_to_one_hundred_thousand_rounds() {
    for record_count in [1_000usize, 10_000, 100_000] {
        let branch = RecordHandle([0x33; 16]);
        let mut current_page = Vec::with_capacity(RoundIndexPage::MAX_ENTRIES);
        let mut page_count = 0usize;
        let mut max_page_bytes = 0usize;
        for ordinal in 0..record_count {
            let page_number = ordinal / RoundIndexPage::MAX_ENTRIES;
            if ordinal > 0 && ordinal % RoundIndexPage::MAX_ENTRIES == 0 {
                let page = RoundIndexPage {
                    format_version: RoundIndexPage::FORMAT_VERSION,
                    branch,
                    page_number: (page_number - 1) as u64,
                    entries: std::mem::take(&mut current_page),
                };
                page.validate().unwrap();
                let encoded = serde_json::to_vec(&page).unwrap();
                max_page_bytes = max_page_bytes.max(encoded.len());
                assert!(page.entries.len() <= RoundIndexPage::MAX_ENTRIES);
                page_count += 1;
            }
            current_page.push(RoundIndexEntry {
                ordinal: ordinal as u64,
                record: RecordLocation {
                    handle: RecordHandle([(ordinal % 251) as u8; 16]),
                    segment: (ordinal / 64) as u32,
                    offset: ((ordinal % 64) * 128) as u64,
                    frame_len: 128,
                    digest: [(ordinal % 239) as u8; 16],
                },
            });
        }
        let last_page = RoundIndexPage {
            format_version: RoundIndexPage::FORMAT_VERSION,
            branch,
            page_number: ((record_count - 1) / RoundIndexPage::MAX_ENTRIES) as u64,
            entries: current_page,
        };
        last_page.validate().unwrap();
        let encoded = serde_json::to_vec(&last_page).unwrap();
        max_page_bytes = max_page_bytes.max(encoded.len());
        assert!(last_page.entries.len() <= RoundIndexPage::MAX_ENTRIES);
        page_count += 1;
        assert_eq!(
            page_count,
            record_count.div_ceil(RoundIndexPage::MAX_ENTRIES)
        );
        assert!(max_page_bytes < 64 * 1024);
    }
}

#[test]
fn unindexed_frame_tail_is_truncated_before_retry_append() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x44; 16]);
    let handle = RecordHandle([0x21; 16]);
    let payload = b"durable frame with no published index";
    let frame = fixture_frame(&dir, branch, handle, 0, 1, payload).unwrap();
    let location = RecordLocation {
        handle,
        segment: 0,
        offset: 0,
        frame_len: frame.len() as u32,
        digest: digest_prefix(&frame[..frame.len() - ROUND_DIGEST_LEN]),
    };
    append_segment_frame(&dir, branch, &location, &frame, true).unwrap();
    let recovered = append_round(&dir, branch, 0, handle, payload).unwrap();
    assert_eq!(recovered, location);
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
    let segment =
        crate::session::open_regular_at(&dir, &segment_name(branch, 0), libc::O_RDONLY, 0).unwrap();
    assert_eq!(segment.metadata().unwrap().len(), frame.len() as u64);
}

#[test]
fn published_page_without_head_is_recovered_idempotently() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x45; 16]);
    let handle = RecordHandle([0x22; 16]);
    let payload = b"page precedes branch head";
    let frame = fixture_frame(&dir, branch, handle, 0, 1, payload).unwrap();
    let location = RecordLocation {
        handle,
        segment: 0,
        offset: 0,
        frame_len: frame.len() as u32,
        digest: digest_prefix(&frame[..frame.len() - ROUND_DIGEST_LEN]),
    };
    append_segment_frame(&dir, branch, &location, &frame, true).unwrap();
    let page = RoundIndexPage {
        format_version: RoundIndexPage::FORMAT_VERSION,
        branch,
        page_number: 0,
        entries: vec![RoundIndexEntry {
            ordinal: 0,
            record: location,
        }],
    };
    let bytes = serde_json::to_vec(&page).unwrap();
    crate::session::snapshot::round_index::publish_round_index_page(
        &dir,
        &page_name(branch, 0),
        &bytes,
    )
    .unwrap();
    assert_eq!(
        append_round(&dir, branch, 0, handle, payload).unwrap(),
        location
    );
    assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
}

#[test]
fn interrupted_index_publication_is_resolved_by_retry() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([0x42; 16]);
    let handle = RecordHandle([0x19; 16]);
    let payload = b"retry after payload and index page are durable";
    let location = append_round(&dir, branch, 0, handle, payload).unwrap();
    let retried = append_round(&dir, branch, 0, handle, payload).unwrap();
    assert_eq!(retried, location);
    assert!(matches!(
        append_round(&dir, branch, 0, handle, b"different"),
        Err(StoreError::Invalid(_))
    ));
}

fn dir_path_for_test(root: &tempfile::TempDir) -> &std::path::Path {
    root.path()
}

fn fixture_frame(
    dir: &openat::Dir,
    branch: RecordHandle,
    handle: RecordHandle,
    index: u32,
    count: u32,
    payload: &[u8],
) -> Result<Vec<u8>, StoreError> {
    let mut writer = PayloadWriter::open(dir, ROUND_PURPOSE)?;
    encode_round_frame(
        &mut writer,
        FrameIdentity {
            branch,
            handle,
            ordinal: 0,
            segment: 0,
            offset: 0,
        },
        index,
        count,
        payload,
    )
}

fn read_fixture_frame(
    dir: &openat::Dir,
    branch: RecordHandle,
    location: RecordLocation,
) -> Result<DecodedRoundFrame, StoreError> {
    let key = PayloadKey::open_existing(dir, ROUND_PURPOSE)?;
    read_round_frame(dir, &key, branch, 0, location)
}

#[test]
fn round_authentication_rejects_rebinding_and_modified_ciphertext() {
    let (_root, dir) = test_dir();
    let branch = RecordHandle([1; 16]);
    let handle = RecordHandle([2; 16]);
    let frame = fixture_frame(&dir, branch, handle, 0, 1, b"round payload").unwrap();
    let key = PayloadKey::open_existing(&dir, ROUND_PURPOSE).unwrap();
    let wrong = PayloadKey::new(&[0; 32], ROUND_PURPOSE);
    let location = frame_location(handle, 0, 0, &frame).unwrap();
    assert!(decode_round_frame(&wrong, frame.clone(), branch, 0, location).is_err());
    for change in [12, 68, ROUND_HEADER_LEN, frame.len() - ROUND_DIGEST_LEN - 1] {
        let mut altered = frame.clone();
        altered[change] ^= 1;
        let new_branch = RecordHandle(altered[12..28].try_into().unwrap());
        let offset = u64::from_le_bytes(altered[68..76].try_into().unwrap());
        let new_location = frame_location(handle, 0, offset, &altered).unwrap();
        let trailer = altered.len() - ROUND_DIGEST_LEN;
        altered[trailer..].copy_from_slice(&new_location.digest);
        let error = decode_round_frame(&key, altered, new_branch, 0, new_location)
            .err()
            .expect("modified authenticated bytes refused");
        assert!(error.to_string().contains("authentication failed"));
    }
}
