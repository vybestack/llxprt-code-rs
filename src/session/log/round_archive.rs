//! Immutable bounded round payload frames with a copy-on-write branch/round index.
//!
//! This parallel archive is not yet the active session writer or reader. Callers
//! must hold the session writer lock. Payload bytes are opaque to this module;
//! storage cutover must provide the approved protected payload representation.
use super::*;
use crate::session::records::{
    RecordHandle, RecordLocation, RoundFrontier, RoundIndexEntry, RoundIndexPage,
};
use crate::session::snapshot::recovery::{inspect_file, FileEvidence, Truncation};
use serde::{Deserialize, Serialize};

mod probe;
use probe::{ProbeFiles, RoundProbe};
use std::collections::HashMap;
use std::fmt::Write as _;

const ROUND_MAGIC: &[u8; 8] = b"LLXRR002";
const ROUND_FRAME_VERSION: u32 = 2;
const ROUND_HEADER_LEN: usize = 64;
const ROUND_DIGEST_LEN: usize = 16;
const MAX_ROUND_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ROUND_VALUE_BYTES: usize = crate::session::MAX_SESSION_BYTES + 1024 * 1024;
const MAX_ROUND_CHUNKS: usize = MAX_ROUND_VALUE_BYTES.div_ceil(MAX_ROUND_CHUNK_BYTES);
const DESCRIPTOR_CHUNK_INDEX: u32 = u32::MAX;
const MAX_ROUND_FRAME_BYTES: usize = ROUND_HEADER_LEN + MAX_ROUND_CHUNK_BYTES + ROUND_DIGEST_LEN;
const ROUND_SEGMENT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct BranchRoundHead {
    format_version: u32,
    branch: RecordHandle,
    frontier: RoundFrontier,
    probe: RoundProbe,
}

impl BranchRoundHead {
    fn empty(branch: RecordHandle) -> Self {
        Self {
            format_version: RoundIndexPage::FORMAT_VERSION,
            branch,
            frontier: RoundFrontier::default(),
            probe: RoundProbe::default(),
        }
    }

