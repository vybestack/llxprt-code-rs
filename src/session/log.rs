//! Framed append-only transaction encoding and segment I/O.

use serde::{Deserialize, Serialize};

use super::*;
use sha2::{Digest as _, Sha256};
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::MetadataExt as _;

pub(super) const FORMAT_VERSION: u32 = 1;
pub(super) const SEGMENT_BYTE_THRESHOLD: u64 = 256 * 1024;
pub(super) const EVENT_THRESHOLD: u64 = 128;
const MAGIC: &[u8; 8] = b"LLXLOG01";
const HEADER_LEN: usize = 56;
pub(super) const DIGEST_LEN: usize = 16;
const MAX_FRAME_PAYLOAD: usize = MAX_SESSION_BYTES + 1024 * 1024;

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncPoint {
    Append,
    RecoverySync,
    AfterRecoverySync,
}

#[cfg(test)]
type SyncHook = (SyncPoint, Box<dyn FnOnce() -> std::io::Result<()>>);

#[cfg(test)]
thread_local! {
    static SYNC_HOOK: std::cell::RefCell<Option<SyncHook>> = const { std::cell::RefCell::new(None) };
    static RECOVERY_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) struct SyncHookGuard(Option<SyncHook>);

#[cfg(test)]
impl SyncHookGuard {
    pub(super) fn install(
        point: SyncPoint,
        callback: impl FnOnce() -> std::io::Result<()> + 'static,
    ) -> Self {
        Self(SYNC_HOOK.with(|hook| hook.replace(Some((point, Box::new(callback))))))
    }
}

#[cfg(test)]
impl Drop for SyncHookGuard {
    fn drop(&mut self) {
        SYNC_HOOK.with(|hook| hook.replace(self.0.take()));
    }
}

#[cfg(test)]
pub(super) struct AppendSyncFailureGuard {
    _hook: SyncHookGuard,
}

#[cfg(test)]
impl AppendSyncFailureGuard {
    pub(super) fn install() -> Self {
        Self {
            _hook: SyncHookGuard::install(SyncPoint::Append, || {
                Err(std::io::Error::other("injected append sync error"))
            }),
        }
    }
}

#[cfg(test)]
pub(super) fn recovery_sync_calls() -> usize {
    RECOVERY_SYNCS.with(std::cell::Cell::get)
}

