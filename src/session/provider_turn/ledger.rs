//! Append-only provider-turn ledger foundation, kept beside the active event protocol.
//!
//! The session writer lock serializes callers. A small atomic manifest is the
//! ledger commit point; bytes past its cursor are uncommitted and ignored by replay.
use super::super::*;
use crate::context_gateway::Command;
use crate::session::records::LedgerFrontier;
use crate::session::snapshot::recovery::{inspect_file, FileEvidence, Truncation};
use serde::{Deserialize, Serialize};
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::FileExt as _;

const LEDGER_MAGIC: &[u8; 8] = b"LLXPT001";
const LEDGER_FORMAT: u32 = 1;
const HEADER_LEN: usize = 72;
const DIGEST_LEN: usize = 16;
const MAX_PAYLOAD: usize = crate::session::MAX_SESSION_BYTES + 1024 * 1024;
const LOG_NAME: &str = "provider-turn-ledger.log";
const MANIFEST_NAME: &str = "provider-turn-ledger.manifest";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct TransactionId(pub(crate) [u8; 16]);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LeaseId(pub(crate) [u8; 16]);

/// One durable provider protocol transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct LedgerEntry {
    pub transaction_id: TransactionId,
    pub lease_id: LeaseId,
    pub branch: String,
    pub owner: String,
    pub epoch: u64,
    pub command: Command,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::session) struct LedgerReference {
    pub sequence: u64,
    pub offset: u64,
    pub frame_len: u32,
    pub previous_digest: [u8; DIGEST_LEN],
    pub digest: [u8; DIGEST_LEN],
    pub transaction_id: TransactionId,
    pub lease_id: LeaseId,
    pub branch: String,
    pub owner: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LedgerManifest {
    format_version: u32,
    sequence: u64,
    committed_offset: u64,
    digest: [u8; DIGEST_LEN],
    transaction_id: Option<TransactionId>,
    lease_id: Option<LeaseId>,
}

struct Encoded {
    bytes: Vec<u8>,
    digest: [u8; DIGEST_LEN],
}

impl LedgerEntry {
    fn validate(&self) -> Result<(), StoreError> {
        if self.transaction_id.0 == [0; 16]
            || self.lease_id.0 == [0; 16]
            || self.branch.is_empty()
            || self.owner.is_empty()
            || self.epoch == 0
        {
            return Err(StoreError::Invalid(
                "provider ledger identity is invalid".into(),
            ));
        }
        Ok(())
    }
}

/// Write a provider transition durably without advancing its visible manifest.
/// The session-log transaction will carry this exact reference as its commit point.
pub(in crate::session) fn stage(
    dir: &openat::Dir,
    entry: &LedgerEntry,
    expected: &LedgerFrontier,
) -> Result<LedgerReference, StoreError> {
    entry.validate()?;
    let manifest = match read_manifest(dir)? {
        Some(manifest) => manifest,
        None if *expected == LedgerFrontier::default() => initialize(dir)?,
        None => {
            return Err(StoreError::Corrupt(
                "required provider ledger manifest is missing".into(),
            ))
        }
    };
    if !matches_frontier(&manifest, expected) {
        return Err(StoreError::Corrupt(
            "provider ledger manifest changed before staging".into(),
        ));
    }
    let sequence = manifest
        .sequence
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("provider ledger sequence overflow".into()))?;
    let encoded = encode(sequence, manifest.digest, entry)?;
    let frame_len = u32::try_from(encoded.bytes.len())
        .map_err(|_| StoreError::Invalid("provider ledger frame exceeds its byte cap".into()))?;
    let mut file = open_log(dir, libc::O_RDWR)?;
    let installed = open_log(dir, libc::O_RDONLY)?;
    if !super::super::same_file_identity(&file, &installed)? {
        return Err(StoreError::Io("provider ledger was replaced".into()));
    }
    let length = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?
        .len();
    if length != expected.end_offset {
        return Err(StoreError::Corrupt(
            "provider ledger length disagrees with checked staging end".into(),
        ));
    }
    file.seek(std::io::SeekFrom::Start(manifest.committed_offset))
        .map_err(|_| StoreError::Io("seek provider ledger failed".into()))?;
    file.write_all(&encoded.bytes)
        .map_err(|_| StoreError::Io("append provider ledger transaction failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync provider ledger transaction failed".into()))?;
    let installed = open_log(dir, libc::O_RDONLY)?;
    let end = manifest
        .committed_offset
        .checked_add(encoded.bytes.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("provider ledger offset overflow".into()))?;
    if !super::super::same_file_identity(&file, &installed)?
        || installed.metadata().map(|metadata| metadata.len()).ok() != Some(end)
    {
        return Err(StoreError::Io(
            "provider ledger name changed after append".into(),
        ));
    }
    Ok(LedgerReference {
        sequence,
        offset: manifest.committed_offset,
        frame_len,
        previous_digest: manifest.digest,
        digest: encoded.digest,
        transaction_id: entry.transaction_id,
        lease_id: entry.lease_id,
        branch: entry.branch.clone(),
        owner: entry.owner.clone(),
        epoch: entry.epoch,
    })
}