    fn publish_next(
        mut self,
        dir: &openat::Dir,
        location: RecordLocation,
    ) -> Result<(), StoreError> {
        let previous = self.frontier.clone();
        crate::session::records::advance_round_frontier(self.branch, &mut self.frontier, location)?;
        let mut files = ProbeFiles {
            dir,
            branch: self.branch,
            name: &mut String::new(),
        };
        if !files.update(&mut self.probe, &previous, &self.frontier)? {
            return Err(files.missing());
        }
        publish_head(dir, &self)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct RoundChunkLocation {
    segment: u32,
    offset: u64,
    frame_len: u32,
    digest: [u8; ROUND_DIGEST_LEN],
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RoundDescriptor {
    format_version: u32,
    total_len: u64,
    digest: [u8; ROUND_DIGEST_LEN],
    chunks: Vec<RoundChunkLocation>,
}

struct DecodedRoundFrame {
    chunk_index: u32,
    chunk_count: u32,
    payload: Vec<u8>,
}

pub(in crate::session) fn branch_handle(branch_id: &str) -> RecordHandle {
    let mut digest = Sha256::new();
    digest.update(b"llxprt-session-round-branch-v1");
    digest.update(branch_id.as_bytes());
    let bytes = digest.finalize();
    let mut handle = [0; 16];
    handle.copy_from_slice(&bytes[..16]);
    RecordHandle(handle)
}

pub(in crate::session) fn round_handle(branch: RecordHandle, ordinal: u64) -> RecordHandle {
    let mut digest = Sha256::new();
    digest.update(b"llxprt-session-round-record-v1");
    digest.update(branch.0);
    digest.update(ordinal.to_le_bytes());
    let bytes = digest.finalize();
    let mut handle = [0; 16];
    handle.copy_from_slice(&bytes[..16]);
    RecordHandle(handle)
}

#[cfg(test)]
pub(super) fn append_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
) -> Result<RecordLocation, StoreError> {
    append_round_with_segment_limit(
        dir,
        branch,
        ordinal,
        handle,
        payload,
        ROUND_SEGMENT_BYTES,
        true,
    )
}

pub(in crate::session) fn check_staging_head(
    dir: &openat::Dir,
    branch: RecordHandle,
    expected: &RoundFrontier,
) -> Result<(), StoreError> {
    let actual = read_head(dir, branch)?.map_or_else(RoundFrontier::default, |head| head.frontier);
    if &actual != expected {
        return Err(StoreError::Corrupt(
            "round head changed before staging".into(),
        ));
    }
    Ok(())
}

pub(in crate::session) fn stage_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
) -> Result<RecordLocation, StoreError> {
    let segment_limit = ROUND_SEGMENT_BYTES;
    #[cfg(test)]
    let segment_limit = TEST_SEGMENT_LIMIT.get().unwrap_or(segment_limit);
    append_round_with_segment_limit(dir, branch, ordinal, handle, payload, segment_limit, false)
}

fn append_round_with_segment_limit(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    payload: &[u8],
    segment_limit: u64,
    publish: bool,
) -> Result<RecordLocation, StoreError> {
    if payload.len() > MAX_ROUND_VALUE_BYTES {
        return Err(StoreError::Invalid(
            "round payload exceeds its session byte limit".into(),
        ));
    }
    if segment_limit == 0 {
        return Err(StoreError::Invalid(
            "round segment limit must be nonzero".into(),
        ));
    }
    let head = read_head(dir, branch)?.unwrap_or_else(|| BranchRoundHead::empty(branch));
    if head.frontier.round_count > ordinal {
        let existing = lookup_round(dir, branch, ordinal)?.ok_or_else(|| {
            StoreError::Corrupt("round head count disagrees with its index page".into())
        })?;
        let stored = read_payload_at(dir, branch, ordinal, existing)?;
        if existing.handle == handle && stored == payload {
            return Ok(existing);
        }
        return Err(StoreError::Invalid(
            "round ordinal is already committed with different content".into(),
        ));
    }
    if head.frontier.round_count > ordinal {
        return Err(StoreError::Invalid(
            "round ordinals must be appended contiguously".into(),
        ));
    }
    for pending in head.frontier.round_count..ordinal {
        if lookup_staged_round(dir, branch, pending)?.is_none() {
            return Err(StoreError::Invalid(
                "round ordinals must be staged contiguously".into(),
            ));
        }
    }

    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let in_page = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    let name = page_name(branch, page_number);
    let mut page = read_page_if_present(dir, branch, page_number)?;
    let committed_entries = in_page;
    match page.as_ref() {
        Some(page) if page.entries.len() == committed_entries => {}
        Some(page) if page.entries.len() == committed_entries + 1 => {
            let candidate = page.entries[committed_entries];
            if candidate.ordinal != ordinal || candidate.record.handle != handle {
                return Err(StoreError::Corrupt(
                    "uncommitted round index page conflicts with the retry".into(),
                ));
            }
            let stored = read_payload_at(dir, branch, ordinal, candidate.record)?;
            if stored != payload {
                return Err(StoreError::Corrupt(
                    "uncommitted round frame conflicts with the retry".into(),
                ));
            }
            if publish {
                head.publish_next(dir, candidate.record)?;
            }
            return Ok(candidate.record);
        }
        Some(_) => {
            return Err(StoreError::Corrupt(
                "round index page has an impossible entry count".into(),
            ));
        }
        None if committed_entries != 0 => {
            return Err(StoreError::Corrupt(
                "round index page is missing committed entries".into(),
            ));
        }
        None => {}
    }

    let location = if payload.len() <= MAX_ROUND_CHUNK_BYTES {
        let frame = encode_round_frame(branch, ordinal, handle, 0, 1, payload)?;
        let (segment, offset) =
            next_location(dir, branch, ordinal, frame.len() as u64, segment_limit)?;
        let location = frame_location(handle, segment, offset, &frame)?;
        append_segment_frame(dir, branch, &location, &frame, publish)?;
        location
    } else {
        let chunk_count = payload.len().div_ceil(MAX_ROUND_CHUNK_BYTES);
        if chunk_count > MAX_ROUND_CHUNKS {
            return Err(StoreError::Invalid(
                "round payload exceeds its chunk count limit".into(),
            ));
        }
        let chunk_count_u32 = u32::try_from(chunk_count)
            .map_err(|_| StoreError::Invalid("round chunk count overflow".into()))?;
        let mut previous = if ordinal == 0 {
            None
        } else {
            Some(
                lookup_staged_round(dir, branch, ordinal - 1)?.ok_or_else(|| {
                    StoreError::Corrupt("previous round is missing from the branch index".into())
                })?,
            )
        };
        let mut chunks = Vec::with_capacity(chunk_count);
        for (chunk_index, chunk) in payload.chunks(MAX_ROUND_CHUNK_BYTES).enumerate() {
            let frame = encode_round_frame(
                branch,
                ordinal,
                handle,
                chunk_index as u32,
                chunk_count_u32,
                chunk,
            )?;
            let (segment, offset) =
                next_after_location(previous, frame.len() as u64, segment_limit)?;
            let location = frame_location(handle, segment, offset, &frame)?;
            append_segment_frame(dir, branch, &location, &frame, publish)?;
            chunks.push(RoundChunkLocation {
                segment,
                offset,
                frame_len: location.frame_len,
                digest: location.digest,
            });
            previous = Some(location);
        }
        let descriptor = RoundDescriptor {
            format_version: RoundIndexPage::FORMAT_VERSION,
            total_len: payload.len() as u64,
            digest: digest_prefix(payload),
            chunks,
        };
        let descriptor_bytes = serde_json::to_vec(&descriptor)
            .map_err(|error| StoreError::Corrupt(format!("serialize round descriptor: {error}")))?;
        if descriptor_bytes.len() > MAX_ROUND_CHUNK_BYTES {
            return Err(StoreError::Invalid(
                "round chunk descriptor exceeds its frame limit".into(),
            ));
        }
        let frame = encode_round_frame(
            branch,
            ordinal,
            handle,
            DESCRIPTOR_CHUNK_INDEX,
            chunk_count_u32,
            &descriptor_bytes,
        )?;
        let (segment, offset) = next_after_location(previous, frame.len() as u64, segment_limit)?;
        let location = frame_location(handle, segment, offset, &frame)?;
        append_segment_frame(dir, branch, &location, &frame, publish)?;
        location
    };

    let page = page.get_or_insert_with(|| RoundIndexPage {
        format_version: RoundIndexPage::FORMAT_VERSION,
        branch,
        page_number,
        entries: Vec::new(),
    });
    page.entries.push(RoundIndexEntry {
        ordinal,
        record: location,
    });
    page.validate()?;
    let page_bytes = serde_json::to_vec(page)
        .map_err(|error| StoreError::Corrupt(format!("serialize round index page: {error}")))?;
    crate::session::snapshot::round_index::publish_round_index_page(dir, &name, &page_bytes)?;

    if publish {
        head.publish_next(dir, location)?;
    }
    Ok(location)
}

pub(in crate::session) fn publish_staged_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<(), StoreError> {
    let head = read_head(dir, branch)?.unwrap_or_else(|| BranchRoundHead::empty(branch));
    if head.frontier.round_count > ordinal {
        if lookup_round(dir, branch, ordinal)? == Some(location) {
            return Ok(());
        }
        return Err(StoreError::Corrupt(
            "published round head conflicts with its committed reference".into(),
        ));
    }
    if head.frontier.round_count != ordinal {
        return Err(StoreError::Corrupt(
            "round head is not at the staged reference boundary".into(),
        ));
    }
    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let index = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    let page = read_page_if_present(dir, branch, page_number)?
        .ok_or_else(|| StoreError::Corrupt("staged round index page is missing".into()))?;
    let entry = page
        .entries
        .get(index)
        .ok_or_else(|| StoreError::Corrupt("staged round index entry is missing".into()))?;
    if entry.ordinal != ordinal || entry.record != location {
        return Err(StoreError::Corrupt(
            "staged round index entry conflicts with its reference".into(),
        ));
    }
    read_payload_at(dir, branch, ordinal, location)?;
    head.publish_next(dir, location)
}

pub(in crate::session) fn read_round_at(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<Vec<u8>, StoreError> {
    if lookup_staged_round(dir, branch, ordinal)? != Some(location) {
        return Err(StoreError::Corrupt(
            "round log reference disagrees with its sidecar index".into(),
        ));
    }
    read_payload_at(dir, branch, ordinal, location)
}

fn lookup_staged_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
) -> Result<Option<RecordLocation>, StoreError> {
    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let index = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    let Some(page) = read_page_if_present(dir, branch, page_number)? else {
        return Ok(None);
    };
    Ok(page
        .entries
        .get(index)
        .filter(|entry| entry.ordinal == ordinal)
        .map(|entry| entry.record))
}

pub(in crate::session) fn round_count(
    dir: &openat::Dir,
    branch: RecordHandle,
) -> Result<u64, StoreError> {
    Ok(read_head(dir, branch)?.map_or(0, |head| head.frontier.round_count))
}

pub(in crate::session) fn lookup_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
) -> Result<Option<RecordLocation>, StoreError> {
    let Some(head) = read_head(dir, branch)? else {
        return Ok(None);
    };
    if ordinal >= head.frontier.round_count {
        return Ok(None);
    }
    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let last_page = (head.frontier.round_count - 1) / RoundIndexPage::MAX_ENTRIES as u64;
    let expected_count = if page_number == last_page {
        ((head.frontier.round_count - 1) % RoundIndexPage::MAX_ENTRIES as u64 + 1) as usize
    } else {
        RoundIndexPage::MAX_ENTRIES
    };
    let page = read_page(dir, branch, page_number, expected_count)?;
    let index = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    Ok(Some(page.entries[index].record))
}

