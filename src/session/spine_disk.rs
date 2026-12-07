//! Format 11 protects payloads in the round archive, provider ledger and sanitized spine.
//! The session root secret is stored separately; a copy containing that secret can read
//! the payloads. File identities, counts, lengths, offsets and access patterns stay visible.
//! Session and transcript files, policy metadata and envelope summaries are not encrypted
//! by these codecs. This is not rollback protection.

use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt as _;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::context_persist::{ArtifactIdentity, CheckpointPrefix, DurableCheckpoint};
use super::{keyed_digest, open_regular_at, payload_crypto::*};
use crate::context_kernel::canonical::{digest, extend_digest};
use crate::context_store::spine::{Spine, SpineRecord};

const PURPOSE: &[u8] = b"llxprt sanitized spine v11";
const MANIFEST: &[u8] = b"llxprt spine manifest v11";
const MAGIC: &[u8; 4] = b"LXS\x0b";
const HEADER: usize = 28 + NONCE_LEN;
const CHUNK: usize = 64 * 1024;
const DIGEST: usize = 8;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct SpineExtent {
    stored_len: u64,
    records: u64,
    digest: [u8; 32],
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct SpineProof {
    extent: SpineExtent,
    mac: [u8; 32],
}

impl SpineExtent {
    pub(super) fn sign(self, key: &[u8; 32], generation: u64) -> SpineProof {
        let mut mac = keyed_digest::Hmac::new(key);
        mac.update(&super::STORE_VERSION.to_le_bytes());
        mac.update(&generation.to_le_bytes());
        mac.update(&self.stored_len.to_le_bytes());
        mac.update(&self.records.to_le_bytes());
        mac.update(&self.digest);
        SpineProof {
            extent: self,
            mac: mac.finalize(),
        }
    }
}

impl SpineProof {
    pub(super) fn verify(self, key: &[u8; 32], generation: u64) -> Result<SpineExtent, String> {
        if !keyed_digest::constant_time_eq(&self.mac, &self.extent.sign(key, generation).mac) {
            return Err("context spine manifest authentication failed".into());
        }
        Ok(self.extent)
    }
}

pub(super) fn manifest_key(root: &[u8]) -> [u8; 32] {
    keyed_digest::derive_key(root, MANIFEST)
}

fn header(ordinal: u64, start: u64, len: usize, chunk: u32) -> [u8; HEADER] {
    let mut hdr = [0; HEADER];
    hdr[..4].copy_from_slice(MAGIC);
    hdr[4..12].copy_from_slice(&ordinal.to_le_bytes());
    hdr[12..20].copy_from_slice(&start.to_le_bytes());
    hdr[20..24].copy_from_slice(
        &u32::try_from(len)
            .expect("bounded spine record")
            .to_le_bytes(),
    );
    hdr[24..28].copy_from_slice(&chunk.to_le_bytes());
    hdr
}

pub(crate) struct DiskSpine {
    file: File,
    key: PayloadKey,
    extent: SpineExtent,
    logical_end: u64,
    offsets: Vec<RecordOffset>,
    tags: Vec<[u8; TAG_LEN]>,
}

#[derive(Clone, Copy)]
struct RecordOffset {
    physical: u64,
    first_fragment: usize,
}

impl DiskSpine {
    pub(crate) fn logical_end(&self) -> u64 {
        self.logical_end
    }

    pub(crate) fn record_count(&self) -> usize {
        self.offsets.len()
    }

    pub(super) fn extent(&self) -> SpineExtent {
        self.extent
    }

    pub(super) fn identity(&self) -> Result<ArtifactIdentity, String> {
        ArtifactIdentity::of(&self.file).map_err(io_error)
    }

    pub(crate) fn read(
        &self,
        records: &[SpineRecord],
        range: Range<u64>,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let records = &records[..self.record_count()];
        let first = records.partition_point(|record| record.range.end <= range.start);
        let mut buffer = Vec::new();
        for (ordinal, record) in records.iter().enumerate().skip(first) {
            if record.range.start >= range.end {
                break;
            }
            if record.range.is_empty() {
                continue;
            }
            self.read_record(ordinal, &record.range, &range, &mut buffer, out)?;
        }
        Ok(())
    }

    fn read_record(
        &self,
        ordinal: usize,
        record: &Range<u64>,
        range: &Range<u64>,
        buffer: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Result<(), String> {
        let start = range.start.saturating_sub(record.start) as usize;
        let end = (range.end.min(record.end) - record.start) as usize;
        let len = (record.end - record.start) as usize;
        for index in start / CHUNK..end.div_ceil(CHUNK) {
            let offset = index * CHUNK;
            let n = (len + DIGEST - offset).min(CHUNK);
            buffer.resize(HEADER + n + TAG_LEN, 0);
            let record_offset = self.offsets[ordinal];
            let physical = record_offset.physical + (index * (HEADER + CHUNK + TAG_LEN)) as u64;
            self.file
                .read_exact_at(buffer, physical)
                .map_err(io_error)?;
            let (hdr, sealed) = buffer.split_at_mut(HEADER);
            // A valid frame from a sibling generation can have the same logical position.
            if sealed[n..] != self.tags[record_offset.first_fragment + index] {
                return Err("context spine fragment changed after recovery".into());
            }
            let expected = header(ordinal as u64, record.start, len, index as u32);
            open_fragment(&self.key, hdr, &expected, sealed)?;
            out.extend_from_slice(&sealed[start.saturating_sub(offset)..(end - offset).min(CHUNK)]);
        }
        Ok(())
    }
}

pub(super) fn publish(
    session: &openat::Dir,
    dir: &openat::Dir,
    spine: &Spine,
) -> Result<DiskSpine, String> {
    let file = open_regular_at(
        dir,
        "sanitized",
        libc::O_RDWR | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(io_error)?;
    let mut file = BufWriter::new(file);
    let mut hash = Sha256::new();
    let mut stored_len = 0;
    let mut offsets = Vec::with_capacity(spine.records().len());
    let mut tags = Vec::new();
    if let Some(prior) = spine.disk() {
        stored_len = copy_verified(&prior.file, prior.extent, &mut hash, &mut file)?;
        offsets.extend_from_slice(&prior.offsets);
        tags.extend_from_slice(&prior.tags);
    }
    if !spine.pending_records().is_empty() {
        let mut writer = PayloadWriter::open(session, PURPOSE).map_err(|e| e.to_string())?;
        let mut buffer = Vec::with_capacity(CHUNK);
        for record in spine.pending_records() {
            let ordinal = offsets.len() as u64;
            offsets.push(RecordOffset {
                physical: stored_len,
                first_fragment: tags.len(),
            });
            stored_len += write_record(
                &mut writer,
                &mut file,
                (&mut hash, &mut tags),
                &mut buffer,
                ordinal,
                record,
                spine.tail_bytes(record),
            )?;
        }
    }
    file.flush().map_err(io_error)?;
    file.get_ref().sync_all().map_err(io_error)?;
    Ok(DiskSpine {
        file: open_regular_at(dir, "sanitized", libc::O_RDONLY, 0).map_err(io_error)?,
        key: read_key(session)?,
        extent: SpineExtent {
            stored_len,
            records: offsets.len() as u64,
            digest: hash.finalize().into(),
        },
        logical_end: spine.len(),
        offsets,
        tags,
    })
}

fn write_record(
    writer: &mut PayloadWriter,
    file: &mut impl Write,
    proof: (&mut Sha256, &mut Vec<[u8; TAG_LEN]>),
    buffer: &mut Vec<u8>,
    ordinal: u64,
    record: &SpineRecord,
    body: &[u8],
) -> Result<u64, String> {
    let (hash, tags) = proof;
    let total = body.len() + DIGEST;
    let digest = record.content_digest.to_le_bytes();
    let mut stored_len = 0;
    for (index, start) in (0..total).step_by(CHUNK).enumerate() {
        let end = (start + CHUNK).min(total);
        buffer.clear();
        buffer.extend_from_slice(&body[start.min(body.len())..end.min(body.len())]);
        if end > body.len() {
            buffer.extend_from_slice(&digest[start.saturating_sub(body.len())..end - body.len()]);
        }
        let mut hdr = header(ordinal, record.range.start, body.len(), index as u32);
        let tag = writer.seal(&mut hdr, buffer).map_err(|e| e.to_string())?;
        tags.push(tag);
        for bytes in [&hdr[..], buffer.as_slice(), &tag] {
            file.write_all(bytes).map_err(io_error)?;
            hash.update(bytes);
            stored_len += bytes.len() as u64;
        }
    }
    Ok(stored_len)
}

fn io_error(error: std::io::Error) -> String {
    format!("context spine unreadable: {error}")
}

pub(super) fn open(
    dir: &openat::Dir,
    extent: SpineExtent,
    key: PayloadKey,
    logical_limit: usize,
    prefix: &mut CheckpointPrefix,
    checkpoints: Vec<DurableCheckpoint>,
) -> Result<Spine, String> {
    let file = open_regular_at(dir, "sanitized", libc::O_RDONLY, 0).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() != extent.stored_len
        || extent.records > logical_limit as u64 / 12
        || extent.records > extent.stored_len / (HEADER + TAG_LEN + DIGEST) as u64
    {
        return Err("context spine extent disagrees with its manifest".into());
    }
    let mut reader = SpineReader {
        reader: BufReader::new(&file).take(extent.stored_len),
        key: &key,
        hash: Sha256::new(),
        buffer: Vec::with_capacity(CHUNK + TAG_LEN),
        tags: Vec::new(),
    };
    let mut records = Vec::new();
    let mut offsets = Vec::new();
    let mut logical_remaining = logical_limit;
    let mut logical_end = 0;
    let mut checkpoints = checkpoints.into_iter().peekable();
    prefix.verify(&mut checkpoints)?;
    for ordinal in 0..extent.records {
        offsets.push(RecordOffset {
            physical: extent.stored_len - reader.reader.limit(),
            first_fragment: reader.tags.len(),
        });
        let record = reader.record(ordinal, logical_end, &mut logical_remaining, prefix)?;
        logical_end = record.range.end;
        records.push(record);
        prefix.verify(&mut checkpoints)?;
    }
    if checkpoints.next().is_some() {
        return Err("context checkpoint prefix is outside the spine".into());
    }
    if reader.reader.limit() != 0 || <[u8; 32]>::from(reader.hash.finalize()) != extent.digest {
        return Err("context spine stored extent or digest mismatch".into());
    }
    let tags = reader.tags;
    Ok(Spine::from_verified(
        DiskSpine {
            file,
            key,
            extent,
            logical_end,
            offsets,
            tags,
        },
        records,
    ))
}

pub(super) fn read_key(session: &openat::Dir) -> Result<PayloadKey, String> {
    PayloadKey::open_existing(session, PURPOSE).map_err(|error| error.to_string())
}

fn open_fragment(
    key: &PayloadKey,
    hdr: &[u8],
    expected: &[u8; HEADER],
    sealed: &mut [u8],
) -> Result<(), String> {
    if hdr[..HEADER - NONCE_LEN] != expected[..HEADER - NONCE_LEN] {
        return Err("context spine fragment position is invalid".into());
    }
    key.open(hdr, sealed)
        .map_err(|e| format!("context spine: {e}"))
}

struct SpineReader<'a, R> {
    reader: R,
    key: &'a PayloadKey,
    hash: Sha256,
    buffer: Vec<u8>,
    tags: Vec<[u8; TAG_LEN]>,
}

impl<R: Read> SpineReader<'_, R> {
    fn record(
        &mut self,
        ordinal: u64,
        start: u64,
        budget: &mut usize,
        prefix: &mut CheckpointPrefix,
    ) -> Result<SpineRecord, String> {
        let mut hdr = [0; HEADER];
        self.reader.read_exact(&mut hdr).map_err(io_error)?;
        let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
        *budget = budget
            .checked_sub(len + 12)
            .ok_or("context spine exceeds its logical byte bound")?;
        let mut stored_digest = [0; DIGEST];
        let mut content_digest = digest(&[]);
        let mut handle_digest = digest(&start.to_le_bytes());
        prefix.start(len);
        for (index, offset) in (0..len + DIGEST).step_by(CHUNK).enumerate() {
            if index != 0 {
                self.reader.read_exact(&mut hdr).map_err(io_error)?;
            }
            let n = (len + DIGEST - offset).min(CHUNK);
            self.buffer.resize(n + TAG_LEN, 0);
            self.reader.read_exact(&mut self.buffer).map_err(io_error)?;
            self.hash.update(hdr);
            self.hash.update(&self.buffer);
            self.tags.push(self.buffer[n..].try_into().unwrap());
            let expected = header(ordinal, start, len, index as u32);
            open_fragment(self.key, &hdr, &expected, &mut self.buffer)?;
            let payload = n.min(len.saturating_sub(offset));
            let bytes = &self.buffer[..payload];
            content_digest = extend_digest(content_digest, bytes);
            handle_digest = extend_digest(handle_digest, bytes);
            prefix.update(bytes);
            if n != payload {
                let at = (offset + payload).saturating_sub(len);
                stored_digest[at..at + n - payload].copy_from_slice(&self.buffer[payload..n]);
            }
        }
        if content_digest != u64::from_le_bytes(stored_digest) {
            return Err("context spine record digest mismatch".into());
        }
        prefix.end(content_digest);
        Ok(SpineRecord {
            handle: format!("sanitized-{handle_digest:016x}"),
            range: start..start + len as u64,
            content_digest,
        })
    }
}

pub(super) fn verify_stored(dir: &openat::Dir, prior: &DiskSpine) -> Result<(), String> {
    let file = open_regular_at(dir, "sanitized", libc::O_RDONLY, 0).map_err(io_error)?;
    if ArtifactIdentity::of(&file).map_err(io_error)? != prior.identity()? {
        return Err("context spine changed while linking".into());
    }
    copy_verified(
        &file,
        prior.extent,
        &mut Sha256::new(),
        &mut std::io::sink(),
    )?;
    Ok(())
}

fn copy_verified(
    file: &File,
    extent: SpineExtent,
    hash: &mut Sha256,
    out: &mut impl Write,
) -> Result<u64, String> {
    if file.metadata().map_err(io_error)?.len() != extent.stored_len {
        return Err("context spine stored extent or digest mismatch".into());
    }
    let mut scratch = [0; CHUNK];
    let mut at = 0;
    while at < extent.stored_len {
        let n = ((extent.stored_len - at) as usize).min(scratch.len());
        let bytes = &mut scratch[..n];
        file.read_exact_at(bytes, at).map_err(io_error)?;
        hash.update(&*bytes);
        out.write_all(bytes).map_err(io_error)?;
        at += n as u64;
    }
    if <[u8; 32]>::from(hash.clone().finalize()) != extent.digest {
        return Err("context spine stored extent or digest mismatch".into());
    }
    Ok(at)
}
