//! Authenticated frames of one neutral request record.
//!
//! A record is the compact JSON of one request. It is cut into frames of at most
//! [`FRAME_PAYLOAD`] bytes. Each frame carries a header, its AES-256-GCM ciphertext and a
//! detached tag. The header chains to the previous frame of the same record; the
//! associated data binds the frame to the session, the branch and epoch that sealed it,
//! its record index and the digest of the previous record, so frames cannot be
//! reordered, dropped, truncated or spliced into another chain.

use std::fs::File;
use std::io::{self, Write};
use std::os::unix::fs::FileExt as _;

use serdes_ai::core::ModelRequest;
use sha2::{Digest as _, Sha256};

use super::index::Row;
use crate::session::keyed_digest::constant_time_eq;
use crate::session::payload_crypto::{PayloadKey, PayloadWriter, NONCE_LEN, TAG_LEN};
use crate::session::StoreError;

pub(crate) type Digest = [u8; 32];
pub(super) const ZERO: Digest = [0; 32];

const MAGIC: &[u8; 8] = b"LLXPR012";
pub(super) const HEADER_LEN: usize = 8 + 16 + 32 + NONCE_LEN;
pub(crate) const FRAME_PAYLOAD: usize = 64 * 1024;
pub(super) const FRAME_OVERHEAD: usize = HEADER_LEN + TAG_LEN;
pub(super) const FRAMES_PER_RECORD_MAX: usize = 512;
/// Largest JSON encoding of one request.
pub(crate) const RECORD_JSON_MAX: usize = FRAMES_PER_RECORD_MAX * FRAME_PAYLOAD;
/// Cap on decoded record and parser allocation together.
pub(crate) const DECODE_BUDGET: u64 = 64 << 20;
/// Conservative heap cost charged for each JSON value, on top of its encoded bytes.
const ELEMENT_COST: u64 = 48;

pub(super) const FRAMES_PURPOSE: &[u8] = b"llxprt request prefix frames v12";
pub(super) const MANIFEST_PURPOSE: &[u8] = b"llxprt request prefix manifest v12";
const AAD_DOMAIN: &[u8] = b"llxprt prefix frame aad v12\0";
const FRAME_DOMAIN: &[u8] = b"prefix-frame-v12\0";
const RECORD_DOMAIN: &[u8] = b"prefix-record-v12\0";

pub(super) fn frame_count(json_len: usize) -> usize {
    json_len.div_ceil(FRAME_PAYLOAD).max(1)
}

/// Bytes one record occupies in a pack.
pub(super) fn stored_len(json_len: u32) -> u64 {
    u64::from(json_len) + frame_count(json_len as usize) as u64 * FRAME_OVERHEAD as u64
}

fn payload_len(json_len: usize, frame: usize, count: usize) -> usize {
    if frame + 1 < count {
        FRAME_PAYLOAD
    } else {
        json_len - FRAME_PAYLOAD * (count - 1)
    }
}

fn corrupt(message: &str) -> StoreError {
    StoreError::Corrupt(format!("request prefix {message}"))
}

/// Where a record was sealed: the coordinates its frames authenticate.
pub(super) struct Origin<'a> {
    pub session: &'a str,
    pub branch: &'a str,
    pub epoch: u64,
    pub index: u64,
    pub previous: Digest,
}

fn associated_data(origin: &Origin<'_>, header: &[u8], out: &mut Vec<u8>) {
    out.clear();
    out.extend_from_slice(AAD_DOMAIN);
    for text in [origin.session, origin.branch] {
        out.extend_from_slice(&(text.len() as u32).to_le_bytes());
        out.extend_from_slice(text.as_bytes());
    }
    out.extend_from_slice(&origin.epoch.to_le_bytes());
    out.extend_from_slice(&origin.index.to_le_bytes());
    out.extend_from_slice(&origin.previous);
    out.extend_from_slice(header);
}