pub(in crate::session) fn read_round_through(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    committed_count: u64,
) -> Result<Vec<u8>, StoreError> {
    if ordinal >= committed_count {
        return Err(StoreError::Corrupt(
            "round ordinal exceeds the verified transcript boundary".into(),
        ));
    }
    let page_number = ordinal / RoundIndexPage::MAX_ENTRIES as u64;
    let last_page = (committed_count - 1) / RoundIndexPage::MAX_ENTRIES as u64;
    let expected_count = if page_number == last_page {
        ((committed_count - 1) % RoundIndexPage::MAX_ENTRIES as u64 + 1) as usize
    } else {
        RoundIndexPage::MAX_ENTRIES
    };
    let page = read_page(dir, branch, page_number, expected_count)?;
    let index = (ordinal % RoundIndexPage::MAX_ENTRIES as u64) as usize;
    let entry = page
        .entries
        .get(index)
        .filter(|entry| entry.ordinal == ordinal)
        .ok_or_else(|| StoreError::Corrupt("verified round index entry is missing".into()))?;
    read_payload_at(dir, branch, ordinal, entry.record)
}

pub(in crate::session) fn read_round(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
) -> Result<Option<Vec<u8>>, StoreError> {
    let Some(location) = lookup_round(dir, branch, ordinal)? else {
        return Ok(None);
    };
    read_payload_at(dir, branch, ordinal, location).map(Some)
}

#[cfg(test)]
thread_local! {
    static TEST_SEGMENT_LIMIT: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    static PAYLOAD_READS: std::cell::RefCell<Vec<u64>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
pub(in crate::session) fn with_test_segment_limit<T>(limit: u64, f: impl FnOnce() -> T) -> T {
    struct Restore(Option<u64>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SEGMENT_LIMIT.set(self.0);
        }
    }
    let _restore = Restore(TEST_SEGMENT_LIMIT.replace(Some(limit)));
    f()
}

#[cfg(test)]
pub(in crate::session) fn take_payload_reads() -> Vec<u64> {
    PAYLOAD_READS.take()
}