/// Read and validate a staged or committed frame named by a log reference.
pub(in crate::session) fn read_reference(
    dir: &openat::Dir,
    reference: &LedgerReference,
) -> Result<LedgerEntry, StoreError> {
    let maximum_frame = HEADER_LEN + MAX_PAYLOAD + DIGEST_LEN;
    if reference.sequence == 0
        || (reference.frame_len as usize) < HEADER_LEN + DIGEST_LEN
        || reference.frame_len as usize > maximum_frame
    {
        return Err(StoreError::Corrupt(
            "provider ledger reference frame length is invalid".into(),
        ));
    }
    let end = reference
        .offset
        .checked_add(u64::from(reference.frame_len))
        .ok_or_else(|| StoreError::Corrupt("provider ledger reference overflow".into()))?;
    let mut file = inspect_file(dir, LOG_NAME)?
        .ok_or_else(|| StoreError::Corrupt("referenced provider ledger is missing".into()))?;
    if file
        .metadata()
        .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?
        .len()
        < end
    {
        return Err(StoreError::Corrupt(
            "referenced provider ledger frame is missing".into(),
        ));
    }
    let mut frame = vec![0; reference.frame_len as usize];
    file.seek(std::io::SeekFrom::Start(reference.offset))
        .map_err(|_| StoreError::Io("seek referenced provider ledger frame failed".into()))?;
    file.read_exact(&mut frame)
        .map_err(|_| StoreError::Corrupt("referenced provider ledger frame is torn".into()))?;
    if frame.len() < HEADER_LEN + DIGEST_LEN {
        return Err(StoreError::Corrupt(
            "referenced provider ledger frame is too short".into(),
        ));
    }
    let payload_len = u32_at(&frame, 12) as usize;
    if payload_len > MAX_PAYLOAD
        || HEADER_LEN
            .checked_add(payload_len)
            .and_then(|len| len.checked_add(DIGEST_LEN))
            != Some(frame.len())
        || &frame[..8] != LEDGER_MAGIC
        || u32_at(&frame, 8) != LEDGER_FORMAT
        || u64_at(&frame, 16) != reference.sequence
        || frame[56..72] != reference.previous_digest
    {
        return Err(StoreError::Corrupt(
            "referenced provider ledger header is invalid".into(),
        ));
    }
    let digest_at = HEADER_LEN + payload_len;
    let digest = digest_prefix(&frame[..digest_at]);
    if frame[digest_at..] != digest || digest != reference.digest {
        return Err(StoreError::Corrupt(
            "referenced provider ledger digest mismatch".into(),
        ));
    }
    let installed = open_log(dir, libc::O_RDONLY)?;
    if !super::super::same_file_identity(&file, &installed)? {
        return Err(StoreError::Io(
            "provider ledger was replaced during reference read".into(),
        ));
    }
    let entry: LedgerEntry = serde_json::from_slice(&frame[HEADER_LEN..digest_at])
        .map_err(|_| StoreError::Corrupt("referenced provider ledger payload is invalid".into()))?;
    entry.validate().map_err(|_| {
        StoreError::Corrupt("referenced provider ledger identity is invalid".into())
    })?;
    if frame[24..40] != entry.transaction_id.0
        || frame[40..56] != entry.lease_id.0
        || entry.transaction_id != reference.transaction_id
        || entry.lease_id != reference.lease_id
        || entry.branch != reference.branch
        || entry.owner != reference.owner
        || entry.epoch != reference.epoch
    {
        return Err(StoreError::Corrupt(
            "provider ledger reference identity mismatch".into(),
        ));
    }
    Ok(entry)
}