fn header(
    record_len: usize,
    frame: usize,
    count: usize,
    payload: usize,
    previous: &Digest,
) -> [u8; HEADER_LEN] {
    let mut header = [0; HEADER_LEN];
    header[..8].copy_from_slice(MAGIC);
    header[8..12].copy_from_slice(&(record_len as u32).to_le_bytes());
    header[12..16].copy_from_slice(&(frame as u32).to_le_bytes());
    header[16..20].copy_from_slice(&(count as u32).to_le_bytes());
    header[20..24].copy_from_slice(&(payload as u32).to_le_bytes());
    header[24..56].copy_from_slice(previous);
    header
}

fn frame_digest(parts: &[&[u8]]) -> Digest {
    let mut hash = Sha256::new_with_prefix(FRAME_DOMAIN);
    for part in parts {
        hash.update(part);
    }
    hash.finalize().into()
}

/// Digest of one stored record: every exact stored frame, in order.
pub(super) fn record_hasher() -> Sha256 {
    Sha256::new_with_prefix(RECORD_DOMAIN)
}

/// Estimates the heap a JSON text needs once decoded, before anything is allocated.
///
/// It counts encoded bytes plus a fixed cost for each value separator or opener outside
/// a string. This is a conservative estimate, not a measurement of the parser.
#[derive(Default)]
pub(super) struct DecodeBudget {
    in_string: bool,
    escaped: bool,
    bytes: u64,
    elements: u64,
}

impl DecodeBudget {
    pub(super) fn scan(&mut self, bytes: &[u8]) {
        self.bytes += bytes.len() as u64;
        for &byte in bytes {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                }
            } else if byte == b'"' {
                self.in_string = true;
            } else if matches!(byte, b',' | b'[' | b'{') {
                self.elements += 1;
            }
        }
    }

    pub(super) fn check(&self) -> Result<(), StoreError> {
        if self.bytes > RECORD_JSON_MAX as u64
            || self.bytes + self.elements * ELEMENT_COST > DECODE_BUDGET
        {
            return Err(StoreError::Invalid(
                "request record exceeds the request prefix decode budget".into(),
            ));
        }
        Ok(())
    }
}

impl Write for DecodeBudget {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.scan(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// One record that has been sealed and written.
pub(super) struct Sealed {
    pub digest: Digest,
    pub json_len: u32,
    pub stored: u64,
}

struct Sealer<'a, W: Write> {
    writer: &'a mut PayloadWriter,
    out: &'a mut W,
    origin: &'a Origin<'a>,
    record_len: usize,
    count: usize,
    next: usize,
    previous_frame: Digest,
    payload: Vec<u8>,
    aad: Vec<u8>,
    record: Sha256,
    stored: u64,
    failure: Option<StoreError>,
}

impl<W: Write> Sealer<'_, W> {
    fn seal_frame(&mut self) -> Result<(), StoreError> {
        let mut header = header(
            self.record_len,
            self.next,
            self.count,
            self.payload.len(),
            &self.previous_frame,
        );
        associated_data(self.origin, &header, &mut self.aad);
        let tag = self.writer.seal(&mut self.aad, &mut self.payload)?;
        header[HEADER_LEN - NONCE_LEN..].copy_from_slice(&self.aad[self.aad.len() - NONCE_LEN..]);
        self.previous_frame = frame_digest(&[&header, &self.payload, &tag]);
        for part in [&header[..], &self.payload, &tag] {
            self.record.update(part);
            self.out
                .write_all(part)
                .map_err(|error| StoreError::Io(format!("write request prefix pack: {error}")))?;
        }
        self.stored += (HEADER_LEN + self.payload.len() + TAG_LEN) as u64;
        self.next += 1;
        self.payload.clear();
        Ok(())
    }
}

impl<W: Write> Write for Sealer<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.next >= self.count {
            return Err(io::Error::other("request record grew while sealing"));
        }
        let want = payload_len(self.record_len, self.next, self.count);
        let take = bytes.len().min(want - self.payload.len());
        self.payload.extend_from_slice(&bytes[..take]);
        if self.payload.len() == want {
            if let Err(error) = self.seal_frame() {
                self.failure = Some(error);
                return Err(io::Error::other("request prefix frame was not sealed"));
            }
        }
        Ok(take)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Counts and checks one request's JSON, then seals it into frames written to `out`.
