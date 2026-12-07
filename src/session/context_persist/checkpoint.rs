use crate::context_store::spine::{Spine, SpineRecord};
use crate::session::keyed_digest::Hmac;
use serde::{Deserialize, Serialize};
use std::cell::Cell;

/// Exact logical prefix: for each named record, little-endian u32 length,
/// plaintext body, then little-endian u64 content digest. The stamp is the
/// first eight bytes of the format-11 checkpoint HMAC-SHA256, little endian.
#[derive(Deserialize, Serialize)]
pub(crate) struct DurableCheckpoint {
    pub(crate) applied: u64,
    pub(crate) spine_len: u64,
    pub(crate) spine_digest: u64,
    pub(crate) logical_time: u64,
}

impl DurableCheckpoint {
    pub(crate) fn at(
        spine: &Spine,
        applied: u64,
        logical_time: u64,
        key: &[u8; 32],
        cache: &Cell<Option<(u64, u64, u64)>>,
    ) -> Self {
        let (spine_len, spine_digest) = match cache.get() {
            Some((count, len, digest)) if count == applied => (len, digest),
            _ => {
                let (len, digest) = prefix(spine, key, applied);
                cache.set(Some((applied, len, digest)));
                (len, digest)
            }
        };
        Self {
            applied,
            spine_len,
            spine_digest,
            logical_time,
        }
    }
}

fn add(hash: &mut Hmac, spine: &Spine, record: &SpineRecord) -> u64 {
    let bytes = spine.record_bytes(record);
    hash.update(&(bytes.len() as u32).to_le_bytes());
    hash.update(bytes);
    hash.update(&record.content_digest.to_le_bytes());
    bytes.len() as u64 + 12
}

fn stamp(hash: Hmac) -> u64 {
    u64::from_le_bytes(hash.finalize()[..8].try_into().unwrap())
}

fn prefix(spine: &Spine, key: &[u8; 32], applied: u64) -> (u64, u64) {
    let mut hash = Hmac::new(key);
    let len = spine.records()[..applied as usize]
        .iter()
        .map(|record| add(&mut hash, spine, record))
        .sum();
    (len, stamp(hash))
}

pub(in crate::session) fn verify(
    spine: &Spine,
    key: &[u8; 32],
    bytes: &[u8],
) -> Result<(), String> {
    let mut hash = Hmac::new(key);
    let mut at = 0;
    let mut len = 0;
    for line in bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        let checkpoint: DurableCheckpoint = serde_json::from_slice(line)
            .map_err(|error| format!("context checkpoint is invalid: {error}"))?;
        let end =
            usize::try_from(checkpoint.applied).map_err(|_| "invalid checkpoint record count")?;
        let records = spine
            .records()
            .get(at..end)
            .ok_or("context checkpoint prefix is outside the spine")?;
        len += records
            .iter()
            .map(|record| add(&mut hash, spine, record))
            .sum::<u64>();
        if checkpoint.spine_len != len || checkpoint.spine_digest != stamp(hash.clone()) {
            return Err("context checkpoint prefix digest or length mismatch".into());
        }
        at = end;
    }
    Ok(())
}