/// Advance the sidecar cursor only after the enclosing session-log commit exists.
pub(in crate::session) fn publish_staged(
    dir: &openat::Dir,
    reference: &LedgerReference,
) -> Result<(), StoreError> {
    let mut manifest = read_manifest(dir)?
        .ok_or_else(|| StoreError::Corrupt("provider ledger manifest is missing".into()))?;
    let entry = read_reference(dir, reference)?;
    if manifest.sequence >= reference.sequence {
        let end = reference.offset + u64::from(reference.frame_len);
        if manifest.committed_offset < end {
            return Err(StoreError::Corrupt(
                "provider ledger manifest omits a committed reference".into(),
            ));
        }
        if manifest.sequence == reference.sequence
            && (manifest.digest != reference.digest
                || manifest.transaction_id != Some(entry.transaction_id)
                || manifest.lease_id != Some(entry.lease_id))
        {
            return Err(StoreError::Corrupt(
                "provider ledger manifest head disagrees with its reference".into(),
            ));
        }
        return Ok(());
    }
    if manifest.sequence.checked_add(1) != Some(reference.sequence)
        || manifest.committed_offset != reference.offset
        || manifest.digest != reference.previous_digest
    {
        return Err(StoreError::Corrupt(
            "provider ledger reference is not at the manifest boundary".into(),
        ));
    }
    manifest.sequence = reference.sequence;
    manifest.committed_offset = reference.offset + u64::from(reference.frame_len);
    manifest.digest = reference.digest;
    manifest.transaction_id = Some(entry.transaction_id);
    manifest.lease_id = Some(entry.lease_id);
    publish_manifest(dir, &manifest)
}

fn matches_frontier(manifest: &LedgerManifest, end: &LedgerFrontier) -> bool {
    manifest.sequence == end.sequence
        && manifest.committed_offset == end.end_offset
        && manifest.digest == end.head_digest
}

pub(in crate::session) fn inspect_frontier(
    dir: &openat::Dir,
    base: &LedgerFrontier,
    proved: &LedgerFrontier,
    boundaries: &[(&LedgerFrontier, &LedgerReference)],
    retained: bool,
) -> Result<(u64, Option<Truncation>), StoreError> {
    let manifest = read_manifest(dir)?;
    let file = inspect_file(dir, LOG_NAME)?;
    let Some(manifest) = manifest else {
        if *proved != LedgerFrontier::default()
            || file
                .as_ref()
                .map(FileEvidence::read)
                .transpose()?
                .is_some_and(|file| file.len != 0)
        {
            return Err(StoreError::Corrupt(
                "provider ledger manifest is missing for a nonempty ledger frontier or log".into(),
            ));
        }
        return Ok((0, None));
    };
    let file = file.ok_or_else(|| StoreError::Corrupt("provider ledger file is missing".into()))?;
    let observed = FileEvidence::read(&file)?;
    if manifest.sequence < base.sequence
        || manifest.sequence > proved.sequence
        || (retained && manifest.sequence != proved.sequence)
    {
        return Err(StoreError::Corrupt(
            "provider ledger manifest is outside the allowed replay frontier".into(),
        ));
    }
    let installed = if manifest.sequence == base.sequence {
        base
    } else {
        let index = usize::try_from(manifest.sequence - base.sequence - 1).ok();
        let (end, reference) = index.and_then(|i| boundaries.get(i)).ok_or_else(|| {
            StoreError::Corrupt("provider ledger manifest is not at a proved boundary".into())
        })?;
        if manifest.transaction_id != Some(reference.transaction_id)
            || manifest.lease_id != Some(reference.lease_id)
        {
            return Err(StoreError::Corrupt(
                "provider ledger manifest disagrees with its reference identity".into(),
            ));
        }
        end
    };
    if !matches_frontier(&manifest, installed) || observed.len < proved.end_offset {
        return Err(StoreError::Corrupt(
            "provider ledger manifest or length disagrees with its proved frontier".into(),
        ));
    }
    if installed.sequence != 0 {
        check_head_frame(&file, &manifest, installed)?;
    }
    if retained {
        replay_from(dir, ReplayCursor::default(), |_| Ok(()))?;
    }
    let tail = (!retained && observed.len > proved.end_offset).then(|| Truncation {
        name: LOG_NAME.into(),
        observed,
        end: proved.end_offset,
    });
    Ok((installed.sequence, tail))
}

fn check_head_frame(
    file: &std::fs::File,
    manifest: &LedgerManifest,
    end: &LedgerFrontier,
) -> Result<(), StoreError> {
    let frame_len = end.head_frame_len as usize;
    let offset = end
        .end_offset
        .checked_sub(u64::from(end.head_frame_len))
        .filter(|_| {
            (HEADER_LEN + DIGEST_LEN..=HEADER_LEN + MAX_PAYLOAD + DIGEST_LEN).contains(&frame_len)
        })
        .ok_or_else(|| {
            StoreError::Corrupt("provider ledger head frame length is invalid".into())
        })?;
    let mut header = [0; HEADER_LEN];
    let mut trailer = [0; DIGEST_LEN];
    file.read_exact_at(&mut header, offset)
        .and_then(|()| file.read_exact_at(&mut trailer, end.end_offset - DIGEST_LEN as u64))
        .map_err(|e| {
            if e.kind() == ErrorKind::UnexpectedEof {
                StoreError::Corrupt("provider ledger head frame is short".into())
            } else {
                StoreError::Io(format!("read provider ledger head frame: {e}"))
            }
        })?;
    if &header[..8] != LEDGER_MAGIC
        || u32_at(&header, 8) != LEDGER_FORMAT
        || u32_at(&header, 12) as usize != frame_len - HEADER_LEN - DIGEST_LEN
        || u64_at(&header, 16) != end.sequence
        || trailer != end.head_digest
        || manifest
            .transaction_id
            .map(|id| id.0.as_slice() == &header[24..40])
            != Some(true)
        || manifest
            .lease_id
            .map(|id| id.0.as_slice() == &header[40..56])
            != Some(true)
    {
        return Err(StoreError::Corrupt(
            "provider ledger head frame disagrees with its manifest or proof".into(),
        ));
    }
    Ok(())
}

