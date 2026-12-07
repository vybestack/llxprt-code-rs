//! Append-only, byte-addressable sanitized spine with framed records.
//!
//! Records are framed `[u32 length][bytes][u64 digest]`. Loading validates every frame
//! and drops a corrupt tail, reporting how many records were recovered away. Reads are
//! range reads with bounded pages, so a caller can paginate without unbounded allocation.

use crate::context_kernel::canonical::{digest, digest_parts};
use std::ops::Range;

use std::sync::Arc;

/// A verified prefix whose bytes can be read without retaining them in memory.
pub(crate) trait SpinePrefix: Send + Sync {
    fn logical_end(&self) -> u64;
    fn record_count(&self) -> usize;
    fn read(
        &self,
        records: &[SpineRecord],
        range: Range<u64>,
        out: &mut Vec<u8>,
    ) -> Result<(), String>;
}

/// One framed record in the spine.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SpineRecord {
    pub handle: String,
    pub range: Range<u64>,
    pub content_digest: u64,
}

/// One admitted sanitized record with its stored handle.
///
/// Handles are content-stable: `sanitized-<16 hex of frame digest>` where the
/// frame digest covers the payload and the preceding byte length, so the same
/// payload at the same spine position resolves to the same handle before and
/// after a reload (issue #102).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpineFrame {
    pub handle: String,
    pub bytes: Vec<u8>,
    pub content_digest: u64,
}

impl SpineFrame {
    /// The canonical content-stable handle for the frame that would start at
    /// byte offset `preceding_len`.
    pub fn canonical_handle(preceding_len: u64, bytes: &[u8]) -> String {
        let position = preceding_len.to_le_bytes();
        format!(
            "sanitized-{:016x}",
            digest_parts([position.as_slice(), bytes])
        )
    }
}

/// Errors raised by typed framed loading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpineLoadError {
    /// A frame is truncated, has a bad length, or fails its digest.
    CorruptFrame {
        /// Zero-based index of the first bad frame.
        index: usize,
        /// How many frames validated before the failure.
        good_records: usize,
    },
}

/// Errors raised by the spine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpineError {
    RangeOutside { start: u64, end: u64, len: u64 },
    StoredFrame(String),
}

/// Append-only spine, with either a resident prefix or a verified disk prefix.
pub struct Spine {
    bytes: Vec<u8>,
    prefix: Option<Arc<dyn SpinePrefix>>,
    records: Vec<SpineRecord>,
    /// How many tail FRAMES the last in-process salvage dropped. The salvage
    /// stops at the first frame that fails validation, so this is a count of
    /// frames (each dropped frame carries one record), not a boolean.
    dropped_tail_frames: usize,
}

/// One bounded page of a range read.
pub struct Page {
    pub bytes: Vec<u8>,
    /// Range still unread, when the page hit the bound.
    pub remaining: Option<Range<u64>>,
}

