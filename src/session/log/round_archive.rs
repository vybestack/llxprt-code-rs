//! Immutable bounded round payload frames with a copy-on-write branch/round index.
//!
//! Writers must hold the session writer lock.
use super::*;
use crate::session::payload_crypto::{PayloadKey, PayloadWriter, NONCE_LEN, TAG_LEN};
use crate::session::records::{
    RecordHandle, RecordLocation, RoundFrontier, RoundIndexEntry, RoundIndexPage,
};
use crate::session::snapshot::recovery::{inspect_file, FileEvidence, Truncation};
use serde::{Deserialize, Serialize};

mod probe;
mod recovery;
use probe::{ProbeFiles, RoundProbe};
use recovery::sync_parent;
pub(in crate::session) use recovery::{
    audit_branch, reconcile_branch, stage_artifacts, BranchInspection, BranchRepair,
};

const ROUND_MAGIC: &[u8; 8] = b"LLXRR011";
const ROUND_FRAME_VERSION: u32 = 11;
const ROUND_HEADER_LEN: usize = 76 + NONCE_LEN;
const ROUND_DIGEST_LEN: usize = 16;
const MAX_ROUND_CHUNK_BYTES: usize = 64 * 1024;
const MAX_ROUND_VALUE_BYTES: usize = crate::session::MAX_SESSION_BYTES + 1024 * 1024;
const MAX_ROUND_CHUNKS: usize = MAX_ROUND_VALUE_BYTES.div_ceil(MAX_ROUND_CHUNK_BYTES);
const DESCRIPTOR_CHUNK_INDEX: u32 = u32::MAX;
const MAX_ROUND_FRAME_BYTES: usize = round_frame_len(MAX_ROUND_CHUNK_BYTES);
const ROUND_PURPOSE: &[u8] = b"llxprt round archive v11";

const fn round_frame_len(payload: usize) -> usize {
    ROUND_HEADER_LEN + payload + TAG_LEN + ROUND_DIGEST_LEN
}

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
fn append_round(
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

mod staging;
use staging::append_round_with_segment_limit;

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

#[cfg(test)]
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
    let key = PayloadKey::open_existing(dir, ROUND_PURPOSE)?;
    let frame = read_round_frame(dir, &key, branch, ordinal, location)?;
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
        let decoded = read_round_frame(dir, &key, branch, ordinal, chunk)?;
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
    key: &PayloadKey,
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
    crate::telemetry::store_io::artifact("round-segment", frame.len(), false);
    decode_round_frame(key, frame, branch, ordinal, location)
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

#[derive(Clone, Copy)]
struct FrameIdentity {
    branch: RecordHandle,
    ordinal: u64,
    handle: RecordHandle,
    segment: u32,
    offset: u64,
}

fn encode_round_frame(
    writer: &mut PayloadWriter,
    identity: FrameIdentity,
    chunk_index: u32,
    chunk_count: u32,
    payload: &[u8],
) -> Result<Vec<u8>, StoreError> {
    assert!(payload.len() <= MAX_ROUND_CHUNK_BYTES);
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| StoreError::Invalid("round payload exceeds its frame limit".into()))?;
    let mut frame = Vec::with_capacity(round_frame_len(payload.len()));
    frame.extend_from_slice(ROUND_MAGIC);
    frame.extend_from_slice(&ROUND_FRAME_VERSION.to_le_bytes());
    frame.extend_from_slice(&identity.branch.0);
    frame.extend_from_slice(&identity.ordinal.to_le_bytes());
    frame.extend_from_slice(&identity.handle.0);
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&chunk_index.to_le_bytes());
    frame.extend_from_slice(&chunk_count.to_le_bytes());
    frame.extend_from_slice(&identity.segment.to_le_bytes());
    frame.extend_from_slice(&identity.offset.to_le_bytes());
    frame.extend_from_slice(&[0; NONCE_LEN]);
    frame.extend_from_slice(payload);
    let (header, body) = frame.split_at_mut(ROUND_HEADER_LEN);
    let tag = writer.seal(header, body)?;
    frame.extend_from_slice(&tag);
    let digest = digest_prefix(&frame);
    frame.extend_from_slice(&digest);
    Ok(frame)
}

fn decode_round_frame(
    key: &PayloadKey,
    mut frame: Vec<u8>,
    branch: RecordHandle,
    ordinal: u64,
    location: RecordLocation,
) -> Result<DecodedRoundFrame, StoreError> {
    if frame.len() < round_frame_len(0)
        || frame.len() > MAX_ROUND_FRAME_BYTES
        || &frame[..8] != ROUND_MAGIC
        || u32::from_le_bytes(frame[8..12].try_into().expect("fixed round header"))
            != ROUND_FRAME_VERSION
        || frame[12..28] != branch.0
        || u64::from_le_bytes(frame[28..36].try_into().expect("fixed round header")) != ordinal
        || frame[36..52] != location.handle.0
        || frame[64..68] != location.segment.to_le_bytes()
        || frame[68..76] != location.offset.to_le_bytes()
    {
        return Err(StoreError::Corrupt(
            "indexed round frame header is invalid".into(),
        ));
    }
    let payload_len =
        u32::from_le_bytes(frame[52..56].try_into().expect("fixed round header")) as usize;
    let chunk_index = u32::from_le_bytes(frame[56..60].try_into().expect("fixed round header"));
    let chunk_count = u32::from_le_bytes(frame[60..64].try_into().expect("fixed round header"));
    let expected_len = round_frame_len(payload_len);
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
    let trailer = frame.len() - ROUND_DIGEST_LEN;
    let (header, sealed) = frame[..trailer].split_at_mut(ROUND_HEADER_LEN);
    key.open(header, sealed)?;
    frame.copy_within(ROUND_HEADER_LEN..ROUND_HEADER_LEN + payload_len, 0);
    frame.truncate(payload_len);
    Ok(DecodedRoundFrame {
        chunk_index,
        chunk_count,
        payload: frame,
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
mod tests;