pub(in crate::session) fn publish_recovered_end(
    dir: &openat::Dir,
    end: &LedgerFrontier,
    reference: &LedgerReference,
) -> Result<(), StoreError> {
    publish_manifest(
        dir,
        &LedgerManifest {
            format_version: LEDGER_FORMAT,
            sequence: end.sequence,
            committed_offset: end.end_offset,
            digest: end.head_digest,
            transaction_id: Some(reference.transaction_id),
            lease_id: Some(reference.lease_id),
        },
    )
}

pub(in crate::session) fn reconcile_tail(
    dir: &openat::Dir,
    tail: Option<Truncation>,
) -> Result<(), StoreError> {
    if let Some(tail) = tail {
        tail.apply(dir)?;
    }
    Ok(())
}

/// Append one validated provider transition under the session writer lock.
/// Retrying the last transaction ID with identical bytes is idempotent.
#[cfg(test)]
pub(crate) fn append(dir: &openat::Dir, entry: &LedgerEntry) -> Result<(), StoreError> {
    entry.validate()?;
    let mut manifest = match read_manifest(dir)? {
        Some(manifest) => manifest,
        None => initialize(dir)?,
    };
    let mut matched_transaction = None;
    let mut transaction_matches = 0usize;
    replay(dir, |stored| {
        if stored.transaction_id == entry.transaction_id {
            transaction_matches += 1;
            matched_transaction = Some(stored.clone());
        }
        Ok(())
    })?;
    if transaction_matches > 1 {
        return Err(StoreError::Corrupt(
            "provider ledger contains a duplicate transaction ID".into(),
        ));
    }
    if let Some(stored) = matched_transaction {
        let same = serde_json::to_vec(&stored).ok() == serde_json::to_vec(entry).ok();
        return if manifest.transaction_id == Some(entry.transaction_id) && same {
            Ok(())
        } else {
            Err(StoreError::Invalid(
                "provider ledger transaction ID has already been committed".into(),
            ))
        };
    }

    let sequence = manifest
        .sequence
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("provider ledger sequence overflow".into()))?;
    let encoded = encode(sequence, manifest.digest, entry)?;
    let mut file = open_log(dir, libc::O_RDWR)?;
    let installed = open_log(dir, libc::O_RDONLY)?;
    if !super::super::same_file_identity(&file, &installed)? {
        return Err(StoreError::Io("provider ledger was replaced".into()));
    }
    let length = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?
        .len();
    if length < manifest.committed_offset {
        return Err(StoreError::Corrupt(
            "provider ledger shrank below its commit".into(),
        ));
    }
    if length > manifest.committed_offset {
        file.set_len(manifest.committed_offset).map_err(|_| {
            StoreError::Io("truncate uncommitted provider ledger tail failed".into())
        })?;
        file.sync_all()
            .map_err(|_| StoreError::Io("sync truncated provider ledger failed".into()))?;
    }
    file.seek(std::io::SeekFrom::Start(manifest.committed_offset))
        .map_err(|_| StoreError::Io("seek provider ledger failed".into()))?;
    file.write_all(&encoded.bytes)
        .map_err(|_| StoreError::Io("append provider ledger transaction failed".into()))?;
    file.sync_all()
        .map_err(|_| StoreError::Io("sync provider ledger transaction failed".into()))?;
    let installed = open_log(dir, libc::O_RDONLY)?;
    let expected_file_len = manifest
        .committed_offset
        .checked_add(encoded.bytes.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("provider ledger offset overflow".into()))?;
    if !super::super::same_file_identity(&file, &installed)?
        || installed.metadata().map(|metadata| metadata.len()).ok() != Some(expected_file_len)
    {
        return Err(StoreError::Io(
            "provider ledger name changed after append".into(),
        ));
    }
    let new_offset = manifest
        .committed_offset
        .checked_add(encoded.bytes.len() as u64)
        .ok_or_else(|| StoreError::Corrupt("provider ledger offset overflow".into()))?;
    manifest.sequence = sequence;
    manifest.committed_offset = new_offset;
    manifest.digest = encoded.digest;
    manifest.transaction_id = Some(entry.transaction_id);
    manifest.lease_id = Some(entry.lease_id);
    match publish_manifest(dir, &manifest) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Resolve a publication error by transaction ID before reporting it.
            match read_manifest(dir)? {
                Some(installed)
                    if installed.sequence == sequence
                        && installed.committed_offset == new_offset
                        && installed.digest == encoded.digest
                        && installed.transaction_id == Some(entry.transaction_id)
                        && installed.lease_id == Some(entry.lease_id) =>
                {
                    Ok(())
                }
                _ => Err(error),
            }
        }
    }
}