fn read_payload_at(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<Vec<u8>, StoreError> {
    #[cfg(test)]
    PAYLOAD_READS.with_borrow_mut(|reads| reads.push(ordinal));
    let frame = read_round_frame(dir, branch, ordinal, location)?;
    if frame.chunk_index == 0 && frame.chunk_count == 1 {
        return Ok(frame.payload);
    }
    if frame.chunk_index != DESCRIPTOR_CHUNK_INDEX
        || frame.chunk_count < 2
        || frame.chunk_count as usize > MAX_ROUND_CHUNKS
    {
        return Err(StoreError::Corrupt(
            "indexed round frame is neither a value nor a chunk descriptor".into(),
        ));
    }
    let descriptor: RoundDescriptor = serde_json::from_slice(&frame.payload)
        .map_err(|_| StoreError::Corrupt("round chunk descriptor is invalid".into()))?;
    let total_len = usize::try_from(descriptor.total_len)
        .map_err(|_| StoreError::Corrupt("round payload length overflow".into()))?;
    let expected_chunks = total_len.div_ceil(MAX_ROUND_CHUNK_BYTES);
    if descriptor.format_version != RoundIndexPage::FORMAT_VERSION
        || total_len <= MAX_ROUND_CHUNK_BYTES
        || total_len > MAX_ROUND_VALUE_BYTES
        || expected_chunks != frame.chunk_count as usize
        || descriptor.chunks.len() != expected_chunks
    {
        return Err(StoreError::Corrupt(
            "round chunk descriptor metadata is inconsistent".into(),
        ));
    }
    let mut payload = Vec::with_capacity(total_len);
    for (index, chunk_location) in descriptor.chunks.iter().enumerate() {
        let chunk = RecordLocation {
            handle: location.handle,
            segment: chunk_location.segment,
            offset: chunk_location.offset,
            frame_len: chunk_location.frame_len,
            digest: chunk_location.digest,
        };
        let decoded = read_round_frame(dir, branch, ordinal, chunk)?;
        let expected_len = if index + 1 == expected_chunks {
            total_len - index * MAX_ROUND_CHUNK_BYTES
        } else {
            MAX_ROUND_CHUNK_BYTES
        };
        if decoded.chunk_index != index as u32
            || decoded.chunk_count != frame.chunk_count
            || decoded.payload.len() != expected_len
        {
            return Err(StoreError::Corrupt(
                "round data chunk sequence is inconsistent".into(),
            ));
        }
        payload.extend_from_slice(&decoded.payload);
    }
    if payload.len() != total_len || digest_prefix(&payload) != descriptor.digest {
        return Err(StoreError::Corrupt(
            "round logical payload digest mismatch".into(),
        ));
    }
    Ok(payload)
}

fn read_round_frame(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<DecodedRoundFrame, StoreError> {
    location.validate()?;
    if location.frame_len as usize > MAX_ROUND_FRAME_BYTES {
        return Err(StoreError::Corrupt(
            "indexed round frame exceeds its cap".into(),
        ));
    }
    let name = segment_name(branch, location.segment);
    let mut file = inspect_file(dir, &name)?
        .ok_or_else(|| StoreError::Corrupt("indexed round segment is missing".into()))?;
    file.seek(std::io::SeekFrom::Start(location.offset))
        .map_err(|_| StoreError::Io("seek indexed round frame failed".into()))?;
    let mut frame = vec![0; location.frame_len as usize];
    file.read_exact(&mut frame)
        .map_err(|_| StoreError::Corrupt("indexed round frame is truncated".into()))?;
    decode_round_frame(&frame, branch, ordinal, location)
}

fn frame_location(
    handle: RecordHandle,
    segment: u32,
    offset: u64,
    frame: &[u8],
) -> Result<RecordLocation, StoreError> {
    let frame_len = u32::try_from(frame.len())
        .map_err(|_| StoreError::Invalid("round frame exceeds its byte cap".into()))?;
    let location = RecordLocation {
        handle,
        segment,
        offset,
        frame_len,
        digest: digest_prefix(&frame[..frame.len() - ROUND_DIGEST_LEN]),
    };
    location.validate()?;
    Ok(location)
}

fn next_location(
    dir: &openat::Dir,
    branch: RecordHandle,
    ordinal: u64,
    frame_len: u64,
    segment_limit: u64,
) -> Result<(u32, u64), StoreError> {
    let previous = if ordinal == 0 {
        None
    } else {
        Some(
            lookup_staged_round(dir, branch, ordinal - 1)?.ok_or_else(|| {
                StoreError::Corrupt("previous round is missing from the branch index".into())
            })?,
        )
    };
    next_after_location(previous, frame_len, segment_limit)
}

fn next_after_location(
    previous: Option<RecordLocation>,
    frame_len: u64,
    segment_limit: u64,
) -> Result<(u32, u64), StoreError> {
    if frame_len > segment_limit {
        return Err(StoreError::Invalid(
            "round frame exceeds its segment byte limit".into(),
        ));
    }
    let Some(previous) = previous else {
        return Ok((0, 0));
    };
    let previous_end = previous
        .offset
        .checked_add(u64::from(previous.frame_len))
        .ok_or_else(|| StoreError::Corrupt("round segment offset overflow".into()))?;
    let projected_end = previous_end
        .checked_add(frame_len)
        .ok_or_else(|| StoreError::Corrupt("round segment length overflow".into()))?;
    Ok(if previous_end > 0 && projected_end > segment_limit {
        (
            previous
                .segment
                .checked_add(1)
                .ok_or_else(|| StoreError::Corrupt("round segment number overflow".into()))?,
            0,
        )
    } else {
        (previous.segment, previous_end)
    })
}

fn read_head(
    dir: &openat::Dir,
    branch: RecordHandle,
) -> Result<Option<BranchRoundHead>, StoreError> {
    let name = head_name(branch);
    let Some(bytes) = crate::session::snapshot::round_index::read_index_artifact(dir, &name)?
    else {
        return Ok(None);
    };
    decode_head(&bytes, branch).map(Some)
}

fn decode_head(bytes: &[u8], branch: RecordHandle) -> Result<BranchRoundHead, StoreError> {
    let head: BranchRoundHead = serde_json::from_slice(bytes)
        .map_err(|_| StoreError::Corrupt("branch round-index head is invalid".into()))?;
    if head.format_version != RoundIndexPage::FORMAT_VERSION || head.branch != branch {
        return Err(StoreError::Corrupt(
            "branch round-index head metadata is inconsistent".into(),
        ));
    }
    Ok(head)
}

fn publish_head(dir: &openat::Dir, head: &BranchRoundHead) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(head)
        .map_err(|error| StoreError::Corrupt(format!("serialize round-index head: {error}")))?;
    crate::session::snapshot::round_index::publish_round_index_head(
        dir,
        &head_name(head.branch),
        &bytes,
    )
}

fn read_page_if_present(
    dir: &openat::Dir,
    branch: RecordHandle,
    page_number: u64,
) -> Result<Option<RoundIndexPage>, StoreError> {
    let name = page_name(branch, page_number);
    let Some(bytes) = crate::session::snapshot::round_index::read_index_artifact(dir, &name)?
    else {
        return Ok(None);
    };
    let page: RoundIndexPage = serde_json::from_slice(&bytes)
        .map_err(|_| StoreError::Corrupt("round index page is invalid".into()))?;
    validate_page_identity(&page, branch, page_number)?;
    Ok(Some(page))
}

fn read_page(
    dir: &openat::Dir,
    branch: RecordHandle,
    page_number: u64,
    expected_count: usize,
) -> Result<RoundIndexPage, StoreError> {
    let mut page = read_page_if_present(dir, branch, page_number)?
        .ok_or_else(|| StoreError::Corrupt("round index page is missing".into()))?;
    if page.entries.len() < expected_count || expected_count > RoundIndexPage::MAX_ENTRIES {
        return Err(StoreError::Corrupt(
            "round index page is shorter than its committed head".into(),
        ));
    }
    page.entries.truncate(expected_count);
    let first = page_number
        .checked_mul(RoundIndexPage::MAX_ENTRIES as u64)
        .ok_or_else(|| StoreError::Corrupt("round page ordinal overflow".into()))?;
    if page.entries.first().map(|entry| entry.ordinal) != Some(first)
        || page
            .entries
            .last()
            .is_some_and(|entry| entry.ordinal != first + expected_count as u64 - 1)
    {
        return Err(StoreError::Corrupt(
            "round index page ordinals do not match its position".into(),
        ));
    }
    Ok(page)
}

fn validate_page_identity(
    page: &RoundIndexPage<impl AsRef<[RoundIndexEntry]>>,
    branch: RecordHandle,
    page_number: u64,
) -> Result<(), StoreError> {
    page.validate()?;
    if page.branch != branch || page.page_number != page_number {
        return Err(StoreError::Corrupt(
            "round index page identity is inconsistent".into(),
        ));
    }
    let first = page_number
        .checked_mul(RoundIndexPage::MAX_ENTRIES as u64)
        .ok_or_else(|| StoreError::Corrupt("round page ordinal overflow".into()))?;
    if page
        .entries
        .as_ref()
        .first()
        .is_some_and(|entry| entry.ordinal != first)
    {
        return Err(StoreError::Corrupt(
            "round index page starts at the wrong ordinal".into(),
        ));
    }
    Ok(())
}

fn append_segment_frame(
    dir: &openat::Dir,
    branch: RecordHandle,
    location: &RecordLocation,
    frame: &[u8],
    allow_retry_cleanup: bool,
) -> Result<(), StoreError> {
    let name = segment_name(branch, location.segment);
    let mut file = match crate::session::open_regular_at(dir, &name, libc::O_RDWR, 0) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if location.offset != 0 {
                return Err(StoreError::Corrupt(
                    "indexed round segment is missing before its committed offset".into(),
                ));
            }
            let created = crate::session::open_regular_at(
                dir,
                &name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
            .map_err(|_| StoreError::Io("create round segment failed".into()))?;
            super::super::fchmod(std::os::fd::AsRawFd::as_raw_fd(&created), 0o600)?;
            created
                .sync_all()
                .map_err(|_| StoreError::Io("sync new round segment failed".into()))?;
            sync_parent(dir)?;
            created
        }
        Err(_) => return Err(StoreError::Io("open round segment failed".into())),
    };
    let installed = crate::session::open_regular_at(dir, &name, libc::O_RDONLY, 0)
        .map_err(|_| StoreError::Io("verify round segment failed".into()))?;
    if !super::super::same_file_identity(&file, &installed)? {
        return Err(StoreError::Io("round segment was replaced".into()));
    }
    let length = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect round segment failed".into()))?
        .len();
    if length < location.offset {
        return Err(StoreError::Corrupt(
            "round segment is shorter than its committed offset".into(),
        ));
    }
    if length > location.offset {
        if !cfg!(test) || !allow_retry_cleanup {
            return Err(StoreError::Corrupt(
                "round segment length disagrees with checked staging offset".into(),
            ));
        }
        file.set_len(location.offset)
            .map_err(|_| StoreError::Io("truncate unindexed round tail failed".into()))?;
        file.sync_all()
            .map_err(|_| StoreError::Io("sync truncated round segment failed".into()))?;
    }
    file.seek(std::io::SeekFrom::Start(location.offset))
        .map_err(|_| StoreError::Io("seek round segment failed".into()))?;
    file.write_all(frame)
        .map_err(|_| StoreError::Io("append immutable round frame failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync immutable round frame failed".into()))?;
    crate::telemetry::store_io::artifact("round-segment", frame.len(), true);
    let installed = crate::session::open_regular_at(dir, &name, libc::O_RDONLY, 0)
        .map_err(|_| StoreError::Io("verify appended round segment failed".into()))?;
    let expected_len = location
        .offset
        .checked_add(frame.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("round segment length overflow".into()))?;
    let actual_len = installed
        .metadata()
        .map_err(|_| StoreError::Io("inspect appended round segment failed".into()))?
        .len();
    if !super::super::same_file_identity(&file, &installed)? || actual_len != expected_len {
        return Err(StoreError::Io("round segment name was replaced".into()));
    }
    Ok(())
}

