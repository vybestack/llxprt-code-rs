//! Framed append-only transaction encoding and segment I/O.

use serde::{Deserialize, Serialize};

use super::*;
use sha2::{Digest as _, Sha256};
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::MetadataExt as _;

pub(super) const FORMAT_VERSION: u32 = 1;
pub(super) const SEGMENT_BYTE_THRESHOLD: u64 = 4 * 1024 * 1024;
pub(super) const EVENT_THRESHOLD: u64 = 1024;
const MAGIC: &[u8; 8] = b"LLXLOG01";
const HEADER_LEN: usize = 56;
pub(super) const DIGEST_LEN: usize = 16;
const MAX_FRAME_PAYLOAD: usize = MAX_SESSION_BYTES + 1024 * 1024;

#[cfg(test)]
thread_local! {
    static APPEND_SYNC_FAILURE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(super) struct AppendSyncFailureGuard(bool);

#[cfg(test)]
impl AppendSyncFailureGuard {
    pub(super) fn install() -> Self {
        Self(APPEND_SYNC_FAILURE.with(|failure| failure.replace(true)))
    }
}

#[cfg(test)]
impl Drop for AppendSyncFailureGuard {
    fn drop(&mut self) {
        APPEND_SYNC_FAILURE.with(|failure| failure.set(self.0));
    }
}

#[cfg(test)]
fn fail_append_sync() -> bool {
    APPEND_SYNC_FAILURE.with(|failure| failure.replace(false))
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct EventBatch {
    pub txn_id: String,
    pub events: Vec<Event>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Event {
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
    IndexedHistory {
        sequence: u64,
        previous_digest: [u8; DIGEST_LEN],
        round_references: Vec<RoundReference>,
        event: Box<Event>,
    },
    IndexedProvider {
        sequence: u64,
        previous_digest: [u8; DIGEST_LEN],
        ledger_reference: crate::session::provider_turn::ledger::LedgerReference,
        branch_id: String,
        owner: String,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct RoundReference {
    pub branch_id: String,
    pub branch: crate::session::records::RecordHandle,
    pub ordinal: u64,
    pub location: crate::session::records::RecordLocation,
}

pub(super) struct EncodedFrame {
    pub bytes: Vec<u8>,
    pub digest: [u8; DIGEST_LEN],
    pub batch: EventBatch,
}

pub(super) struct ReplayCursor {
    pub seq: u64,
    pub offset: u64,
    pub digest: [u8; DIGEST_LEN],
    pub events: u64,
}

pub(super) struct ReplayResult {
    pub cursor: ReplayCursor,
    pub repaired_tail: bool,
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
    replay_read_mode_inner(
        None,
        file,
        state,
        None,
        cursor,
        permit_tail_repair,
        writable,
        false,
    )
}

#[allow(dead_code)]
pub(super) fn replay_from_with_dir(
    dir: &openat::Dir,
    file: &mut std::fs::File,
    state: &mut SessionState,
    cursor: ReplayCursor,
    permit_tail_repair: bool,
) -> Result<ReplayResult, StoreError> {
    let mut frontier = crate::session::records::SidecarFrontier::empty(state);
    replay_read_mode_inner(
        Some(dir),
        file,
        state,
        Some(&mut frontier),
        cursor,
        permit_tail_repair,
        true,
        false,
    )
}

pub(super) fn replay_read_mode_with_dir(
    dir: &openat::Dir,
    file: &mut std::fs::File,
    state: &mut SessionState,
    frontier: &mut crate::session::records::SidecarFrontier,
    cursor: ReplayCursor,
    permit_tail_repair: bool,
    writable: bool,
) -> Result<ReplayResult, StoreError> {
    replay_read_mode_inner(
        Some(dir),
        file,
        state,
        Some(frontier),
        cursor,
        permit_tail_repair,
        writable,
        true,
    )
}
#[allow(clippy::too_many_arguments)]
fn replay_read_mode_inner(
    round_dir: Option<&openat::Dir>,
    file: &mut std::fs::File,
    state: &mut SessionState,
    mut frontier: Option<&mut crate::session::records::SidecarFrontier>,
    mut cursor: ReplayCursor,
    permit_tail_repair: bool,
    writable: bool,
    reconcile_tails: bool,
) -> Result<ReplayResult, StoreError> {
    let file_len = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect session segment failed".into()))?
        .len();
    if cursor.offset > file_len {
        return Err(corrupt("session segment shrank"));
    }
    let remaining = file_len - cursor.offset;
    if remaining > max_replay_bytes() {
        return Err(corrupt("active session segment exceeds replay bound"));
    }
    file.seek(std::io::SeekFrom::Start(cursor.offset))
        .map_err(|_| StoreError::Io("seek session segment failed".into()))?;

    let mut repaired = false;
    let mut segment_bytes_read = 0usize;
    while cursor.offset < file_len {
        let frame_offset = cursor.offset;
        let available = file_len - frame_offset;
        let mut header = [0; HEADER_LEN];
        let header_read = read_at_most(file, &mut header)?;
        segment_bytes_read = segment_bytes_read.saturating_add(header_read);
        if header_read < HEADER_LEN {
            if header_read <= MAGIC.len() && header[..header_read] != MAGIC[..header_read] {
                return Err(corrupt("garbage follows the final session frame"));
            }
            repaired = incomplete_tail(file, frame_offset, permit_tail_repair, writable)?;
            break;
        }

        let payload_len = validate_header(&header, &cursor)?;
        let frame_len = HEADER_LEN
            .checked_add(payload_len)
            .and_then(|value| value.checked_add(DIGEST_LEN))
            .ok_or_else(|| corrupt("session frame length overflow"))?;
        let frame_len_u64 =
            u64::try_from(frame_len).map_err(|_| corrupt("session frame length overflow"))?;
        if available < frame_len_u64 {
            repaired = incomplete_tail(file, frame_offset, permit_tail_repair, writable)?;
            break;
        }

        let body_len = frame_len - HEADER_LEN;
        let mut frame = vec![0; frame_len];
        frame[..HEADER_LEN].copy_from_slice(&header);
        let body_read = read_at_most(file, &mut frame[HEADER_LEN..])?;
        segment_bytes_read = segment_bytes_read.saturating_add(body_read);
        if body_read < body_len {
            repaired = incomplete_tail(file, frame_offset, permit_tail_repair, writable)?;
            break;
        }
        let digest = validate_frame(&frame, payload_len)?;
        let batch = decode_batch(&frame, payload_len, &header)?;
        let sequence = u64_at(&header, 16);
        let previous_digest: [u8; DIGEST_LEN] = header[40..56]
            .try_into()
            .expect("fixed session frame header");
        let references = if let Some(dir) = round_dir {
            super::replay::apply_committed_batch(
                dir,
                state,
                frontier
                    .as_deref_mut()
                    .ok_or_else(|| corrupt("indexed event replay requires its sidecar frontier"))?,
                &batch,
                sequence,
                previous_digest,
            )?
        } else {
            if matches!(
                batch.events.first(),
                Some(
                    Event::IndexedHistory { .. }
                        | Event::IndexedProvider { .. }
                        | Event::Provider { .. }
                )
            ) {
                return Err(corrupt(
                    "indexed event replay requires its sidecar directory",
                ));
            }
            super::replay::apply_batch(state, &batch)?;
            (Vec::new(), None)
        };
        if let Some(frontier) = frontier.as_deref_mut() {
            frontier.sync_branches(state)?;
        }
        if writable {
            if let Some(dir) = round_dir {
                for reference in &references.0 {
                    round_archive::publish_staged_round(
                        dir,
                        reference.branch,
                        reference.ordinal,
                        reference.location,
                    )
                    .map_err(|error| {
                        StoreError::CommittedMaintenance(format!(
                            "round archive head recovery failed: {error}"
                        ))
                    })?;
                }
                if let Some(reference) = &references.1 {
                    super::provider_turn::ledger::publish_staged(dir, reference).map_err(
                        |error| {
                            StoreError::CommittedMaintenance(format!(
                                "provider ledger manifest recovery failed: {error}"
                            ))
                        },
                    )?;
                }
            }
        }
        cursor.seq = sequence;
        cursor.digest = digest;
        cursor.events = cursor
            .events
            .checked_add(1)
            .ok_or_else(|| corrupt("session event count overflow"))?;
        cursor.offset = frame_offset
            .checked_add(frame_len_u64)
            .ok_or_else(|| corrupt("session segment offset overflow"))?;
    }
    crate::telemetry::store_io::artifact("segment.log", segment_bytes_read, false);
    state.validate()?;
    if writable && reconcile_tails {
        if let Some(dir) = round_dir {
            super::replay::reconcile_round_archive(dir, state)?;
            super::provider_turn::ledger::reconcile_tail(dir)?;
        }
    }
    Ok(ReplayResult {
        cursor,
        repaired_tail: repaired,
    })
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

fn incomplete_tail(
    file: &mut std::fs::File,
    frame_offset: u64,
    permit_tail_repair: bool,
    writable: bool,
) -> Result<bool, StoreError> {
    if writable {
        repair_tail(file, frame_offset, permit_tail_repair)
    } else if permit_tail_repair {
        Ok(false)
    } else {
        Err(corrupt("retained session segment has an incomplete frame"))
    }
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

fn repair_tail(file: &mut std::fs::File, length: u64, permitted: bool) -> Result<bool, StoreError> {
    if !permitted {
        return Err(corrupt("retained session segment has an incomplete frame"));
    }
    file.set_len(length)
        .map_err(|_| StoreError::Io("truncate incomplete session frame failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync repaired session segment failed".into()))?;
    Ok(true)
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
    if fail_append_sync() {
        return Err(StoreError::AppendDurabilityUnknown(
            "append sync failed".into(),
        ));
    }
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

#[allow(dead_code)] // Added in parallel; session writer/reader cutover is a later sub-commit.
pub(super) mod round_archive;

#[cfg(test)]
mod tests;