/// Replay validated committed entries in order without retaining the ledger.
/// Position just after a validated ledger prefix: the next frame must start at
/// `offset`, carry sequence `sequence + 1` and chain from `previous`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ReplayCursor {
    pub(crate) offset: u64,
    pub(crate) sequence: u64,
    pub(crate) previous: [u8; DIGEST_LEN],
    pub(crate) file_identity: Option<(u64, u64)>,
}

#[cfg(test)]
pub(crate) fn replay(
    dir: &openat::Dir,
    visit: impl FnMut(&LedgerEntry) -> Result<(), StoreError>,
) -> Result<u64, StoreError> {
    replay_from(dir, ReplayCursor::default(), visit).map(|cursor| cursor.sequence)
}

/// Replays committed frames after `from`, which must be a cursor this function
/// returned earlier for the same ledger (or the default for a full replay).
/// The ledger is append-only and hash-chained, so the frames before `from`
/// are already validated; the chain check on the first new frame and the
/// manifest check at the end bind the new tail to that prefix.
pub(crate) fn replay_from(
    dir: &openat::Dir,
    from: ReplayCursor,
    mut visit: impl FnMut(&LedgerEntry) -> Result<(), StoreError>,
) -> Result<ReplayCursor, StoreError> {
    let Some(manifest) = read_manifest(dir)? else {
        if from != ReplayCursor::default() {
            return Err(StoreError::Corrupt(
                "provider ledger manifest disappeared".into(),
            ));
        }
        return Ok(from);
    };
    let mut file = open_log(dir, libc::O_RDONLY)?;
    let metadata = file
        .metadata()
        .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?;
    use std::os::unix::fs::MetadataExt as _;
    let identity = (metadata.dev(), metadata.ino());
    if manifest.committed_offset == from.offset {
        if manifest.sequence != from.sequence || manifest.digest != from.previous {
            return Err(StoreError::Corrupt(
                "provider ledger manifest cursor is inconsistent".into(),
            ));
        }
        if from.file_identity.is_some_and(|cached| cached != identity) {
            return Err(StoreError::Corrupt(
                "provider ledger file identity changed".into(),
            ));
        }
        let mut cursor = from;
        cursor.file_identity = Some(identity);
        if metadata.len() < manifest.committed_offset {
            return Err(StoreError::Corrupt(
                "provider ledger is shorter than its manifest".into(),
            ));
        }
        return Ok(cursor);
    }
    let length = metadata.len();
    if from
        .file_identity
        .is_some_and(|previous| previous != identity)
    {
        return Err(StoreError::Corrupt(
            "provider ledger file identity changed".into(),
        ));
    }
    if length < manifest.committed_offset {
        return Err(StoreError::Corrupt(
            "provider ledger is shorter than its manifest".into(),
        ));
    }
    if manifest.committed_offset < from.offset {
        return Err(StoreError::Corrupt(
            "provider ledger moved behind a replayed position".into(),
        ));
    }
    let mut offset = from.offset;
    let mut sequence = from.sequence;
    let mut previous = from.previous;
    let mut last_entry = None;
    while offset < manifest.committed_offset {
        let mut header = [0u8; HEADER_LEN];
        file.seek(std::io::SeekFrom::Start(offset))
            .map_err(|_| StoreError::Io("seek provider ledger failed".into()))?;
        file.read_exact(&mut header)
            .map_err(|_| StoreError::Corrupt("committed provider ledger header is torn".into()))?;
        if &header[..8] != LEDGER_MAGIC
            || u32_at(&header, 8) != LEDGER_FORMAT
            || u64_at(&header, 16) != sequence.saturating_add(1)
            || header[56..72] != previous
        {
            return Err(StoreError::Corrupt(
                "provider ledger frame header is invalid".into(),
            ));
        }
        let payload_len = u32_at(&header, 12) as usize;
        if payload_len > MAX_PAYLOAD {
            return Err(StoreError::Corrupt(
                "provider ledger frame exceeds its byte cap".into(),
            ));
        }
        let frame_len = HEADER_LEN
            .checked_add(payload_len)
            .and_then(|size| size.checked_add(DIGEST_LEN))
            .ok_or_else(|| StoreError::Corrupt("provider ledger frame length overflow".into()))?;
        let end = offset
            .checked_add(frame_len as u64)
            .ok_or_else(|| StoreError::Corrupt("provider ledger offset overflow".into()))?;
        if end > manifest.committed_offset {
            return Err(StoreError::Corrupt(
                "manifest commits a partial provider ledger frame".into(),
            ));
        }
        let mut frame = vec![0u8; frame_len];
        frame[..HEADER_LEN].copy_from_slice(&header);
        file.read_exact(&mut frame[HEADER_LEN..])
            .map_err(|_| StoreError::Corrupt("committed provider ledger frame is torn".into()))?;
        let digest_at = HEADER_LEN + payload_len;
        let digest = digest_prefix(&frame[..digest_at]);
        if frame[digest_at..] != digest {
            return Err(StoreError::Corrupt(
                "provider ledger digest mismatch".into(),
            ));
        }
        let entry: LedgerEntry = serde_json::from_slice(&frame[HEADER_LEN..digest_at])
            .map_err(|_| StoreError::Corrupt("provider ledger payload is invalid".into()))?;
        entry
            .validate()
            .map_err(|_| StoreError::Corrupt("provider ledger identity is invalid".into()))?;
        if header[24..40] != entry.transaction_id.0 || header[40..56] != entry.lease_id.0 {
            return Err(StoreError::Corrupt(
                "provider ledger transaction or lease ID mismatch".into(),
            ));
        }
        visit(&entry)?;
        last_entry = Some(entry);
        sequence = sequence
            .checked_add(1)
            .ok_or_else(|| StoreError::Corrupt("provider ledger sequence overflow".into()))?;
        offset = end;
        previous = digest;
    }
    if offset != manifest.committed_offset
        || sequence != manifest.sequence
        || previous != manifest.digest
        || manifest.transaction_id != last_entry.as_ref().map(|entry| entry.transaction_id)
        || manifest.lease_id != last_entry.as_ref().map(|entry| entry.lease_id)
    {
        return Err(StoreError::Corrupt(
            "provider ledger manifest cursor is inconsistent".into(),
        ));
    }
    Ok(ReplayCursor {
        offset,
        sequence,
        previous,
        file_identity: Some(identity),
    })
}