#[derive(Default)]
pub(in crate::session) struct BranchArtifacts {
    head: bool,
    pages: Vec<u64>,
    segments: Vec<u32>,
}

pub(in crate::session) fn inventory(
    dir: &openat::Dir,
) -> Result<HashMap<RecordHandle, BranchArtifacts>, StoreError> {
    let mut inventory: HashMap<RecordHandle, BranchArtifacts> = HashMap::new();
    for entry in dir
        .list_dir(".")
        .map_err(|e| StoreError::Io(format!("list session artifacts: {e}")))?
    {
        let entry = entry.map_err(|e| StoreError::Io(format!("list session artifact: {e}")))?;
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        let Some((prefix, rest)) = name
            .strip_prefix("round-")
            .and_then(|name| name.split_once('-'))
        else {
            continue;
        };
        let Some((hex, suffix)) = rest.split_once('-') else {
            continue;
        };
        if hex.len() != 32 || !hex.bytes().all(is_lower_hex) {
            continue;
        }
        let mut branch = RecordHandle([0; 16]);
        for (i, byte) in branch.0.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("validated hex");
        }
        if prefix == "index" && suffix == "head.json" {
            inventory.entry(branch).or_default().head = true;
        } else if prefix == "index" {
            if let Some(page) = artifact_number(suffix, 'p', ".json", 16) {
                inventory.entry(branch).or_default().pages.push(page);
            }
        } else if prefix == "data" {
            if let Some(segment) = artifact_number(suffix, 's', ".dat", 8) {
                inventory
                    .entry(branch)
                    .or_default()
                    .segments
                    .push(segment as u32);
            }
        }
    }
    Ok(inventory)
}

fn artifact_number(suffix: &str, marker: char, extension: &str, width: usize) -> Option<u64> {
    let digits = suffix.strip_prefix(marker)?.strip_suffix(extension)?;
    if digits.len() != width || !digits.bytes().all(is_lower_hex) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

pub(in crate::session) fn check_unproved_heads(
    dir: &openat::Dir,
    inventory: HashMap<RecordHandle, BranchArtifacts>,
) -> Result<(), StoreError> {
    for (branch, artifacts) in inventory {
        if artifacts.head
            && read_head(dir, branch)?.is_some_and(|head| head.frontier != RoundFrontier::default())
        {
            return Err(StoreError::Corrupt(
                "published round head names a branch absent from replay".into(),
            ));
        }
    }
    Ok(())
}

#[derive(Default, PartialEq, Eq)]
pub(in crate::session) struct BranchRepair {
    page: Option<(String, FileEvidence, Vec<u8>)>,
    pages_to_remove: Vec<(String, FileEvidence)>,
    tail: Option<Truncation>,
    segments_to_remove: Vec<(String, FileEvidence)>,
    head: Option<Box<BranchRoundHead>>,
}

pub(in crate::session) struct BranchInspection<'a> {
    dir: &'a openat::Dir,
    retained: bool,
    name: String,
    bytes: Vec<u8>,
}