///
/// The request is serialized twice, once to learn its exact length for the frame headers
/// and once into the frame buffer, so no record-sized plaintext buffer exists.
pub(super) fn seal_record<W: Write>(
    writer: &mut PayloadWriter,
    out: &mut W,
    origin: &Origin<'_>,
    request: &ModelRequest,
) -> Result<Sealed, StoreError> {
    let mut budget = DecodeBudget::default();
    serde_json::to_writer(&mut budget, request)
        .map_err(|error| StoreError::Invalid(format!("encode request prefix record: {error}")))?;
    budget.check()?;
    let record_len = budget.bytes as usize;
    let count = frame_count(record_len);
    let mut sealer = Sealer {
        writer,
        out,
        origin,
        record_len,
        count,
        next: 0,
        previous_frame: ZERO,
        payload: Vec::with_capacity(payload_len(record_len, 0, count)),
        aad: Vec::new(),
        record: record_hasher(),
        stored: 0,
        failure: None,
    };
    if let Err(error) = serde_json::to_writer(&mut sealer, request) {
        return Err(sealer.failure.take().unwrap_or_else(|| {
            StoreError::Invalid(format!("encode request prefix record: {error}"))
        }));
    }
    if sealer.next != count || !sealer.payload.is_empty() {
        return Err(StoreError::Invalid(
            "request record changed length while sealing".into(),
        ));
    }
    Ok(Sealed {
        digest: sealer.record.finalize().into(),
        json_len: record_len as u32,
        stored: sealer.stored,
    })
}

/// Reusable buffers for reading frames: one frame and the associated data.
#[derive(Default)]
pub(super) struct Scratch {
    frame: Vec<u8>,
    aad: Vec<u8>,
}

/// Reads, authenticates and decrypts the record `row` names, appending its JSON to `sink`.
///
/// Framing, position, the previous-frame chain, every tag and the stored-record digest are
/// checked before the caller can use any byte. A short read is corruption.
pub(super) fn read_record(
    scratch: &mut Scratch,
    file: &File,
    key: &PayloadKey,
    session: &str,
    branch: &str,
    row: &Row,
    mut sink: Option<&mut Vec<u8>>,
) -> Result<(), StoreError> {
    let len = row.json_len as usize;
    if len == 0 || len > RECORD_JSON_MAX {
        return Err(corrupt("record length is outside its limits"));
    }
    let count = frame_count(len);
    let origin = Origin {
        session,
        branch,
        epoch: row.epoch,
        index: row.index,
        previous: row.predecessor,
    };
    let mut offset = row.offset;
    let mut previous_frame = ZERO;
    let mut record = record_hasher();
    for frame in 0..count {
        let payload = payload_len(len, frame, count);
        let frame_len = HEADER_LEN + payload + TAG_LEN;
        scratch.frame.resize(frame_len, 0);
        file.read_exact_at(&mut scratch.frame, offset)
            .map_err(|error| corrupt(&format!("frame is unreadable or truncated: {error}")))?;
        let expected = header(len, frame, count, payload, &previous_frame);
        if scratch.frame[..HEADER_LEN - NONCE_LEN] != expected[..HEADER_LEN - NONCE_LEN] {
            return Err(corrupt("frame header does not match its position"));
        }
        record.update(&scratch.frame);
        previous_frame = frame_digest(&[&scratch.frame]);
        associated_data(&origin, &scratch.frame[..HEADER_LEN], &mut scratch.aad);
        key.open(&scratch.aad, &mut scratch.frame[HEADER_LEN..])
            .map_err(|_| corrupt("frame authentication failed"))?;
        if let Some(sink) = sink.as_deref_mut() {
            sink.extend_from_slice(&scratch.frame[HEADER_LEN..HEADER_LEN + payload]);
        }
        offset += frame_len as u64;
    }
    let digest: Digest = record.finalize().into();
    if !constant_time_eq(&digest, &row.digest) {
        return Err(corrupt("record digest does not match the index"));
    }
    Ok(())
}
