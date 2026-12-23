//! Sanitized ranges follow publication order, independently of model lineage.
//! Point at the return Message: its authenticated back link reaches the admission
//! on ToolResult. The reverse direction would require a scan or a forward index.
//! A place names its generation, so a new file refers to old output without copying it.
use super::{
    records::{Message, Payload, ToolResult},
    store::Result,
    LogError, LogFile, Offset, RecordKind, Store, StoreError, MAX_BODY_SIZE,
};
use crate::context_store::spine::{Page, SpineFrame};
use std::ops::Range;

/// Where a span is stored. Later spans always compare greater.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct EvidencePlace {
    pub(super) generation: u64,
    pub(super) offset: Offset,
}

struct Span {
    previous: Option<EvidencePlace>,
    start: u64,
    sanitized: String,
}

/// Reads spans newest first and keeps at most one older generation open.
struct SpanReader<'a> {
    current: &'a LogFile,
    older: Option<LogFile>,
}

impl SpanReader<'_> {
    fn log(&mut self, generation: u64) -> Result<&LogFile> {
        if generation == self.current.generation {
            return Ok(self.current);
        }
        if self.older.as_ref().map(LogFile::generation) != Some(generation) {
            self.older = None;
            let mut log = LogFile::locked(
                self.current.dir.try_clone().map_err(LogError::Io)?,
                &self.current.name,
                generation,
                false,
            )?;
            log.restore_tail()?;
            self.older = Some(log);
        }
        self.older.as_ref().ok_or(StoreError::Corrupt)
    }

    fn span(&mut self, place: EvidencePlace, end: u64) -> Result<Span> {
        if place.generation > self.current.generation {
            return Err(StoreError::Corrupt);
        }
        let log = self.log(place.generation)?;
        let frame = log.read_at(place.offset)?;
        if frame.kind != RecordKind::Message {
            return Err(StoreError::Corrupt);
        }
        let result = ToolResult::decode(&log.read_at(frame.back.ok_or(StoreError::Corrupt)?)?)?;
        let live = result
            .live_text(Message::decode(&frame)?)
            .ok_or(StoreError::Corrupt)?;
        let admission = result.admission.ok_or(StoreError::Corrupt)?;
        let sanitized = admission.dropped.unwrap_or(live);
        if admission.previous.is_some_and(|prev| prev >= place)
            || admission.previous.is_none() != (admission.start == 0)
            || sanitized.is_empty()
            || end.checked_sub(admission.start) != Some(sanitized.len() as u64)
            || admission.handle
                != SpineFrame::canonical_handle(admission.start, sanitized.as_bytes())
        {
            return Err(StoreError::Corrupt);
        }
        Ok(Span {
            previous: admission.previous,
            start: admission.start,
            sanitized,
        })
    }
}

impl Store {
    fn spans(&self) -> SpanReader<'_> {
        SpanReader {
            current: &self.log,
            older: None,
        }
    }

    pub(super) fn check_evidence_tip(&self) -> Result<()> {
        let end = self.context().checkpoint.spine_len;
        match (self.context().evidence_tip, end) {
            (None, 0) => Ok(()),
            (Some(place), _) => self.spans().span(place, end).map(|_| ()),
            _ => Err(StoreError::Corrupt),
        }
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
        let mut spans = self.spans();
        while end > range.start && !bytes.is_empty() {
            let span = spans.span(next.ok_or(StoreError::Corrupt)?, end)?;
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
}
