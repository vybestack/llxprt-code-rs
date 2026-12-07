//! Format 11 protects payloads in the round archive, provider ledger and sanitized spine.
//! The session root secret is stored separately; a copy containing that secret can read
//! the payloads. File identities, counts, lengths, offsets and access patterns stay visible.
//! Session and transcript files, policy metadata and envelope summaries are not encrypted
//! by these codecs. This is not rollback protection.

use std::io::{Read, Write};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{keyed_digest, open_regular_at, payload_crypto::*};
use crate::context_store::spine::Spine;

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

pub(super) fn publish(
    session: &openat::Dir,
    dir: &openat::Dir,
    spine: &Spine,
) -> Result<SpineExtent, String> {
    let mut file = open_regular_at(
        dir,
        "sanitized",
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )
    .map_err(io_error)?;
    let mut hash = Sha256::new();
    let mut stored_len = 0;
    let mut writer = PayloadWriter::open(session, PURPOSE).map_err(|e| e.to_string())?;
    let mut buffer = Vec::with_capacity(CHUNK);
    for (ordinal, record) in spine.records().iter().enumerate() {
        let body = spine.record_bytes(record);
        let total = body.len() + DIGEST;
        let digest = record.content_digest.to_le_bytes();
        for (index, start) in (0..total).step_by(CHUNK).enumerate() {
            let end = (start + CHUNK).min(total);
            buffer.clear();
            buffer.extend_from_slice(&body[start.min(body.len())..end.min(body.len())]);
            if end > body.len() {
                buffer
                    .extend_from_slice(&digest[start.saturating_sub(body.len())..end - body.len()]);
            }
            let mut hdr = header(ordinal as u64, record.range.start, body.len(), index as u32);
            let tag = writer
                .seal(&mut hdr, &mut buffer)
                .map_err(|e| e.to_string())?;
            for bytes in [&hdr[..], &buffer, &tag] {
                file.write_all(bytes).map_err(io_error)?;
                hash.update(bytes);
                stored_len += bytes.len() as u64;
            }
        }
    }
    file.sync_all().map_err(io_error)?;
    Ok(SpineExtent {
        stored_len,
        records: spine.records().len() as u64,
        digest: hash.finalize().into(),
    })
}

fn io_error(error: std::io::Error) -> String {
    format!("context spine unreadable: {error}")
}

pub(super) fn open(
    dir: &openat::Dir,
    extent: SpineExtent,
    key: &PayloadKey,
    logical_limit: usize,
) -> Result<Spine, String> {
    let file = open_regular_at(dir, "sanitized", libc::O_RDONLY, 0).map_err(io_error)?;
    if file.metadata().map_err(io_error)?.len() != extent.stored_len
        || extent.records > logical_limit as u64 / 12
    {
        return Err("context spine extent disagrees with its manifest".into());
    }
    let mut reader = SpineReader {
        reader: file.take(extent.stored_len),
        key,
        hash: Sha256::new(),
        buffer: Vec::with_capacity(CHUNK + TAG_LEN),
    };
    let mut spine = Spine::new();
    let mut logical_remaining = logical_limit;
    for ordinal in 0..extent.records {
        reader.record(&mut spine, ordinal, &mut logical_remaining)?;
    }
    if reader.reader.limit() != 0 || <[u8; 32]>::from(reader.hash.finalize()) != extent.digest {
        return Err("context spine stored extent or digest mismatch".into());
    }
    Ok(spine)
}

pub(super) fn read_key(session: &openat::Dir) -> Result<PayloadKey, String> {
    PayloadKey::open_existing(session, PURPOSE).map_err(|error| error.to_string())
}

struct SpineReader<'a, R> {
    reader: R,
    key: &'a PayloadKey,
    hash: Sha256,
    buffer: Vec<u8>,
}

impl<R: Read> SpineReader<'_, R> {
    fn record(
        &mut self,
        spine: &mut Spine,
        ordinal: u64,
        budget: &mut usize,
    ) -> Result<(), String> {
        let mut hdr = [0; HEADER];
        self.reader.read_exact(&mut hdr).map_err(io_error)?;
        let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
        *budget = budget
            .checked_sub(len + 12)
            .ok_or_else(|| "context spine exceeds its logical byte bound".to_string())?;
        let start = spine.len();
        let mut digest = [0; DIGEST];
        for (index, offset) in (0..len + DIGEST).step_by(CHUNK).enumerate() {
            if index != 0 {
                self.reader.read_exact(&mut hdr).map_err(io_error)?;
            }
            let expected = header(ordinal, start, len, index as u32);
            if hdr[..HEADER - NONCE_LEN] != expected[..HEADER - NONCE_LEN] {
                return Err("context spine fragment position is invalid".into());
            }
            let n = (len + DIGEST - offset).min(CHUNK);
            self.buffer.resize(n + TAG_LEN, 0);
            self.reader.read_exact(&mut self.buffer).map_err(io_error)?;
            self.hash.update(hdr);
            self.hash.update(&self.buffer);
            self.key
                .open(&hdr, &mut self.buffer)
                .map_err(|e| format!("context spine: {e}"))?;
            let payload = n.min(len.saturating_sub(offset));
            spine.extend_verified_bytes(&self.buffer[..payload]);
            if n != payload {
                let start = (offset + payload).saturating_sub(len);
                digest[start..start + n - payload].copy_from_slice(&self.buffer[payload..n]);
            }
        }
        spine.finish_verified_record(start, u64::from_le_bytes(digest))
    }
}

pub(super) fn verify_stored(dir: &openat::Dir, extent: SpineExtent) -> Result<(), String> {
    let file = open_regular_at(dir, "sanitized", libc::O_RDONLY, 0).map_err(io_error)?;
    let mut file = file.take(extent.stored_len + 1);
    let mut hash = Sha256::new();
    let read = std::io::copy(&mut file, &mut hash).map_err(io_error)?;
    if read != extent.stored_len || <[u8; 32]>::from(hash.finalize()) != extent.digest {
        return Err("context spine stored extent or digest mismatch".into());
    }
    Ok(())
}