#[cfg(test)]
fn run_sync_hook(point: SyncPoint) -> std::io::Result<()> {
    if point == SyncPoint::RecoverySync {
        RECOVERY_SYNCS.with(|calls| calls.set(calls.get() + 1));
    }
    let callback = SYNC_HOOK.with(|hook| {
        let mut hook = hook.borrow_mut();
        if hook
            .as_ref()
            .is_some_and(|(expected, _)| *expected == point)
        {
            hook.take().map(|(_, callback)| callback)
        } else {
            None
        }
    });
    callback.map_or(Ok(()), |callback| callback())
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct EventBatch {
    pub txn_id: String,
    pub events: Vec<Event>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Event {
    Commit {
        change: Box<snapshot::transaction::Change>,
        authentication: pages::Id,
    },
    Provider {
        branch_id: String,
        owner: String,
        command: crate::context_gateway::Command,
    },
    RenderContract {
        branch_id: String,
        owner: String,
        publication: crate::context_gateway::RenderPublication,
    },
    Telemetry {
        branch_id: String,
        owner: String,
        telemetry: Box<crate::telemetry::Telemetry>,
    },
    BranchReserved {
        cwd: Option<String>,
        cwd_dev: u64,
        cwd_ino: u64,
        branch: Box<BranchRecord>,
        next_branch_seq: u64,
    },
    BranchReclaimed {
        branch_id: String,
        prompt: String,
        owner: String,
        reserved_at: u64,
        lease_expiry: u64,
    },
    StreamRetry {
        branch_id: String,
        owner: String,
        record: StreamRetryRecord,
    },
    LeaseRenewed {
        branch_id: String,
        owner: String,
        lease_expiry: u64,
    },
    Checkpoint {
        branch_id: String,
        owner: String,
        rounds: Vec<RoundRecord>,
        lease_expiry: u64,
    },
    BranchCompleted {
        branch_id: String,
        owner: String,
        rounds: Vec<RoundRecord>,
        summary: String,
    },
    BranchFailed {
        branch_id: String,
        owner: String,
        rounds: Vec<RoundRecord>,
        error: String,
    },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct RoundReference {
    pub branch_id: String,
    pub branch: crate::session::records::RecordHandle,
    pub ordinal: u64,
    pub location: crate::session::records::RecordLocation,
}

pub(super) struct EncodedFrame {
    pub bytes: Vec<u8>,
    pub digest: [u8; DIGEST_LEN],
    #[cfg(test)]
    pub batch: EventBatch,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ReplayCursor {
    pub seq: u64,
    pub offset: u64,
    pub digest: [u8; DIGEST_LEN],
    pub events: u64,
}

#[cfg(test)]
pub(super) struct ReplayResult {
    pub cursor: ReplayCursor,
    pub repaired_tail: bool,
}

#[derive(Debug)]
pub(super) enum ReplayError {
    Candidate(StoreError),
    Sidecar(StoreError),
}

impl From<StoreError> for ReplayError {
    fn from(error: StoreError) -> Self {
        Self::Candidate(error)
    }
}

impl ReplayError {
    pub fn into_store(self) -> StoreError {
        match self {
            Self::Candidate(error) | Self::Sidecar(error) => error,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(super) enum SidecarAdvance {
    Round {
        reference: RoundReference,
        before: records::RoundFrontier,
        after: records::RoundFrontier,
    },
    Ledger {
        reference: provider_turn::ledger::LedgerReference,
        before: records::LedgerFrontier,
        after: records::LedgerFrontier,
    },
}

#[derive(PartialEq, Eq)]
pub(super) struct ReplayFrame {
    pub end: ReplayCursor,
    pub advances: Vec<SidecarAdvance>,
}

#[derive(PartialEq, Eq)]
pub(super) struct ReplayScan {
    pub cursor: ReplayCursor,
    pub observed_len: u64,
    pub short_tail_at: Option<u64>,
    pub frames: Vec<ReplayFrame>,
}

impl ReplayScan {
    pub fn at_cursor(cursor: ReplayCursor, observed_len: u64) -> Self {
        Self {
            cursor,
            observed_len,
            short_tail_at: None,
            frames: Vec::new(),
        }
    }
}

pub(super) fn full_digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

pub(super) fn digest_prefix(bytes: &[u8]) -> [u8; DIGEST_LEN] {
    let digest = Sha256::digest(bytes);
    let mut out = [0; DIGEST_LEN];
    out.copy_from_slice(&digest[..DIGEST_LEN]);
    out
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 15) as usize] as char);
    }
    out
}

fn txn_id(events: &[Event]) -> Result<String, StoreError> {
    let bytes = serde_json::to_vec(events)
        .map_err(|error| StoreError::Corrupt(format!("serialize transaction: {error}")))?;
    Ok(hex(&Sha256::digest(bytes)[..16]))
}

pub(super) fn encode_frame(
    seq: u64,
    previous: [u8; DIGEST_LEN],
    events: &[Event],
) -> Result<EncodedFrame, StoreError> {
    let txn_id = txn_id(events)?;
    let batch = EventBatch {
        txn_id: txn_id.clone(),
        events: events.to_vec(),
    };
    let payload = serde_json::to_vec(&batch)
        .map_err(|error| StoreError::Corrupt(format!("serialize transaction: {error}")))?;
    if payload.len() > MAX_FRAME_PAYLOAD {
        return Err(StoreError::Invalid(
            "session transaction exceeds the frame byte cap".into(),
        ));
    }
    let payload_len = u32::try_from(payload.len()).map_err(|_| {
        StoreError::Invalid("session transaction exceeds the frame byte cap".into())
    })?;

    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    header.extend_from_slice(&payload_len.to_le_bytes());
    header.extend_from_slice(&seq.to_le_bytes());
    let txn_bytes = Sha256::digest(txn_id.as_bytes());
    header.extend_from_slice(&txn_bytes[..16]);
    header.extend_from_slice(&previous);
    debug_assert_eq!(header.len(), HEADER_LEN);
    let mut bytes = header;
    bytes.extend_from_slice(&payload);
    let digest = digest_prefix(&bytes);
    bytes.extend_from_slice(&digest);
    Ok(EncodedFrame {
        bytes,
        digest,
        #[cfg(test)]
        batch,
    })
}

#[cfg(test)]
pub(super) fn validate_complete_frame(
    bytes: &[u8],
    cursor: &ReplayCursor,
) -> Result<(), StoreError> {
    if bytes.len() < HEADER_LEN + DIGEST_LEN {
        return Err(corrupt("test frame is incomplete"));
    }
    let payload_len = validate_header(&bytes[..HEADER_LEN], cursor)?;
    if bytes.len() != HEADER_LEN + payload_len + DIGEST_LEN {
        return Err(corrupt("test frame length is incomplete"));
    }
    validate_frame(bytes, payload_len)?;
    decode_batch(bytes, payload_len, &bytes[..HEADER_LEN])?;
    Ok(())
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("fixed frame header"))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("fixed frame header"))
}

fn corrupt(message: &str) -> StoreError {
    StoreError::Corrupt(message.to_string())
}

#[cfg(test)]
pub(super) fn replay_from(
    file: &mut std::fs::File,
    state: &mut SessionState,
    cursor: ReplayCursor,
    permit_tail_repair: bool,
) -> Result<ReplayResult, StoreError> {
    replay_read_mode(file, state, cursor, permit_tail_repair, true)
}

#[cfg(test)]
pub(super) fn replay_read_mode(
    file: &mut std::fs::File,
    state: &mut SessionState,
    cursor: ReplayCursor,
    permit_tail_repair: bool,
    writable: bool,
) -> Result<ReplayResult, StoreError> {
    let scan = scan_inner(None, file, state, cursor, permit_tail_repair)
        .map_err(ReplayError::into_store)?;
    let repaired_tail = if let (true, Some(at)) = (writable, scan.short_tail_at) {
        repair_tail(file, at)?;
        true
    } else {
        false
    };
    Ok(ReplayResult {
        cursor: scan.cursor,
        repaired_tail,
    })
}

pub(super) fn scan(
    dir: &openat::Dir,
    file: &mut std::fs::File,
    state: &mut SessionState,
    frontier: &mut records::SidecarFrontier,
    cursor: ReplayCursor,
    active: bool,
) -> Result<ReplayScan, ReplayError> {
    scan_inner(Some((dir, frontier)), file, state, cursor, active)
}

fn scan_inner(
    mut sidecars: Option<(&openat::Dir, &mut records::SidecarFrontier)>,
    file: &mut std::fs::File,
    state: &mut SessionState,
    mut cursor: ReplayCursor,
    active: bool,
) -> Result<ReplayScan, ReplayError> {
    let file_len = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect session segment failed".into()))?
        .len();
    if cursor.offset > file_len {
        return Err(corrupt("session segment shrank").into());
    }
    let remaining = file_len - cursor.offset;
    if remaining > max_replay_bytes() || (sidecars.is_some() && file_len > SEGMENT_BYTE_THRESHOLD) {
        return Err(corrupt("active session segment exceeds replay bound").into());
    }
    file.seek(std::io::SeekFrom::Start(cursor.offset))
        .map_err(|_| StoreError::Io("seek session segment failed".into()))?;

    let mut scan = ReplayScan::at_cursor(cursor, file_len);
    let mut segment_bytes_read = 0usize;
    while cursor.offset < file_len {
        if sidecars.is_some() && cursor.events >= EVENT_THRESHOLD {
            return Err(corrupt("journal replay transaction limit").into());
        }
        let frame_offset = cursor.offset;
        let available = file_len - frame_offset;
        let Some(frame) = read_scanned_frame(file, &cursor, available, &mut segment_bytes_read)?
        else {
            scan.short_tail_at = Some(short_tail(frame_offset, active)?);
            break;
        };
        let ScannedFrame {
            header,
            batch,
            digest,
            len: frame_len_u64,
        } = frame;
        let sequence = u64_at(&header, 16);
        let previous_digest: [u8; DIGEST_LEN] = header[40..56]
            .try_into()
            .expect("fixed session frame header");
        let advances =
            apply_scanned_frame(&mut sidecars, state, &batch, sequence, previous_digest)?;
        cursor.seq = sequence;
        cursor.digest = digest;
        cursor.events = cursor
            .events
            .checked_add(1)
            .ok_or_else(|| corrupt("session event count overflow"))?;
        cursor.offset = frame_offset
            .checked_add(frame_len_u64)
            .ok_or_else(|| corrupt("session segment offset overflow"))?;
        if active || !advances.is_empty() {
            scan.frames.push(ReplayFrame {
                end: cursor,
                advances,
            });
        }
    }
    crate::telemetry::store_io::artifact("segment.log", segment_bytes_read, false);
    if let Some((dir, frontier)) = sidecars {
        if let Some(id) = frontier.root.control {
            let header: SessionState =
                pages::open(dir, &id, 128 * 1024).map_err(ReplayError::Sidecar)?;
            if header.session_id != state.session_id {
                return Err(ReplayError::Sidecar(pages::corrupt()));
            }
            *state = header;
        }
    }
    state.validate()?;
    scan.cursor = cursor;
    Ok(scan)
}

struct ScannedFrame {
    header: [u8; HEADER_LEN],
    batch: EventBatch,
    digest: [u8; DIGEST_LEN],
    len: u64,
}

fn read_scanned_frame(
    file: &mut std::fs::File,
    cursor: &ReplayCursor,
    available: u64,
    segment_bytes_read: &mut usize,
) -> Result<Option<ScannedFrame>, ReplayError> {
    let mut header = [0; HEADER_LEN];
    let header_read = read_at_most(file, &mut header)?;
    *segment_bytes_read = segment_bytes_read.saturating_add(header_read);
    if header_read < HEADER_LEN {
        validate_partial_header(&header[..header_read], cursor)?;
        return Ok(None);
    }

    let payload_len = validate_header(&header, cursor)?;
    let frame_len = HEADER_LEN
        .checked_add(payload_len)
        .and_then(|value| value.checked_add(DIGEST_LEN))
        .ok_or_else(|| corrupt("session frame length overflow"))?;
    let frame_len_u64 =
        u64::try_from(frame_len).map_err(|_| corrupt("session frame length overflow"))?;
    if available < frame_len_u64 {
        let mut remaining = available as usize - HEADER_LEN;
        let mut buffer = [0; 8192];
        while remaining != 0 {
            let chunk = remaining.min(buffer.len());
            let read = read_at_most(file, &mut buffer[..chunk])?;
            *segment_bytes_read += read;
            remaining -= read;
            if read < chunk {
                break;
            }
        }
        return Ok(None);
    }

    let body_len = frame_len - HEADER_LEN;
    let mut frame = vec![0; frame_len];
    frame[..HEADER_LEN].copy_from_slice(&header);
    let body_read = read_at_most(file, &mut frame[HEADER_LEN..])?;
    *segment_bytes_read = segment_bytes_read.saturating_add(body_read);
    if body_read < body_len {
        return Ok(None);
    }
    let digest = validate_frame(&frame, payload_len)?;
    let batch = decode_batch(&frame, payload_len, &header)?;
    Ok(Some(ScannedFrame {
        header,
        batch,
        digest,
        len: frame_len_u64,
    }))
}

fn apply_scanned_frame(
    sidecars: &mut Option<(&openat::Dir, &mut records::SidecarFrontier)>,
    state: &mut SessionState,
    batch: &EventBatch,
    sequence: u64,
    previous_digest: [u8; DIGEST_LEN],
) -> Result<Vec<SidecarAdvance>, ReplayError> {
    let advances = if let Some((dir, frontier)) = sidecars {
        snapshot::transaction::replay(dir, state, frontier, batch, sequence, previous_digest)
            .map_err(ReplayError::Sidecar)?
    } else {
        if matches!(
            batch.events.first(),
            Some(Event::Commit { .. } | Event::Provider { .. })
        ) {
            return Err(corrupt("indexed event replay requires its sidecar directory").into());
        }
        super::replay::apply_batch(state, batch)?;
        Vec::new()
    };
    Ok(advances)
}

pub(super) const fn max_replay_bytes() -> u64 {
    SEGMENT_BYTE_THRESHOLD
        .saturating_add(MAX_FRAME_PAYLOAD as u64)
        .saturating_add((HEADER_LEN + DIGEST_LEN) as u64)
}

fn read_at_most(file: &mut std::fs::File, buffer: &mut [u8]) -> Result<usize, StoreError> {
    let mut read = 0;
    while read < buffer.len() {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(StoreError::Io("read session segment failed".into())),
        }
    }
    Ok(read)
}