fn initialize(dir: &openat::Dir) -> Result<LedgerManifest, StoreError> {
    match crate::session::open_regular_at(dir, LOG_NAME, libc::O_RDWR, 0) {
        Ok(file) => {
            let length = file
                .metadata()
                .map_err(|_| StoreError::Io("inspect provider ledger failed".into()))?
                .len();
            if length != 0 {
                return Err(StoreError::Corrupt(
                    "provider ledger manifest is missing for nonempty ledger".into(),
                ));
            }
            super::super::fchmod(std::os::fd::AsRawFd::as_raw_fd(&file), 0o600)?;
            file.sync_all()
                .map_err(|_| StoreError::Io("sync new provider ledger failed".into()))?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let file = crate::session::open_regular_at(
                dir,
                LOG_NAME,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
                0o600,
            )
            .map_err(|_| StoreError::Io("create provider ledger failed".into()))?;
            super::super::fchmod(std::os::fd::AsRawFd::as_raw_fd(&file), 0o600)?;
            file.sync_all()
                .map_err(|_| StoreError::Io("sync new provider ledger failed".into()))?;
            sync_parent(dir)?;
        }
        Err(_) => return Err(StoreError::Io("open provider ledger safely failed".into())),
    }
    let manifest = LedgerManifest {
        format_version: LEDGER_FORMAT,
        sequence: 0,
        committed_offset: 0,
        digest: [0; DIGEST_LEN],
        transaction_id: None,
        lease_id: None,
    };
    publish_manifest(dir, &manifest)?;
    Ok(manifest)
}

