//! Sanitized ranges follow publication order, independently of model lineage.
//! Point at the return Message: its authenticated back link reaches the admission
//! on ToolResult. The reverse direction would require a scan or a forward index.
use super::{
    records::{Message, Payload, ToolResult},
    store::{Batch, Result},
    Offset, RecordKind, Store, StoreError, MAX_BODY_SIZE,
};
use crate::context_store::spine::{Page, SpineFrame};
use std::ops::Range;

#[derive(serde::Serialize, serde::Deserialize)]
struct Span {
    previous: Option<Offset>,
    start: u64,
    handle: String,
    sanitized: String,
}
impl Payload for Span {
    const KIND: RecordKind = RecordKind::Policy;
    const LIMIT: usize = MAX_BODY_SIZE;
}
impl Store {
    pub(super) fn check_evidence_tip(&self) -> Result<()> {
        let end = self.context().checkpoint.spine_len;
        match (self.context().evidence_tip, end) {
            (None, 0) => Ok(()),
            (Some(pos), _) => self.span(pos, end).map(|_| ()),
            _ => Err(StoreError::Corrupt),
        }
    }
    fn span(&self, pos: Offset, end: u64) -> Result<Span> {
        let frame = self.log.read_at(pos)?;
        let span = match frame.kind {
            RecordKind::Message => {
                let back = frame.back.ok_or(StoreError::Corrupt)?;
                let result = ToolResult::decode(&self.log.read_at(back)?)?;
                let live = result
                    .live_text(Message::decode(&frame)?)
                    .ok_or(StoreError::Corrupt)?;
                let admission = result.admission.ok_or(StoreError::Corrupt)?;
                Span {
                    previous: admission.previous,
                    start: admission.start,
                    handle: admission.handle,
                    sanitized: admission.dropped.unwrap_or(live),
                }
            }
            RecordKind::Policy => Span::decode(&frame)?,
            _ => return Err(StoreError::Corrupt),
        };
        if span.previous.is_some_and(|prev| prev >= pos)
            || span.previous.is_none() != (span.start == 0)
            || span.sanitized.is_empty()
            || end.checked_sub(span.start) != Some(span.sanitized.len() as u64)
            || span.handle != SpineFrame::canonical_handle(span.start, span.sanitized.as_bytes())
        {
            return Err(StoreError::Corrupt);
        }
        Ok(span)
    }

    pub(crate) fn context_page(&self, range: Range<u64>, limit: usize) -> Result<Page> {
        let context = self.context();
        let mut end = context.checkpoint.spine_len;
        if limit == 0 || range.start > range.end || range.end > end {
            return Err(StoreError::Invalid("invalid sanitized range or page limit"));
        }
        let stop = range
            .end
            .min(range.start.saturating_add(limit.min(MAX_BODY_SIZE) as u64));
        let mut bytes = vec![0; (stop - range.start) as usize];
        let mut next = context.evidence_tip;
        while end > range.start && !bytes.is_empty() {
            let span = self.span(next.ok_or(StoreError::Corrupt)?, end)?;
            let lo = span.start.max(range.start);
            let hi = end.min(stop);
            if lo < hi {
                let slice = |base: u64| (lo - base) as usize..(hi - base) as usize;
                bytes[slice(range.start)]
                    .copy_from_slice(&span.sanitized.as_bytes()[slice(span.start)]);
            }
            next = span.previous;
            end = span.start;
        }
        Ok(Page {
            bytes,
            remaining: (stop < range.end).then_some(stop..range.end),
        })
    }

    /// A successor must remain readable after both its predecessors are pruned.
    /// Carry sanitized spans as separate policy frames, never in the bounded head.
    pub(super) fn carry_spans(&self, batch: &mut Batch) -> Result<Option<Offset>> {
        let context = self.context();
        let mut next = context.evidence_tip;
        let mut end = context.checkpoint.spine_len;
        let mut positions = Vec::new();
        while let Some(pos) = next {
            let span = self.span(pos, end)?;
            positions.push((pos, end));
            next = span.previous;
            end = span.start;
        }
        if end != 0 {
            return Err(StoreError::Corrupt);
        }
        let mut previous = None;
        for (pos, end) in positions.into_iter().rev() {
            let mut span = self.span(pos, end)?;
            span.previous = previous;
            previous = Some(batch.push(&span)?);
            batch.check_budget(Offset::FIRST)?;
        }
        Ok(previous)
    }
}