impl<'a> BranchInspection<'a> {
    pub(in crate::session) fn new(dir: &'a openat::Dir, retained: bool) -> Self {
        Self {
            dir,
            retained,
            name: String::new(),
            bytes: Vec::new(),
        }
    }

    fn set_name(&mut self, branch: RecordHandle, artifact: ArchiveArtifact) {
        self.name.clear();
        write!(self.name, "{}", artifact.name(branch)).expect("format into a string");
    }

    fn read(&mut self) -> Result<bool, StoreError> {
        crate::session::snapshot::round_index::read_index_artifact_into(
            self.dir,
            &self.name,
            &mut self.bytes,
        )
    }

    pub(in crate::session) fn inspect_branch(
        &mut self,
        branch: RecordHandle,
        base: &RoundFrontier,
        proved: &RoundFrontier,
        boundaries: &[&RoundFrontier],
        artifacts: BranchArtifacts,
    ) -> Result<(bool, Option<BranchRepair>), StoreError> {
        let dir = self.dir;
        let retained = self.retained;
        let installed = if artifacts.head {
            self.set_name(branch, ArchiveArtifact::Head);
            if !self.read()? {
                return Err(StoreError::Corrupt(
                    "installed round head disappeared".into(),
                ));
            }
            decode_head(&self.bytes, branch)?
        } else {
            BranchRoundHead::empty(branch)
        };
        let count = installed.frontier.round_count;
        if count < base.round_count
            || count > proved.round_count
            || (retained && count != proved.round_count)
        {
            return Err(StoreError::Corrupt(
                "published round head is outside the allowed replay frontier".into(),
            ));
        }
        let boundary = if count == base.round_count {
            base
        } else {
            let i = usize::try_from(count - base.round_count - 1).ok();
            i.and_then(|i| boundaries.get(i)).copied().ok_or_else(|| {
                StoreError::Corrupt("published round head is not at a proved boundary".into())
            })?
        };
        if &installed.frontier != boundary {
            return Err(StoreError::Corrupt(
                "published round head digest or location disagrees with replay".into(),
            ));
        }

        let advance = count != proved.round_count;
        let mut probe = RoundProbe::default();
        let mut files = ProbeFiles {
            dir,
            branch,
            name: &mut self.name,
        };
        let covered = files.update(&mut probe, &RoundFrontier::default(), proved)?;
        let audit = retained || advance || !covered || probe != installed.probe;
        if audit {
            audit_branch(dir, branch, proved)?;
        }
        if !covered {
            return Err(files.missing());
        }
        let mut repair = BranchRepair::default();
        if !retained && audit {
            repair.head = Some(Box::new(BranchRoundHead {
                frontier: proved.clone(),
                probe,
                ..installed
            }));
        }
        let page_size = RoundIndexPage::MAX_ENTRIES as u64;
        let page_count = proved.round_count.div_ceil(page_size);
        if let Some(last) = proved.last_location {
            let ordinal = proved.round_count - 1;
            let number = ordinal / page_size;
            let in_page = (ordinal % page_size) as usize;
            self.set_name(branch, ArchiveArtifact::Page(number));
            if !self.read()? {
                return Err(StoreError::Corrupt(
                    "last committed round page is missing".into(),
                ));
            }
            let page: RoundIndexPage<InlinePageEntries> = serde_json::from_slice(&self.bytes)
                .map_err(|_| StoreError::Corrupt("round index page is invalid".into()))?;
            validate_page_identity(&page, branch, number)?;
            let entries = page.entries.as_ref();
            if !entries.get(in_page).is_some_and(|entry| {
                entry.ordinal == ordinal
                    && entry.record == last
                    && last.handle == round_handle(branch, ordinal)
            }) {
                return Err(StoreError::Corrupt(
                    "last committed round location disagrees with its index".into(),
                ));
            }
            if !retained && entries.len() > in_page + 1 {
                let evidence = required_evidence(dir, &self.name)?;
                let bytes = serde_json::to_vec(&RoundIndexPage {
                    format_version: page.format_version,
                    branch: page.branch,
                    page_number: page.page_number,
                    entries: &entries[..=in_page],
                })
                .map_err(|e| StoreError::Corrupt(format!("encode checked round page: {e}")))?;
                repair.page = Some((self.name.clone(), evidence, bytes));
            }
            self.set_name(branch, ArchiveArtifact::Segment(last.segment));
            let observed = required_evidence(dir, &self.name)?;
            let end = last
                .offset
                .checked_add(u64::from(last.frame_len))
                .ok_or_else(|| StoreError::Corrupt("round segment offset overflow".into()))?;
            if observed.len < end {
                return Err(StoreError::Corrupt(
                    "committed round segment is shorter than its index".into(),
                ));
            }
            if !retained && observed.len > end {
                repair.tail = Some(Truncation {
                    name: self.name.clone(),
                    observed,
                    end,
                });
            }
        }
        if !retained {
            for number in artifacts.pages.into_iter().filter(|&n| n >= page_count) {
                let name = page_name(branch, number);
                let evidence = required_evidence(dir, &name)?;
                repair.pages_to_remove.push((name, evidence));
            }
            for number in artifacts
                .segments
                .into_iter()
                .filter(|&n| proved.last_location.is_none_or(|last| n > last.segment))
            {
                let name = segment_name(branch, number);
                let evidence = required_evidence(dir, &name)?;
                repair.segments_to_remove.push((name, evidence));
            }
        }
        repair
            .pages_to_remove
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        repair
            .segments_to_remove
            .sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let has_repair = repair.head.is_some()
            || repair.page.is_some()
            || repair.tail.is_some()
            || !repair.pages_to_remove.is_empty()
            || !repair.segments_to_remove.is_empty();
        Ok((advance, has_repair.then_some(repair)))
    }
}

struct InlinePageEntries {
    entries: [RoundIndexEntry; RoundIndexPage::MAX_ENTRIES],
    len: usize,
}

impl AsRef<[RoundIndexEntry]> for InlinePageEntries {
    fn as_ref(&self) -> &[RoundIndexEntry] {
        &self.entries[..self.len]
    }
}

impl<'de> Deserialize<'de> for InlinePageEntries {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct EntriesVisitor;