fn encode(
    sequence: u64,
    previous: [u8; DIGEST_LEN],
    entry: &LedgerEntry,
) -> Result<Encoded, StoreError> {
    let payload = serde_json::to_vec(entry)
        .map_err(|_| StoreError::Invalid("provider ledger entry encoding failed".into()))?;
    if payload.len() > MAX_PAYLOAD {
        return Err(StoreError::Invalid(
            "provider ledger entry exceeds its byte cap".into(),
        ));
    }
    let payload_len = u32::try_from(payload.len())
        .map_err(|_| StoreError::Invalid("provider ledger entry exceeds its byte cap".into()))?;
    let mut frame = Vec::with_capacity(HEADER_LEN + payload.len() + DIGEST_LEN);
    frame.extend_from_slice(LEDGER_MAGIC);
    frame.extend_from_slice(&LEDGER_FORMAT.to_le_bytes());
    frame.extend_from_slice(&payload_len.to_le_bytes());
    frame.extend_from_slice(&sequence.to_le_bytes());
    frame.extend_from_slice(&entry.transaction_id.0);
    frame.extend_from_slice(&entry.lease_id.0);
    frame.extend_from_slice(&previous);
    frame.extend_from_slice(&payload);
    let digest = digest_prefix(&frame);
    frame.extend_from_slice(&digest);
    Ok(Encoded {
        bytes: frame,
        digest,
    })
}

fn read_manifest(dir: &openat::Dir) -> Result<Option<LedgerManifest>, StoreError> {
    let Some(bytes) =
        crate::session::snapshot::round_index::read_index_artifact(dir, MANIFEST_NAME)?
    else {
        return Ok(None);
    };
    let manifest: LedgerManifest = serde_json::from_slice(&bytes)
        .map_err(|_| StoreError::Corrupt("provider ledger manifest is invalid".into()))?;
    if manifest.format_version != LEDGER_FORMAT
        || (manifest.sequence == 0
            && (manifest.committed_offset != 0
                || manifest.digest != [0; DIGEST_LEN]
                || manifest.transaction_id.is_some()
                || manifest.lease_id.is_some()))
        || (manifest.sequence != 0
            && (manifest.committed_offset == 0
                || manifest.transaction_id.is_none()
                || manifest.lease_id.is_none()))
    {
        return Err(StoreError::Corrupt(
            "provider ledger manifest metadata is invalid".into(),
        ));
    }
    Ok(Some(manifest))
}

fn publish_manifest(dir: &openat::Dir, manifest: &LedgerManifest) -> Result<(), StoreError> {
    let bytes = serde_json::to_vec(manifest)
        .map_err(|_| StoreError::Corrupt("provider ledger manifest encoding failed".into()))?;
    crate::session::snapshot::round_index::publish_round_index_head(dir, MANIFEST_NAME, &bytes)
}

fn open_log(dir: &openat::Dir, flags: libc::c_int) -> Result<std::fs::File, StoreError> {
    crate::session::open_regular_at(dir, LOG_NAME, flags, 0).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            StoreError::Io("provider ledger file is missing".into())
        } else {
            StoreError::Io("open provider ledger safely failed".into())
        }
    })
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