fn short_tail(frame_offset: u64, active: bool) -> Result<u64, StoreError> {
    if active {
        Ok(frame_offset)
    } else {
        Err(corrupt("retained session segment has an incomplete frame"))
    }
}

fn validate_partial_header(header: &[u8], cursor: &ReplayCursor) -> Result<(), StoreError> {
    let sequence = cursor
        .seq
        .checked_add(1)
        .ok_or_else(|| corrupt("session sequence overflow"))?;
    for (offset, expected) in [
        (0, MAGIC.as_slice()),
        (8, &FORMAT_VERSION.to_le_bytes()),
        (16, &sequence.to_le_bytes()),
        (40, &cursor.digest),
    ] {
        let len = header.len().saturating_sub(offset).min(expected.len());
        if len != 0 && header[offset..offset + len] != expected[..len] {
            return Err(corrupt("garbage follows the final session frame"));
        }
    }
    if header.len() >= 16 && u32_at(header, 12) as usize > MAX_FRAME_PAYLOAD {
        return Err(corrupt("session frame exceeds its byte cap"));
    }
    Ok(())
}

fn validate_header(header: &[u8], cursor: &ReplayCursor) -> Result<usize, StoreError> {
    if &header[..8] != MAGIC {
        return Err(corrupt("session frame has invalid magic"));
    }
    if u32_at(header, 8) != FORMAT_VERSION {
        return Err(corrupt("unsupported session frame version"));
    }
    let payload_len = u32_at(header, 12) as usize;
    if payload_len > MAX_FRAME_PAYLOAD {
        return Err(corrupt("session frame exceeds its byte cap"));
    }
    let expected_seq = cursor
        .seq
        .checked_add(1)
        .ok_or_else(|| corrupt("session sequence overflow"))?;
    if u64_at(header, 16) != expected_seq {
        return Err(corrupt("session frame sequence is not contiguous"));
    }
    if header[40..56] != cursor.digest {
        return Err(corrupt("session frame digest chain is broken"));
    }
    Ok(payload_len)
}