impl Spine {
    /// Creates an empty spine.
    pub fn new() -> Self {
        Self {
            bytes: Vec::new(),
            prefix: None,
            records: Vec::new(),
            dropped_tail_frames: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn resident_payload_bytes(&self) -> usize {
        self.bytes.len()
    }

    /// Total bytes in the spine.
    pub fn len(&self) -> u64 {
        self.prefix
            .as_ref()
            .map_or(0, |prefix| prefix.logical_end())
            + self.bytes.len() as u64
    }

    /// Whether the spine is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Records appended so far.
    pub fn records(&self) -> &[SpineRecord] {
        &self.records
    }

    /// How many tail frames the last in-process salvage dropped. Honest
    /// crash-salvage reporting: each dropped frame is one record's worth of
    /// bytes recovered away, so the count is reported as the number of frames
    /// dropped rather than collapsed into a mere yes/no.
    pub fn recovered_tail_records(&self) -> usize {
        self.dropped_tail_frames
    }

    /// The stored bytes of one record, exactly as `encode` frames them.
    ///
    /// Checkpoint digests are computed over a record prefix, so the prefix
    /// encoder and `encode` must agree byte for byte on what one record is.
    pub fn record_bytes(&self, record: &SpineRecord) -> &[u8] {
        assert!(
            self.prefix.is_none(),
            "record_bytes requires a standalone spine"
        );
        self.tail_bytes(record)
    }

    pub(crate) fn tail_bytes(&self, record: &SpineRecord) -> &[u8] {
        let base = self
            .prefix
            .as_ref()
            .map_or(0, |prefix| prefix.logical_end());
        &self.bytes[(record.range.start - base) as usize..(record.range.end - base) as usize]
    }

    pub(crate) fn pending_records(&self) -> &[SpineRecord] {
        &self.records[self
            .prefix
            .as_ref()
            .map_or(0, |prefix| prefix.record_count())..]
    }

    pub(crate) fn from_verified(prefix: Arc<dyn SpinePrefix>, records: Vec<SpineRecord>) -> Self {
        Self {
            prefix: Some(prefix),
            records,
            ..Self::new()
        }
    }

    pub(crate) fn bind(&mut self, prefix: Arc<dyn SpinePrefix>) {
        assert_eq!(prefix.logical_end(), self.len());
        assert_eq!(prefix.record_count(), self.records.len());
        self.prefix = Some(prefix);
        self.bytes = Vec::new();
    }

    /// Appends sanitized bytes; the spine is append-only, so no range ever moves.
    pub fn append(&mut self, handle: &str, bytes: &[u8]) -> Range<u64> {
        let start = self.len();
        self.bytes.extend_from_slice(bytes);
        let range = start..self.len();
        self.records.push(SpineRecord {
            handle: handle.to_string(),
            range: range.clone(),
            content_digest: digest(bytes),
        });
        range
    }

    /// Reads one bounded page of `range`.
    pub fn read_page(&self, range: Range<u64>, limit: usize) -> Result<Page, SpineError> {
        let len = self.len();
        if range.start > range.end || range.end > len {
            return Err(SpineError::RangeOutside {
                start: range.start,
                end: range.end,
                len,
            });
        }
        let wanted = (range.end - range.start) as usize;
        let take = wanted.min(limit);
        let end = range.start + take as u64;
        let mut bytes = Vec::with_capacity(take);
        let disk_end = self
            .prefix
            .as_ref()
            .map_or(0, |prefix| prefix.logical_end());
        if let Some(prefix) = &self.prefix {
            if range.start < end.min(disk_end) {
                prefix
                    .read(
                        &self.records[..prefix.record_count()],
                        range.start..end.min(disk_end),
                        &mut bytes,
                    )
                    .map_err(SpineError::StoredFrame)?;
            }
        }
        if end > disk_end {
            bytes.extend_from_slice(
                &self.bytes
                    [(range.start.max(disk_end) - disk_end) as usize..(end - disk_end) as usize],
            );
        }
        let remaining = if take < wanted {
            Some((range.start + take as u64)..range.end)
        } else {
            None
        };
        Ok(Page { bytes, remaining })
    }

    /// Reads a full range, refusing ranges larger than `max`.
    pub fn read(&self, range: Range<u64>, max: usize) -> Result<Vec<u8>, SpineError> {
        let page = self.read_page(range.clone(), max)?;
        if page.remaining.is_some() {
            return Err(SpineError::RangeOutside {
                start: range.start,
                end: range.end,
                len: self.len(),
            });
        }
        Ok(page.bytes)
    }

    /// Encodes every record with framing.
    pub fn encode(&self) -> Vec<u8> {
        assert!(self.prefix.is_none(), "encode requires a standalone spine");
        let mut out = Vec::new();
        for record in &self.records {
            let bytes = &self.bytes[record.range.start as usize..record.range.end as usize];
            out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(bytes);
            out.extend_from_slice(&record.content_digest.to_le_bytes());
        }
        out
    }

    /// Loads framed records, failing closed with the index of the first
    /// corrupt frame instead of silently truncating the spine (issue #102).
    pub fn load_typed(encoded: &[u8]) -> Result<Self, SpineLoadError> {
        let mut spine = Spine::new();
        let mut cursor = 0usize;
        let mut index = 0usize;
        while cursor < encoded.len() {
            let Some(record) = frame_at(encoded, cursor) else {
                return Err(SpineLoadError::CorruptFrame {
                    index,
                    good_records: spine.records.len(),
                });
            };
            let (bytes, content_digest, next) = record;
            if digest(bytes) != content_digest {
                return Err(SpineLoadError::CorruptFrame {
                    index,
                    good_records: spine.records.len(),
                });
            }
            let handle = SpineFrame::canonical_handle(spine.len(), bytes);
            spine.append(&handle, bytes);
            cursor = next;
            index += 1;
        }
        Ok(spine)
    }

    /// Loads framed records, dropping a corrupt tail instead of failing the whole spine.
    ///
    /// In-process salvage path; the durable loader is [`Spine::load_typed`].
    pub fn load(encoded: &[u8]) -> Self {
        let mut spine = Spine::new();
        let mut cursor = 0usize;
        while cursor < encoded.len() {
            let Some(record) = frame_at(encoded, cursor) else {
                break;
            };
            let (bytes, content_digest, next) = record;
            if digest(bytes) != content_digest {
                break;
            }
            let handle = SpineFrame::canonical_handle(spine.len(), bytes);
            spine.append(&handle, bytes);
            cursor = next;
        }
        // Count EVERY tail frame the salvage dropped, not merely whether the
        // salvage stopped early: frames after the first invalid one are
        // dropped with it even when they individually validate, because a
        // spine cannot resume past a frame it could not verify. A trailing
        // partial frame counts as one dropped frame too, so a truncated run
        // is reported as the number of frames recovered away rather than
        // collapsed into a yes/no (the accessor reports this count).
        let mut dropped = 0usize;
        while cursor < encoded.len() {
            match frame_at(encoded, cursor) {
                Some((_, _, next)) => {
                    dropped += 1;
                    cursor = next;
                }
                None => {
                    dropped += 1;
                    break;
                }
            }
        }
        spine.dropped_tail_frames = dropped;
        spine
    }
}

fn frame_at(encoded: &[u8], cursor: usize) -> Option<(&[u8], u64, usize)> {
    if cursor + 4 > encoded.len() {
        return None;
    }
    let length = u32::from_le_bytes(encoded[cursor..cursor + 4].try_into().ok()?) as usize;
    let body = cursor + 4;
    if body + length + 8 > encoded.len() {
        return None;
    }
    let bytes = &encoded[body..body + length];
    let digest_at = body + length;
    let content_digest = u64::from_le_bytes(encoded[digest_at..digest_at + 8].try_into().ok()?);
    Some((bytes, content_digest, digest_at + 8))
}

impl Default for Spine {
    fn default() -> Self {
        Self::new()
    }
}
