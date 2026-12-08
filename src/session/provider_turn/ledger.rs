//! Hash-chained provider-turn ledger, rotated with session snapshots.
//!
//! The session writer lock serializes callers. A small atomic manifest is the
//! ledger commit point; bytes past its cursor are uncommitted and ignored by replay.
use super::super::*;
use crate::context_gateway::{self as gateway, Command, TurnRecord};
use crate::session::payload_crypto::{PayloadKey, PayloadWriter, NONCE_LEN, TAG_LEN};
use crate::session::records::LedgerFrontier;
use crate::session::snapshot::recovery::{inspect_file, FileEvidence, Truncation};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::io::{Seek as _, Write as _};
use std::os::unix::fs::FileExt as _;

const LEDGER_MAGIC: &[u8; 8] = b"LLXPT011";
const LEDGER_FORMAT: u32 = 11;
const HEADER_LEN: usize = 96 + NONCE_LEN;
const DIGEST_LEN: usize = 16;
const MAX_PAYLOAD: usize = crate::session::MAX_SESSION_BYTES + 1024 * 1024;
const LEDGER_PURPOSE: &[u8] = b"llxprt provider ledger v11";
const TRANSITION_OVERHEAD: usize = HEADER_LEN + TAG_LEN + DIGEST_LEN;
const LOG_NAME: &str = "provider-turn-ledger.log";
const MANIFEST_NAME: &str = "provider-turn-ledger.manifest";

fn log_name(generation: u64) -> String {
    if generation == 0 {
        LOG_NAME.into()
    } else {
        format!("provider-turn-ledger-{generation:016x}.log")
    }
}

pub(in crate::session) fn manifest_name(generation: u64) -> String {
    if generation == 0 {
        MANIFEST_NAME.into()
    } else {
        format!("provider-turn-ledger-{generation:016x}.manifest")
    }
}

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
    pub generation: u64,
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
    generation: u64,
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
    let generation = expected.generation;
    let manifest = match read_manifest(dir, generation)? {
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
    let encoded = encode(dir, &manifest, sequence, entry)?;
    let frame_len = u32::try_from(encoded.bytes.len())
        .map_err(|_| StoreError::Invalid("provider ledger frame exceeds its byte cap".into()))?;
    let mut file = open_log(dir, generation, libc::O_RDWR)?;
    let installed = open_log(dir, generation, libc::O_RDONLY)?;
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
    let installed = open_log(dir, generation, libc::O_RDONLY)?;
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
        generation,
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
    let maximum_frame = TRANSITION_OVERHEAD + MAX_PAYLOAD;
    if reference.sequence == 0
        || (reference.frame_len as usize) < TRANSITION_OVERHEAD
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
    let mut file = inspect_file(dir, &log_name(reference.generation))?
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
    let payload_len = u32_at(&frame, 12) as usize;
    if payload_len > MAX_PAYLOAD
        || TRANSITION_OVERHEAD + payload_len != frame.len()
        || !valid_header(&frame, reference.generation, reference.offset)
        || u64_at(&frame, 16) != reference.sequence
        || frame[56..72] != reference.previous_digest
    {
        return Err(StoreError::Corrupt(
            "referenced provider ledger header is invalid".into(),
        ));
    }
    let key = PayloadKey::open_existing(dir, LEDGER_PURPOSE)?;
    let (entry, digest) = decode_transition(&key, &mut frame)?;
    if digest != reference.digest {
        return Err(StoreError::Corrupt(
            "referenced provider ledger digest mismatch".into(),
        ));
    }
    let installed = open_log(dir, reference.generation, libc::O_RDONLY)?;
    if !super::super::same_file_identity(&file, &installed)? {
        return Err(StoreError::Io(
            "provider ledger was replaced during reference read".into(),
        ));
    }
    decode_reference(entry, reference)
}

fn decode_reference(
    entry: LedgerEntry,
    reference: &LedgerReference,
) -> Result<LedgerEntry, StoreError> {
    if entry.transaction_id != reference.transaction_id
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
    let mut manifest = read_manifest(dir, reference.generation)?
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
    manifest.generation == end.generation
        && manifest.sequence == end.sequence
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
    if base.generation != proved.generation {
        return Err(StoreError::Corrupt(
            "provider ledger generation changed during replay".into(),
        ));
    }
    let name = log_name(proved.generation);
    let manifest = read_manifest(dir, proved.generation)?;
    let file = inspect_file(dir, &name)?;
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
    if base.generation != 0 && installed != base {
        check_base_frame(dir, &file, base)?;
    }
    if installed.sequence != 0 {
        check_head_frame(dir, &file, &manifest, installed, installed == base)?;
    }
    let tail = (!retained && observed.len > proved.end_offset).then_some(Truncation {
        name,
        observed,
        end: proved.end_offset,
    });
    Ok((installed.sequence, tail))
}