fn validate_frame(frame: &[u8], payload_len: usize) -> Result<[u8; DIGEST_LEN], StoreError> {
    let digest = digest_prefix(&frame[..HEADER_LEN + payload_len]);
    if frame[HEADER_LEN + payload_len..] != digest {
        return Err(corrupt("session frame digest mismatch"));
    }
    Ok(digest)
}

fn decode_batch(frame: &[u8], payload_len: usize, header: &[u8]) -> Result<EventBatch, StoreError> {
    let batch: EventBatch = serde_json::from_slice(&frame[HEADER_LEN..HEADER_LEN + payload_len])
        .map_err(|_| corrupt("session frame payload is invalid"))?;
    let expected_txn = txn_id(&batch.events).map_err(|_| corrupt("invalid transaction"))?;
    if batch.txn_id != expected_txn {
        return Err(corrupt("session transaction id mismatch"));
    }
    let txn_bytes = Sha256::digest(batch.txn_id.as_bytes());
    if header[24..40] != txn_bytes[..16] {
        return Err(corrupt("session frame transaction header mismatch"));
    }
    Ok(batch)
}

pub(super) fn sync_for_recovery(file: &std::fs::File) -> Result<(), StoreError> {
    let sync = || {
        #[cfg(test)]
        run_sync_hook(SyncPoint::RecoverySync)?;
        file.sync_all()?;
        #[cfg(test)]
        run_sync_hook(SyncPoint::AfterRecoverySync)?;
        Ok::<(), std::io::Error>(())
    };
    sync().map_err(|error| {
        StoreError::Io(format!("sync active session segment for recovery: {error}"))
    })
}