fn digest_prefix(bytes: &[u8]) -> [u8; DIGEST_LEN] {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut result = [0; DIGEST_LEN];
    result.copy_from_slice(&digest[..DIGEST_LEN]);
    result
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(
        bytes[offset..offset + 4]
            .try_into()
            .expect("fixed provider ledger header"),
    )
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(
        bytes[offset..offset + 8]
            .try_into()
            .expect("fixed provider ledger header"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(byte: u8) -> [u8; 16] {
        [byte; 16]
    }

    fn entry(
        tx: u8,
        lease: u8,
        command: Command,
        _transient_projection: Option<&str>,
    ) -> LedgerEntry {
        LedgerEntry {
            transaction_id: TransactionId(id(tx)),
            lease_id: LeaseId(id(lease)),
            branch: "branch-a".into(),
            owner: "owner-a".into(),
            epoch: 7,
            command,
        }
    }

    #[test]
    fn response_staging_execution_replay_omits_transient_projection() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        let intent = crate::context_gateway::SendIntent {
            identity: "turn-1".into(),
            branch: "branch-a".into(),
            owner: "owner-a".into(),
            epoch: 7,
            context_version: 1,
            request_hash: "a".repeat(64),
            contract_hash: "b".repeat(64),
            class: crate::context_gateway::ProviderClass::AtMostOneAttempt,
            kind: crate::context_gateway::TurnKind::Conversation,
            allowance: 4096,
        };
        let sequence = [
            entry(1, 9, Command::Intent(intent), None),
            entry(
                2,
                9,
                Command::Stage {
                    identity: "turn-1".into(),
                    bytes: b"reply".to_vec(),
                },
                None,
            ),
            entry(
                3,
                9,
                Command::Admit {
                    identity: "turn-1".into(),
                    executions: vec![],
                },
                None,
            ),
            entry(
                4,
                9,
                Command::Complete {
                    identity: "turn-1".into(),
                    call: "tool-1".into(),
                    ok: true,
                    result: "compact".into(),
                },
                Some("approved live evidence"),
            ),
        ];
        for record in &sequence {
            append(&dir, record).unwrap();
        }
        assert!(
            append(&dir, &sequence[3]).is_ok(),
            "last transaction retry is idempotent"
        );
        let mut replayed = Vec::new();
        assert_eq!(
            replay(&dir, |record| {
                replayed.push(record.clone());
                Ok(())
            })
            .unwrap(),
            4
        );
        assert_eq!(
            serde_json::to_vec(&replayed).unwrap(),
            serde_json::to_vec(&sequence).unwrap()
        );
        assert_eq!(replayed[1].lease_id, LeaseId(id(9)));
        assert!(
            !String::from_utf8(serde_json::to_vec(&replayed).unwrap())
                .unwrap()
                .contains("result_live"),
            "the provider ledger must not persist the transient projection"
        );
    }

    #[test]
    fn transaction_ids_are_unique_across_committed_history() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        let first = entry(
            1,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        let second = entry(
            2,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        append(&dir, &first).unwrap();
        append(&dir, &second).unwrap();
        assert!(matches!(append(&dir, &first), Err(StoreError::Invalid(_))));
        assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 2);
    }

    #[test]
    fn uncommitted_tail_is_ignored_then_removed_before_next_commit() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        let first = entry(
            1,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        append(&dir, &first).unwrap();
        let manifest = read_manifest(&dir).unwrap().unwrap();
        let orphan = encode(
            2,
            manifest.digest,
            &entry(
                2,
                9,
                Command::Recover {
                    branch: "branch-a".into(),
                },
                None,
            ),
        )
        .unwrap();
        let mut file = open_log(&dir, libc::O_RDWR).unwrap();
        file.seek(std::io::SeekFrom::End(0)).unwrap();
        file.write_all(&orphan.bytes[..orphan.bytes.len() / 2])
            .unwrap();
        file.sync_all().unwrap();
        let mut seen = Vec::new();
        assert_eq!(
            replay(&dir, |record| {
                seen.push(record.transaction_id);
                Ok(())
            })
            .unwrap(),
            1
        );
        let next = entry(
            3,
            10,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        append(&dir, &next).unwrap();
        let mut seen = Vec::new();
        assert_eq!(
            replay(&dir, |record| {
                seen.push(record.transaction_id);
                Ok(())
            })
            .unwrap(),
            2
        );
        assert_eq!(seen, vec![first.transaction_id, next.transaction_id]);
    }

    #[test]
    fn manifest_publication_failure_leaves_retryable_uncommitted_tail() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        let first = entry(
            1,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        let second = entry(
            2,
            9,
            Command::Recover {
                branch: "branch-a".into(),
            },
            None,
        );
        append(&dir, &first).unwrap();
        std::fs::create_dir(root.path().join(".provider-turn-ledger.manifest.tmp")).unwrap();
        assert!(append(&dir, &second).is_err());
        assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 1);
        std::fs::remove_dir(root.path().join(".provider-turn-ledger.manifest.tmp")).unwrap();
        append(&dir, &second).unwrap();
        assert_eq!(replay(&dir, |_| Ok(())).unwrap(), 2);
    }

    #[test]
    fn manifest_cannot_commit_a_partial_frame() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        append(
            &dir,
            &entry(
                1,
                9,
                Command::Recover {
                    branch: "branch-a".into(),
                },
                None,
            ),
        )
        .unwrap();
        let mut manifest = read_manifest(&dir).unwrap().unwrap();
        manifest.committed_offset -= 1;
        publish_manifest(&dir, &manifest).unwrap();
        assert!(matches!(
            replay(&dir, |_| Ok(())),
            Err(StoreError::Corrupt(_))
        ));
    }

    #[test]
    fn committed_frame_corruption_fails_closed() {
        let root = tempfile::tempdir().unwrap();
        let dir = openat::Dir::open(root.path()).unwrap();
        let completed = entry(
            1,
            9,
            Command::Complete {
                identity: "turn".into(),
                call: "tool".into(),
                ok: true,
                result: "compact".into(),
            },
            Some("live"),
        );
        append(&dir, &completed).unwrap();
        let mut file = open_log(&dir, libc::O_RDWR).unwrap();
        file.seek(std::io::SeekFrom::Start(HEADER_LEN as u64))
            .unwrap();
        let mut byte = [0u8; 1];
        file.read_exact(&mut byte).unwrap();
        file.seek(std::io::SeekFrom::Start(HEADER_LEN as u64))
            .unwrap();
        file.write_all(&[byte[0] ^ 1]).unwrap();
        file.sync_all().unwrap();
        assert!(matches!(
            replay(&dir, |_| Ok(())),
            Err(StoreError::Corrupt(_))
        ));
    }
}
