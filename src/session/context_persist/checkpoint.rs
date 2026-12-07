use crate::context_store::spine::Spine;
use crate::session::keyed_digest::Hmac;
use serde::{Deserialize, Serialize};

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
    pub(in crate::session) fn at(
        spine: &Spine,
        logical_time: u64,
        prefix: &mut CheckpointPrefix,
    ) -> Self {
        for record in &spine.records()[prefix.count as usize..] {
            let bytes = spine.tail_bytes(record);
            prefix.start(bytes.len());
            prefix.update(bytes);
            prefix.end(record.content_digest);
        }
        Self {
            applied: prefix.count,
            spine_len: prefix.len,
            spine_digest: prefix.stamp(),
            logical_time,
        }
    }
}

pub(in crate::session) struct CheckpointPrefix {
    count: u64,
    len: u64,
    hash: Hmac,
}

impl CheckpointPrefix {
    pub(in crate::session) fn new(key: &[u8; 32]) -> Self {
        Self {
            count: 0,
            len: 0,
            hash: Hmac::new(key),
        }
    }

    pub(in crate::session) fn start(&mut self, len: usize) {
        self.hash.update(&(len as u32).to_le_bytes());
        self.len += len as u64 + 12;
    }

    pub(in crate::session) fn update(&mut self, bytes: &[u8]) {
        self.hash.update(bytes);
    }

    pub(in crate::session) fn end(&mut self, digest: u64) {
        self.hash.update(&digest.to_le_bytes());
        self.count += 1;
    }

    fn stamp(&self) -> u64 {
        u64::from_le_bytes(self.hash.clone().finalize()[..8].try_into().unwrap())
    }

    pub(in crate::session) fn verify(
        &self,
        checkpoints: &mut std::iter::Peekable<impl Iterator<Item = DurableCheckpoint>>,
    ) -> Result<(), String> {
        while let Some(checkpoint) = checkpoints.next_if(|line| line.applied <= self.count) {
            if checkpoint.applied != self.count {
                return Err("context checkpoint prefix is outside the spine".into());
            }
            if checkpoint.spine_len != self.len || checkpoint.spine_digest != self.stamp() {
                return Err("context checkpoint prefix digest or length mismatch".into());
            }
        }
        Ok(())
    }
}

pub(in crate::session) fn parse(bytes: &[u8]) -> Result<Vec<DurableCheckpoint>, String> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
        .map(|line| {
            serde_json::from_slice(line)
                .map_err(|error| format!("context checkpoint is invalid: {error}"))
        })
        .collect()
}