pub(super) fn repair_tail(file: &std::fs::File, length: u64) -> Result<(), StoreError> {
    file.set_len(length)
        .map_err(|_| StoreError::Io("truncate incomplete session frame failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync repaired session segment failed".into()))
}

pub(super) fn append_frame(
    dir: &openat::Dir,
    name: &str,
    expected_offset: u64,
    frame: &EncodedFrame,
) -> Result<(), StoreError> {
    let mut file = super::open_regular_at(dir, name, libc::O_RDWR, 0)
        .map_err(|_| StoreError::Io("open active session segment failed".into()))?;
    let installed = super::open_regular_at(dir, name, libc::O_RDONLY, 0)
        .map_err(|_| StoreError::Io("verify active session segment failed".into()))?;
    if !super::same_file_identity(&file, &installed)?
        || file.metadata().map(|m| m.len()).ok() != Some(expected_offset)
    {
        return Err(StoreError::Io(
            "active session segment was replaced or changed".into(),
        ));
    }
    file.seek(std::io::SeekFrom::Start(expected_offset))
        .map_err(|_| StoreError::Io("seek active session segment failed".into()))?;
    file.write_all(&frame.bytes)
        .map_err(|_| StoreError::AppendDurabilityUnknown("write outcome is unknown".into()))?;
    crate::telemetry::store_io::artifact("segment.log", frame.bytes.len(), true);
    #[cfg(test)]
    run_sync_hook(SyncPoint::Append)
        .map_err(|_| StoreError::AppendDurabilityUnknown("append sync failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::AppendDurabilityUnknown("append sync failed".into()))?;
    let installed = super::open_regular_at(dir, name, libc::O_RDONLY, 0)
        .map_err(|_| StoreError::Io("verify appended session segment failed".into()))?;
    let expected_len = expected_offset
        .checked_add(frame.bytes.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("session segment length overflow".into()))?;
    let metadata = installed
        .metadata()
        .map_err(|_| StoreError::Io("inspect appended session segment failed".into()))?;
    if !super::same_file_identity(&file, &installed)? || metadata.len() != expected_len {
        return Err(StoreError::Io(
            "active session segment name was replaced".into(),
        ));
    }
    Ok(())
}

pub(super) fn identity(file: &std::fs::File) -> Result<(u64, u64), StoreError> {
    let metadata = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect session segment failed".into()))?;
    Ok((metadata.dev(), metadata.ino()))
}

pub(super) mod round_archive;

#[cfg(test)]
mod tests;
