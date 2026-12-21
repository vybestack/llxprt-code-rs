use super::{
    records::{Message, Outcome, Payload, TurnEnd},
    store::Result,
    LogFile, Offset, Record, RecordKind, Request, Store, StoreError,
};
use std::{collections::BTreeMap, sync::Arc};

// Projection, size checks, prefix hashing and transport make independent passes
// over the same immutable chain. Share only authenticated frames for one turn.
// Large histories still stream, and inspection and verification bypass this map.
#[derive(Default)]
pub(super) struct PinnedFrames {
    bytes: usize,
    frames: BTreeMap<Offset, Arc<Record>>,
}

impl Store {
    fn history_record(&self, pos: Offset) -> Result<Arc<Record>> {
        let mut pinned = self.pinned.borrow_mut();
        if let Some(frame) = pinned.frames.get(&pos) {
            return Ok(Arc::clone(frame));
        }
        let frame = Arc::new(self.log.read_at(pos)?);
        if pinned.frames.len() < 128 && pinned.bytes + frame.body.len() <= 256 * 1024 {
            pinned.bytes += frame.body.len();
            pinned.frames.insert(pos, Arc::clone(&frame));
        }
        Ok(frame)
    }
}

/// The borrowed descriptor pins the generation and prevents writes during a pass.
pub struct History<'a> {
    store: &'a Store,
    offsets: Vec<Offset>,
    encoded_bytes: usize,
}
impl Store {
    // A library caller may reserve before constructing its agent. Publish
    // its instructions once before the first send, using the same Message
    // codec and the same sync boundary as a CLI reservation.
    pub(crate) fn bind_root_system(
        &mut self,
        r: &Request,
        system: impl FnOnce() -> Message,
    ) -> Result<()> {
        let turn = self.current(r)?;
        if turn.bare_root && turn.sends.is_empty() {
            self.follow_up(r, &system())?;
        }
        Ok(())
    }
    pub fn history(&self, request: &Request) -> Result<History<'_>> {
        let tip = self.history_tip(request)?;
        let mut offsets = Vec::new();
        let mut encoded_bytes = 0usize;
        let mut next = Some(tip);
        let mut expected_start = Some(request.start);
        while let Some(pos) = next {
            // Authenticate the link before following it. Never scan physical neighbors.
            let frame = self.history_record(pos)?;
            match frame.kind {
                RecordKind::TurnEnd => {
                    let end = TurnEnd::decode(&frame)?;
                    if !matches!(end.outcome, Outcome::Completed { .. })
                        || expected_start.is_some_and(|s| s != end.start)
                    {
                        return Err(StoreError::Corrupt);
                    }
                    expected_start = Some(end.start);
                }
                RecordKind::TurnStart | RecordKind::Seed => {
                    if expected_start.take() != Some(pos) {
                        return Err(StoreError::Corrupt);
                    }
                }
                RecordKind::Message => {
                    encoded_bytes = encoded_bytes.saturating_add(frame.body.len());
                    offsets.push(pos)
                }
                RecordKind::Head => return Err(StoreError::Corrupt),
                _ => (),
            }
            next = frame.back;
        }
        if expected_start.is_some() {
            return Err(StoreError::Corrupt);
        }
        offsets.reverse();
        // A late-bound system message physically follows the root prompt.
        // Project it first for all consumers, including inherited prefixes.
        if let [first, second, ..] = offsets.as_slice() {
            use serdes_ai::core::ModelRequestPart::{SystemPrompt, UserPrompt};
            if matches!(
                Message::decode(&*self.history_record(*first)?)?
                    .parts
                    .as_slice(),
                [UserPrompt(_)]
            ) && matches!(
                Message::decode(&*self.history_record(*second)?)?
                    .parts
                    .as_slice(),
                [SystemPrompt(_)]
            ) {
                offsets.swap(0, 1);
            }
        }
        Ok(History {
            store: self,
            offsets,
            encoded_bytes,
        })
    }
    fn history_tip(&self, r: &Request) -> Result<Offset> {
        if self.file_salt()? != r.file_salt {
            return Err(StoreError::Stale);
        }
        if let Some(end) = r.end {
            return Ok(end);
        }
        if self.active.is_some() {
            return Ok(self.current(r)?.tip);
        }
        let pos = self.head.latest_completed.ok_or(StoreError::Stale)?;
        if TurnEnd::decode(&self.log.read_at(pos)?)?.start != r.start {
            return Err(StoreError::Stale);
        }
        Ok(pos)
    }
}
impl History<'_> {
    pub(super) fn prefix(&self, epoch: u64) -> Result<super::InheritedPrefix> {
        use sha2::{Digest, Sha256};
        let mut array_len = 2;
        let mut hash = Sha256::new();
        hash.update(b"[");
        for (i, &pos) in self.offsets.iter().enumerate() {
            if i != 0 {
                hash.update(b",");
            }
            let frame = self.store.history_record(pos)?;
            array_len += frame.body.len() as u64 + u64::from(i > 0);
            hash.update(&frame.body);
        }
        hash.update(b"]");
        Ok(super::InheritedPrefix {
            epoch,
            requests: self.offsets.len(),
            array_len,
            tail_digest: hash.finalize().into(),
        })
    }
    pub(crate) fn into_pin(self) -> (Vec<Offset>, usize) {
        (self.offsets, self.encoded_bytes)
    }
    pub fn offsets(&self) -> &[Offset] {
        &self.offsets
    }
    pub fn cursor(&self) -> HistoryCursor<'_> {
        HistoryCursor {
            log: &self.store.log,
            remaining: &self.offsets,
        }
    }
}

pub struct HistoryCursor<'a> {
    log: &'a LogFile,
    remaining: &'a [Offset],
}
impl Iterator for HistoryCursor<'_> {
    type Item = Result<Message>;
    fn next(&mut self) -> Option<Self::Item> {
        let (&pos, rest) = self.remaining.split_first()?;
        let entry = self
            .log
            .read_at(pos)
            .map_err(StoreError::from)
            .and_then(|frame| Ok(Message::decode(&frame)?));
        self.remaining = if entry.is_ok() { rest } else { &[] };
        Some(entry)
    }
}

impl Store {
    pub(crate) fn pinned_message(&self, generation: u64, offset: Offset) -> Result<Message> {
        if self.generation() != generation {
            return Err(StoreError::Stale);
        }
        Ok(Message::decode(&*self.history_record(offset)?)?)
    }
}