        impl<'de> serde::de::Visitor<'de> for EntriesVisitor {
            type Value = InlinePageEntries;

            fn expecting(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                fmt.write_str("a bounded sequence of round index entries")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                const EMPTY_ENTRY: RoundIndexEntry = RoundIndexEntry {
                    ordinal: 0,
                    record: RecordLocation {
                        handle: RecordHandle([0; 16]),
                        segment: 0,
                        offset: 0,
                        frame_len: 0,
                        digest: [0; 16],
                    },
                };
                let mut page = InlinePageEntries {
                    entries: [EMPTY_ENTRY; RoundIndexPage::MAX_ENTRIES],
                    len: 0,
                };
                while let Some(entry) = seq.next_element()? {
                    let slot = page
                        .entries
                        .get_mut(page.len)
                        .ok_or_else(|| serde::de::Error::invalid_length(page.len + 1, &self))?;
                    *slot = entry;
                    page.len += 1;
                }
                Ok(page)
            }
        }
        de.deserialize_seq(EntriesVisitor)
    }
}

fn required_evidence(dir: &openat::Dir, name: &str) -> Result<FileEvidence, StoreError> {
    let file = inspect_file(dir, name)?
        .ok_or_else(|| StoreError::Corrupt(format!("round artifact {name} is missing")))?;
    FileEvidence::read(&file)
}

fn audit_branch(
    dir: &openat::Dir,
    branch: RecordHandle,
    proved: &RoundFrontier,
) -> Result<(), StoreError> {
    let mut audited = RoundFrontier::default();
    let page_size = RoundIndexPage::MAX_ENTRIES as u64;
    for number in 0..proved.round_count.div_ceil(page_size) {
        let remaining = proved.round_count - audited.round_count;
        let page = read_page(dir, branch, number, remaining.min(page_size) as usize)?;
        for entry in page.entries {
            let ordinal = audited.round_count;
            if entry.ordinal != ordinal || entry.record.handle != round_handle(branch, ordinal) {
                return Err(StoreError::Corrupt(
                    "committed round index identity disagrees with its ordinal".into(),
                ));
            }
            read_payload_at(dir, branch, ordinal, entry.record)?;
            crate::session::records::advance_round_frontier(branch, &mut audited, entry.record)?;
        }
    }
    if &audited != proved {
        return Err(StoreError::Corrupt(
            "audited round archive disagrees with its proved frontier".into(),
        ));
    }
    Ok(())
}

pub(in crate::session) fn reconcile_branch(
    dir: &openat::Dir,
    repair: BranchRepair,
) -> Result<(), StoreError> {
    let tail_changed = repair.page.is_some() || repair.tail.is_some();
    if let Some((name, evidence, bytes)) = repair.page {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        crate::session::snapshot::round_index::publish_round_index_page(dir, &name, &bytes)?;
    }
    for (name, evidence) in repair.pages_to_remove {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        unlink_artifact(dir, &name)?;
    }
    if let Some(tail) = repair.tail {
        tail.apply(dir)?;
    }
    for (name, evidence) in repair.segments_to_remove {
        let _file = evidence.open_checked(dir, &name, libc::O_RDONLY)?;
        unlink_artifact(dir, &name)?;
    }
    if let Some(mut head) = repair.head {
        let mut files = ProbeFiles {
            dir,
            branch: head.branch,
            name: &mut String::new(),
        };
        if tail_changed && !files.refresh_tail(&mut head.probe, &head.frontier)? {
            return Err(files.missing());
        }
        publish_head(dir, &head)?;
    }
    Ok(())
}

fn unlink_artifact(dir: &openat::Dir, name: &str) -> Result<bool, StoreError> {
    let parent = dir
        .open_file(".")
        .map_err(|_| StoreError::Io("open round archive directory failed".into()))?;
    let name = std::ffi::CString::new(name)
        .map_err(|_| StoreError::Corrupt("round archive name contains NUL".into()))?;
    let result =
        unsafe { libc::unlinkat(std::os::fd::AsRawFd::as_raw_fd(&parent), name.as_ptr(), 0) };
    if result == 0 {
        sync_parent(dir)?;
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    if error.kind() == std::io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(StoreError::Io(
            "remove unreferenced round artifact failed".into(),
        ))
    }
}

fn sync_parent(dir: &openat::Dir) -> Result<(), StoreError> {
    let parent = dir
        .open_file(".")
        .map_err(|_| StoreError::InstalledDurabilityUnknown)?;
    if unsafe { libc::fsync(std::os::fd::AsRawFd::as_raw_fd(&parent)) } != 0 {
        return Err(StoreError::InstalledDurabilityUnknown);
    }
    Ok(())
}

fn encode_round_frame(
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    chunk_index: u32,
    chunk_count: u32,
    payload: &[u8],
) -> Result<Vec<u8>, StoreError> {
    if payload.len() > MAX_ROUND_CHUNK_BYTES
        || chunk_count == 0
        || (chunk_index != DESCRIPTOR_CHUNK_INDEX && chunk_index >= chunk_count)
        || (chunk_index == DESCRIPTOR_CHUNK_INDEX && chunk_count < 2)
    {
        return Err(StoreError::Invalid(
            "round frame chunk metadata is invalid".into(),
        ));
    }
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| StoreError::Invalid("round payload exceeds its frame limit".into()))?;
    let mut frame = Vec::with_capacity(ROUND_HEADER_LEN + payload.len() + ROUND_DIGEST_LEN);
    frame.extend_from_slice(ROUND_MAGIC);
    frame.extend_from_slice(&ROUND_FRAME_VERSION.to_le_bytes());
    frame.extend_from_slice(&branch.0);
    frame.extend_from_slice(&ordinal.to_le_bytes());
    frame.extend_from_slice(&handle.0);
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&chunk_index.to_le_bytes());
    frame.extend_from_slice(&chunk_count.to_le_bytes());
    frame.extend_from_slice(payload);
    let digest = digest_prefix(&frame);
    frame.extend_from_slice(&digest);
    Ok(frame)
}

