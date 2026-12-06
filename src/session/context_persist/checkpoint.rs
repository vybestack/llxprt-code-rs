use serde::Serialize;
use std::cell::Cell;

/// One durable checkpoint line: what a crash-safe publication actually
/// recorded, so a reopened store can verify its recovered spine against the
/// checkpoint it claims to resume from.
///
/// The digest is computed over **exactly the content the line claims**: the
/// first `applied` spine records, encoded, which is the same prefix a reloaded
/// store recovers from those records. The old code stamped every line with the
/// digest and length of the whole final spine, so a line naming `applied = k`
/// carried a digest of content that did not exist at that checkpoint: the line
/// could not be verified against the state it describes (108).
#[derive(Serialize)]
pub(crate) struct DurableCheckpoint {
    /// Applied spine records at checkpoint time.
    pub(crate) applied: u64,
    /// Encoded byte length of the first `applied` spine records.
    pub(crate) spine_len: u64,
    /// Digest of the encoded first `applied` spine records.
    pub(crate) spine_digest: u64,
    /// Policy logical time that produced the checkpoint.
    pub(crate) logical_time: u64,
}

impl DurableCheckpoint {
    /// The checkpoint for `applied` records, digested over exactly the prefix
    /// the line names.
    pub(crate) fn at(
        spine: &crate::context_store::spine::Spine,
        applied: u64,
        logical_time: u64,
        cache: &Cell<Option<(u64, u64, u64)>>,
    ) -> Self {
        let (cached_applied, spine_len, spine_digest) = match cache.get() {
            Some((cached_applied, spine_len, spine_digest)) if cached_applied == applied => {
                (cached_applied, spine_len, spine_digest)
            }
            _ => {
                let covered = encoded_spine_prefix(spine, applied);
                let spine_len = covered.len() as u64;
                let spine_digest = crate::context_kernel::canonical::digest(&covered);
                cache.set(Some((applied, spine_len, spine_digest)));
                (applied, spine_len, spine_digest)
            }
        };
        Self {
            applied: cached_applied,
            spine_len,
            spine_digest,
            logical_time,
        }
    }
}

/// Encodes exactly the first `applied` spine records: the same content a
/// reloaded store recovers from that many records, so a checkpoint's
/// `spine_len` and `spine_digest` describe content that actually exists at the
/// checkpoint's position (108).
///
/// `applied` is clamped to the record count; the result is always the encoding
/// of a whole number of frames, never a partial frame.
fn encoded_spine_prefix(spine: &crate::context_store::spine::Spine, applied: u64) -> Vec<u8> {
    let records = spine.records();
    let applied = (applied as usize).min(records.len());
    let mut out = Vec::new();
    for record in records.iter().take(applied) {
        let bytes = spine.record_bytes(record);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
        out.extend_from_slice(&record.content_digest.to_le_bytes());
    }
    out
}