fn check_head_frame(
    dir: &openat::Dir,
    file: &std::fs::File,
    manifest: &LedgerManifest,
    end: &LedgerFrontier,
    check_body: bool,
) -> Result<(), StoreError> {
    let frame_len = end.head_frame_len as usize;
    let offset = end
        .end_offset
        .checked_sub(u64::from(end.head_frame_len))
        .filter(|offset| {
            frame_len >= TRANSITION_OVERHEAD
                && (is_base_position(end.generation, *offset)
                    || frame_len <= TRANSITION_OVERHEAD + MAX_PAYLOAD)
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
    let ids = if is_base_position(end.generation, offset) {
        (None, None)
    } else {
        (manifest.transaction_id, manifest.lease_id)
    };
    let is_base = is_base_position(end.generation, offset);
    if !valid_header(&header, end.generation, offset)
        || u32_at(&header, 12) as usize
            != frame_len
                - if is_base {
                    HEADER_LEN + DIGEST_LEN
                } else {
                    TRANSITION_OVERHEAD
                }
        || u64_at(&header, 16) != end.sequence
        || trailer != end.head_digest
        || ids != (manifest.transaction_id, manifest.lease_id)
        || header[24..40] != ids.0.map_or([0; 16], |id| id.0)
        || header[40..56] != ids.1.map_or([0; 16], |id| id.0)
        || (ids.0.is_none() && header[56..72] != [0; DIGEST_LEN])
    {
        return Err(StoreError::Corrupt(
            "provider ledger head frame disagrees with its manifest or proof".into(),
        ));
    }
    if is_base {
        check_base_frame(dir, file, end)?;
    } else if check_body {
        check_transition_head(dir, file, offset, end)?;
    }
    Ok(())
}

fn check_transition_head(
    dir: &openat::Dir,
    file: &std::fs::File,
    offset: u64,
    end: &LedgerFrontier,
) -> Result<(), StoreError> {
    let key = PayloadKey::open_existing(dir, LEDGER_PURPOSE)?;
    let mut frame = vec![0; end.head_frame_len as usize];
    file.read_exact_at(&mut frame, offset)
        .map_err(|error| StoreError::Io(format!("read provider ledger head: {error}")))?;
    let (_, digest) = decode_transition(&key, &mut frame)?;
    if digest != end.head_digest {
        return Err(StoreError::Corrupt(
            "provider ledger head disagrees with its proof".into(),
        ));
    }
    Ok(())
}

fn check_base_frame(
    dir: &openat::Dir,
    mut file: &std::fs::File,
    base: &LedgerFrontier,
) -> Result<(), StoreError> {
    let key = PayloadKey::open_existing(dir, LEDGER_PURPOSE)?;
    let mut header = [0; HEADER_LEN];
    file.seek(std::io::SeekFrom::Start(0))
        .and_then(|_| file.read_exact(&mut header))
        .map_err(|e| StoreError::Io(format!("read provider ledger base header: {e}")))?;
    if !valid_header(&header, base.generation, 0)
        || u64_at(&header, 16) != base.sequence
        || u64::from(u32_at(&header, 12)) + (HEADER_LEN + DIGEST_LEN) as u64 != base.end_offset
        || rotation::verify_base(file, &key, &header)? != base.head_digest
    {
        return Err(StoreError::Corrupt(
            "provider ledger base disagrees with its proved digest".into(),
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
            generation: end.generation,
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
    let mut manifest = match read_manifest(dir, 0)? {
        Some(manifest) => manifest,
        None => initialize(dir)?,
    };
    if is_committed_retry(dir, entry, &manifest)? {
        return Ok(());
    }

    let sequence = manifest
        .sequence
        .checked_add(1)
        .ok_or_else(|| StoreError::Corrupt("provider ledger sequence overflow".into()))?;
    let encoded = encode(dir, &manifest, sequence, entry)?;
    let mut file = open_log(dir, 0, libc::O_RDWR)?;
    let installed = open_log(dir, 0, libc::O_RDONLY)?;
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
    let installed = open_log(dir, 0, libc::O_RDONLY)?;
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
    let new_offset = expected_file_len;
    manifest.sequence = sequence;
    manifest.committed_offset = new_offset;
    manifest.digest = encoded.digest;
    manifest.transaction_id = Some(entry.transaction_id);
    manifest.lease_id = Some(entry.lease_id);
    match publish_manifest(dir, &manifest) {
        Ok(()) => Ok(()),
        Err(error) => {
            // Resolve a publication error by transaction ID before reporting it.
            match read_manifest(dir, 0)? {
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

#[cfg(test)]
fn is_committed_retry(
    dir: &openat::Dir,
    entry: &LedgerEntry,
    manifest: &LedgerManifest,
) -> Result<bool, StoreError> {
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
            Ok(true)
        } else {
            Err(StoreError::Invalid(
                "provider ledger transaction ID has already been committed".into(),
            ))
        };
    }
    Ok(false)
}

mod replay;
#[cfg(test)]
pub(crate) use replay::replay;
pub(crate) use replay::{replay_from, ReplayCursor};

mod rotation;
pub(in crate::session) use rotation::{audit, inspect_obsolete, remove_obsolete, stage_generation};
use rotation::{is_base_position, read_base};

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
        generation: 0,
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

fn header(generation: u64, offset: u64, sequence: u64) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..8].copy_from_slice(LEDGER_MAGIC);
    header[8..12].copy_from_slice(&LEDGER_FORMAT.to_le_bytes());
    header[16..24].copy_from_slice(&sequence.to_le_bytes());
    header[72..80].copy_from_slice(&generation.to_le_bytes());
    header[80..88].copy_from_slice(&offset.to_le_bytes());
    header
}

fn valid_header(header: &[u8], generation: u64, offset: u64) -> bool {
    &header[..8] == LEDGER_MAGIC
        && u32_at(header, 8) == LEDGER_FORMAT
        && u64_at(header, 72) == generation
        && u64_at(header, 80) == offset
}

fn encode(
    dir: &openat::Dir,
    manifest: &LedgerManifest,
    sequence: u64,
    entry: &LedgerEntry,
) -> Result<Encoded, StoreError> {
    let mut header = header(manifest.generation, manifest.committed_offset, sequence);
    header[24..40].copy_from_slice(&entry.transaction_id.0);
    header[40..56].copy_from_slice(&entry.lease_id.0);
    header[56..72].copy_from_slice(&manifest.digest);
    let mut frame = header.to_vec();
    serde_json::to_writer(&mut frame, entry)
        .map_err(|_| StoreError::Invalid("provider ledger entry encoding failed".into()))?;
    let payload_len = frame.len() - HEADER_LEN;
    if payload_len > MAX_PAYLOAD {
        return Err(StoreError::Invalid(
            "provider ledger entry exceeds its byte cap".into(),
        ));
    }
    let (header, body) = frame.split_at_mut(HEADER_LEN);
    header[12..16].copy_from_slice(&(payload_len as u32).to_le_bytes());
    let tag = PayloadWriter::open(dir, LEDGER_PURPOSE)?.seal(header, body)?;
    frame.extend_from_slice(&tag);
    let digest = digest_prefix(&frame);
    frame.extend_from_slice(&digest);
    Ok(Encoded {
        bytes: frame,
        digest,
    })
}

fn decode_transition(
    key: &PayloadKey,
    frame: &mut [u8],
) -> Result<(LedgerEntry, [u8; DIGEST_LEN]), StoreError> {
    let digest_at = frame.len() - DIGEST_LEN;
    let digest = digest_prefix(&frame[..digest_at]);
    if frame[digest_at..] != digest {
        return Err(StoreError::Corrupt(
            "provider ledger digest mismatch".into(),
        ));
    }
    let (header, body) = frame[..digest_at].split_at_mut(HEADER_LEN);
    key.open(header, body)?;
    let entry: LedgerEntry = serde_json::from_slice(&body[..body.len() - TAG_LEN])
        .map_err(|_| StoreError::Corrupt("provider ledger payload is invalid".into()))?;
    entry
        .validate()
        .map_err(|_| StoreError::Corrupt("provider ledger identity is invalid".into()))?;
    if header[24..40] != entry.transaction_id.0 || header[40..56] != entry.lease_id.0 {
        return Err(StoreError::Corrupt(
            "provider ledger transaction or lease ID mismatch".into(),
        ));
    }
    Ok((entry, digest))
}

fn read_manifest(dir: &openat::Dir, generation: u64) -> Result<Option<LedgerManifest>, StoreError> {
    let Some(bytes) = crate::session::snapshot::round_index::read_index_artifact(
        dir,
        &manifest_name(generation),
    )?
    else {
        return Ok(None);
    };
    let manifest: LedgerManifest = serde_json::from_slice(&bytes)
        .map_err(|_| StoreError::Corrupt("provider ledger manifest is invalid".into()))?;
    if manifest.generation != generation
        || manifest.format_version != LEDGER_FORMAT
        || (manifest.sequence == 0
            && (manifest.committed_offset != 0
                || manifest.digest != [0; DIGEST_LEN]
                || manifest.transaction_id.is_some()
                || manifest.lease_id.is_some()))
        || (manifest.sequence == 0 && generation != 0)
        || (manifest.sequence != 0 && manifest.committed_offset == 0)
        || manifest.transaction_id.is_some() != manifest.lease_id.is_some()
        || (manifest.sequence != 0 && generation == 0 && manifest.transaction_id.is_none())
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
    crate::session::snapshot::round_index::publish_round_index_head(
        dir,
        &manifest_name(manifest.generation),
        &bytes,
    )
}

fn open_log(
    dir: &openat::Dir,
    generation: u64,
    flags: libc::c_int,
) -> Result<std::fs::File, StoreError> {
    crate::session::open_regular_at(dir, &log_name(generation), flags, 0).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            StoreError::Corrupt("provider ledger file is missing".into())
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
    let digest = Sha256::digest(bytes);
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
pub(super) mod tests;