fn decode_round_frame(
    frame: &[u8],
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<DecodedRoundFrame, StoreError> {
    if frame.len() < ROUND_HEADER_LEN + ROUND_DIGEST_LEN
        || frame.len() > MAX_ROUND_FRAME_BYTES
        || &frame[..8] != ROUND_MAGIC
        || u32::from_le_bytes(frame[8..12].try_into().expect("fixed round header"))
            != ROUND_FRAME_VERSION
        || frame[12..28] != branch.0
        || u64::from_le_bytes(frame[28..36].try_into().expect("fixed round header")) != ordinal
        || frame[36..52] != location.handle.0
    {
        return Err(StoreError::Corrupt(
            "indexed round frame header is invalid".into(),
        ));
    }
    let payload_len =
        u32::from_le_bytes(frame[52..56].try_into().expect("fixed round header")) as usize;
    let chunk_index = u32::from_le_bytes(frame[56..60].try_into().expect("fixed round header"));
    let chunk_count = u32::from_le_bytes(frame[60..64].try_into().expect("fixed round header"));
    let expected_len = ROUND_HEADER_LEN
        .checked_add(payload_len)
        .and_then(|length| length.checked_add(ROUND_DIGEST_LEN))
        .ok_or_else(|| StoreError::Corrupt("round frame length overflow".into()))?;
    if payload_len > MAX_ROUND_CHUNK_BYTES
        || chunk_count == 0
        || chunk_count as usize > MAX_ROUND_CHUNKS
        || (chunk_index != DESCRIPTOR_CHUNK_INDEX && chunk_index >= chunk_count)
        || (chunk_index == DESCRIPTOR_CHUNK_INDEX && chunk_count < 2)
        || expected_len != frame.len()
        || expected_len != location.frame_len as usize
    {
        return Err(StoreError::Corrupt(
            "indexed round frame length or chunk metadata is invalid".into(),
        ));
    }
    let digest = digest_prefix(&frame[..frame.len() - ROUND_DIGEST_LEN]);
    if frame[frame.len() - ROUND_DIGEST_LEN..] != digest || digest != location.digest {
        return Err(StoreError::Corrupt(
            "indexed round frame digest mismatch".into(),
        ));
    }
    Ok(DecodedRoundFrame {
        chunk_index,
        chunk_count,
        payload: frame[ROUND_HEADER_LEN..ROUND_HEADER_LEN + payload_len].to_vec(),
    })
}

fn digest_prefix(bytes: &[u8]) -> [u8; ROUND_DIGEST_LEN] {
    let digest = Sha256::digest(bytes);
    let mut prefix = [0; ROUND_DIGEST_LEN];
    prefix.copy_from_slice(&digest[..ROUND_DIGEST_LEN]);
    prefix
}

struct BranchHex([u8; 32]);

impl std::fmt::Display for BranchHex {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.write_str(std::str::from_utf8(&self.0).expect("hex is ASCII"))
    }
}

fn branch_hex(branch: RecordHandle) -> BranchHex {
    let alphabet = b"0123456789abcdef";
    let mut hex = [0; 32];
    for (pair, byte) in hex.as_chunks_mut::<2>().0.iter_mut().zip(branch.0) {
        pair[0] = alphabet[usize::from(byte >> 4)];
        pair[1] = alphabet[usize::from(byte & 15)];
    }
    BranchHex(hex)
}

#[derive(Clone, Copy)]
enum ArchiveArtifact {
    Head,
    Page(u64),
    Segment(u32),
}

impl ArchiveArtifact {
    fn name(self, branch: RecordHandle) -> ArchiveName {
        ArchiveName(self, branch_hex(branch))
    }
}

struct ArchiveName(ArchiveArtifact, BranchHex);

impl std::fmt::Display for ArchiveName {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hex = &self.1;
        match self.0 {
            ArchiveArtifact::Head => write!(fmt, "round-index-{hex}-head.json"),
            ArchiveArtifact::Page(page) => write!(fmt, "round-index-{hex}-p{page:016x}.json"),
            ArchiveArtifact::Segment(segment) => write!(fmt, "round-data-{hex}-s{segment:08x}.dat"),
        }
    }
}

fn head_name(branch: RecordHandle) -> String {
    ArchiveArtifact::Head.name(branch).to_string()
}

fn page_name(branch: RecordHandle, page: u64) -> String {
    ArchiveArtifact::Page(page).name(branch).to_string()
}

fn segment_name(branch: RecordHandle, segment: u32) -> String {
    ArchiveArtifact::Segment(segment).name(branch).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir() -> (tempfile::TempDir, openat::Dir) {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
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
            180,
            true,
        )
        .unwrap();
        let second = append_round_with_segment_limit(
            &dir,
            branch,
            1,
            RecordHandle([2; 16]),
            &[2; 96],
            180,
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
        let frame = encode_round_frame(
            RecordHandle([0x35; 16]),
            0,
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
        let descriptor = read_round_frame(&dir, branch, 0, location).unwrap();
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
        let frame = encode_round_frame(branch, 0, handle, 0, 3, first_chunk).unwrap();
        let first_location = frame_location(handle, 0, 0, &frame).unwrap();
        append_segment_frame(&dir, branch, &first_location, &frame, true).unwrap();

        let location = append_round(&dir, branch, 0, handle, &payload).unwrap();
        assert_eq!(read_round(&dir, branch, 0).unwrap().unwrap(), payload);
        assert_eq!(
            read_round_frame(&dir, branch, 0, location)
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
        let descriptor_frame = read_round_frame(&dir, branch, 0, location).unwrap();
        let descriptor: RoundDescriptor =
            serde_json::from_slice(&descriptor_frame.payload).unwrap();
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
        let limit = (ROUND_HEADER_LEN + payload.len() + ROUND_DIGEST_LEN - 1) as u64;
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
            65_650,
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
        let frame = encode_round_frame(branch, 0, handle, 0, 1, payload).unwrap();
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
            crate::session::open_regular_at(&dir, &segment_name(branch, 0), libc::O_RDONLY, 0)
                .unwrap();
        assert_eq!(segment.metadata().unwrap().len(), frame.len() as u64);
    }

    #[test]
    fn published_page_without_head_is_recovered_idempotently() {
        let (_root, dir) = test_dir();
        let branch = RecordHandle([0x45; 16]);
        let handle = RecordHandle([0x22; 16]);
        let payload = b"page precedes branch head";
        let frame = encode_round_frame(branch, 0, handle, 0, 1, payload).unwrap();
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
}
