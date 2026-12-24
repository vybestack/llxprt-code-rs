//! Bounded, read-only history paging for the UI protocol.
//!
//! [`page_history`] looks one branch up in a verified read-only view, reads one
//! archived round at a time and returns at most `byte_limit` bytes of field text,
//! cut at UTF-8 boundaries. A round that fits a page is never split; a larger one
//! continues on the next page from the byte where it stopped. Cursors are opaque
//! base64url encodings of a revision tuple and a byte position; they carry no
//! prompt text and are validated against the live journal and generation.

use super::read_view::ReadView;
use super::*;
use serde::{Deserialize, Serialize};
/// The longest UTF-8 character, so every page makes progress.
const PAGE_MIN: usize = 4;
const PAGE_MAX: usize = 65_536;
/// Bounds the reply when a page is made of many tiny fields.
const MAX_SLICES: usize = 512;
/// Smaller pages do not repeat the prompt.
const PROMPT_REPEAT_FLOOR: usize = 64;

/// How a recorded tool call ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Ok,
    Failed,
    Refused,
}

/// One bounded slice of a stored field. `start_byte`/`end_byte` are
/// half-open UTF-8 byte offsets into the source field text, which is
/// `total_bytes` long. A tool slice is identified by `round` and `call`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageSlice {
    pub source: String,
    pub branch: String,
    pub turn: u32,
    pub attempt: u32,
    pub round: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolStatus>,
    pub field: String,
    pub start_byte: u64,
    pub end_byte: u64,
    pub total_bytes: u64,
    pub kind: String,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageMode {
    Tail,
    Before,
    After,
    LastPrompt,
}

#[derive(Debug, Clone)]
pub struct PageRequest {
    pub session: SessionId,
    pub config_root: PathBuf,
    pub branch: Option<String>,
    pub mode: PageMode,
    pub cursor: Option<String>,
    pub byte_limit: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Page {
    pub slices: Vec<PageSlice>,
    pub next_cursor: String,
    pub prev_cursor: String,
    pub journal: String,
    pub generation: u64,
    pub truncated: bool,
    pub gap: bool,
    pub at_start: bool,
    pub at_end: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageError {
    NotFound,
    StaleCursor,
    Invalid(String),
}

impl std::fmt::Display for PageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PageError::NotFound => write!(f, "session not found"),
            PageError::StaleCursor => write!(f, "stale cursor"),
            PageError::Invalid(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for PageError {}

/// A field's logical source id: stable across journal rollovers
/// because it names the branch and round, not the storage location.
fn source_id(branch: &str, round: usize) -> String {
    format!("{branch}:{round}")
}

/// A place in a branch. Segment 0 is the prompt and segment `n + 1` is round `n`;
/// `offset` counts bytes across the segment's fields in reading order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Position {
    segment: usize,
    offset: usize,
}

impl Position {
    const START: Self = Self::at(0);

    const fn at(segment: usize) -> Self {
        Self { segment, offset: 0 }
    }
}

struct Field<'a> {
    name: &'static str,
    text: &'a str,
    call: Option<&'a ToolCallRecord>,
}

/// The non-empty fields of the prompt (`round` is `None`) or of one round.
fn fields<'a>(prompt: &'a str, round: Option<&'a RoundRecord>) -> Vec<Field<'a>> {
    let field = |name, text, call| Field { name, text, call };
    let mut all = match round {
        None => vec![field("prompt", prompt, None)],
        Some(round) => vec![
            field("thinking", round.thinking.as_str(), None),
            field("assistant", round.assistant.as_str(), None),
        ],
    };
    for call in round.iter().flat_map(|round| &round.calls) {
        all.push(field("call", &call.args, Some(call)));
        all.push(field("result", &call.result, Some(call)));
    }
    all.retain(|field| !field.text.is_empty());
    all
}

/// Each field with the segment offset of its first byte.
fn placed<'f, 'a>(fields: &'f [Field<'a>]) -> Vec<(usize, &'f Field<'a>)> {
    let mut base = 0;
    fields
        .iter()
        .map(|field| {
            let at = base;
            base += field.text.len();
            (at, field)
        })
        .collect()
}

fn length(fields: &[Field<'_>]) -> usize {
    fields.iter().map(|field| field.text.len()).sum()
}

/// Whether a cursor may point at `offset` within these fields.
fn addresses(fields: &[Field<'_>], offset: usize) -> bool {
    offset == 0
        || placed(fields).into_iter().any(|(base, field)| {
            offset >= base
                && offset - base < field.text.len()
                && field.text.is_char_boundary(offset - base)
        })
}

/// The first character boundary of `text` at or after `from`.
fn boundary_after(text: &str, from: usize) -> usize {
    (from..text.len())
        .find(|&at| text.is_char_boundary(at))
        .unwrap_or(text.len())
}

/// One branch of a read view, addressed by segment.
struct Source<'a> {
    view: &'a ReadView,
    branch: &'a BranchRecord,
}

impl Source<'_> {
    fn end(&self) -> Position {
        Position::at(self.branch.round_count + 1)
    }

    fn round(&self, segment: usize) -> Result<Option<RoundRecord>, PageError> {
        let Some(ordinal) = segment.checked_sub(1) else {
            return Ok(None);
        };
        self.view
            .round(&self.branch.branch_id, ordinal, self.branch.round_count)
            .map(Some)
            .map_err(|e| PageError::Invalid(e.to_string()))
    }

    /// The part of `field` between two segment offsets, if any.
    fn slice(
        &self,
        segment: usize,
        (base, field): (usize, &Field<'_>),
        from: usize,
        to: usize,
    ) -> Option<PageSlice> {
        let start = from.saturating_sub(base);
        let end = field.text.len().min(to.saturating_sub(base));
        if start >= end {
            return None;
        }
        let round = segment.saturating_sub(1);
        Some(PageSlice {
            source: source_id(&self.branch.branch_id, round),
            branch: self.branch.branch_id.clone(),
            turn: self.branch.turn,
            attempt: self.branch.attempt,
            round,
            call: field.call.map(|call| call.id.clone()),
            tool: field.call.map(|call| call.name.clone()),
            status: field.call.map(|call| match (call.refused, call.ok) {
                (true, _) => ToolStatus::Refused,
                (false, true) => ToolStatus::Ok,
                (false, false) => ToolStatus::Failed,
            }),
            field: field.name.to_string(),
            start_byte: start as u64,
            end_byte: end as u64,
            total_bytes: field.text.len() as u64,
            kind: field.name.to_string(),
            text: field.text[start..end].to_string(),
        })
    }

    /// Length of the prompt head repeated on pages that start after the prompt.
    fn repeat_length(&self, limit: usize) -> usize {
        if limit < PROMPT_REPEAT_FLOOR {
            return 0;
        }
        take_budget(&self.branch.prompt, limit / 4)
    }

    fn repeat(&self, limit: usize) -> Option<PageSlice> {
        let prompt = fields(&self.branch.prompt, None);
        let to = self.repeat_length(limit);
        placed(&prompt)
            .into_iter()
            .find_map(|field| self.slice(0, field, 0, to))
    }
}

/// What is left of one page.
struct Room {
    bytes: usize,
    slices: usize,
    /// Text bytes of a page that only continues a branch.
    fresh: usize,
    holds_text: bool,
    holds_round: bool,
}

impl Room {
    fn new(bytes: usize, fresh: usize) -> Self {
        Self {
            bytes,
            // One slice is kept for the repeated prompt.
            slices: MAX_SLICES - 1,
            fresh,
            holds_text: false,
            holds_round: false,
        }
    }

    /// Whether `rest` bytes that do not fit should wait for their own page.
    fn defers(&self, rest: usize) -> bool {
        self.holds_round || (self.holds_text && rest <= self.fresh)
    }

    fn take(&mut self, segment: usize, slices: &[PageSlice]) {
        let bytes: usize = slices.iter().map(|slice| slice.text.len()).sum();
        self.bytes -= bytes;
        self.slices -= slices.len();
        self.holds_text |= bytes != 0;
        self.holds_round |= bytes != 0 && segment != 0;
    }

    /// The offset a forward page starting at `from` reaches.
    fn reach_forward(&self, fields: &[Field<'_>], from: usize) -> usize {
        let (mut bytes, mut slices, mut reached) = (self.bytes, self.slices, from);
        for (base, field) in placed(fields) {
            let start = from.saturating_sub(base);
            if start >= field.text.len() {
                continue;
            }
            let take = take_budget(&field.text[start..], bytes);
            if slices == 0 || take == 0 {
                break;
            }
            (bytes, slices, reached) = (bytes - take, slices - 1, base + start + take);
            if start + take < field.text.len() {
                break;
            }
        }
        reached
    }

    /// The offset a backward page ending at `to` reaches.
    fn reach_backward(&self, fields: &[Field<'_>], to: usize) -> usize {
        let (mut bytes, mut slices, mut reached) = (self.bytes, self.slices, to);
        for (base, field) in placed(fields).into_iter().rev() {
            if base >= to {
                continue;
            }
            let top = field.text.len().min(to - base);
            let start = boundary_after(&field.text[..top], top.saturating_sub(bytes));
            if slices == 0 || start == top {
                break;
            }
            (bytes, slices, reached) = (bytes - (top - start), slices - 1, base + start);
            if start > 0 {
                break;
            }
        }
        reached
    }
}

struct Span {
    start: Position,
    end: Position,
    slices: Vec<PageSlice>,
}

/// The page that starts at `from`.
fn forward(source: &Source<'_>, from: Position, limit: usize) -> Result<Span, PageError> {
    let end = source.end();
    if from.segment > end.segment || (from.segment == end.segment && from.offset != 0) {
        return Err(PageError::StaleCursor);
    }
    let repeat = source.repeat_length(limit);
    let repeats = from.segment > 0 && from != end;
    let mut slices: Vec<PageSlice> = source
        .repeat(limit)
        .filter(|_| repeats)
        .into_iter()
        .collect();
    let used = if repeats { repeat } else { 0 };
    let mut room = Room::new(limit - used, limit - repeat);
    let mut at = from;
    while at != end && room.bytes > 0 && room.slices > 0 {
        let round = source.round(at.segment)?;
        let fields = fields(&source.branch.prompt, round.as_ref());
        if !addresses(&fields, at.offset) {
            return Err(PageError::StaleCursor);
        }
        let length = length(&fields);
        let reached = room.reach_forward(&fields, at.offset);
        if reached < length && at.segment > 0 && room.defers(length - at.offset) {
            break;
        }
        if reached == at.offset && length > 0 {
            break;
        }
        let taken: Vec<_> = placed(&fields)
            .into_iter()
            .filter_map(|field| source.slice(at.segment, field, at.offset, reached))
            .collect();
        room.take(at.segment, &taken);
        slices.extend(taken);
        if reached < length {
            at.offset = reached;
            break;
        }
        at = Position::at(at.segment + 1);
    }
    Ok(Span {
        start: from,
        end: at,
        slices,
    })
}

/// The page that ends just before `to`.
fn backward(source: &Source<'_>, to: Position, limit: usize) -> Result<Span, PageError> {
    let end = source.end();
    if to.segment > end.segment || (to.segment == end.segment && to.offset != 0) {
        return Err(PageError::StaleCursor);
    }
    if to == Position::START {
        return forward(source, to, limit);
    }
    let repeat = source.repeat_length(limit);
    let mut room = Room::new(limit - repeat, limit - repeat);
    // Newest segment first; reversed once the page is full.
    let mut taken_segments = Vec::new();
    let mut at = to;
    while at != Position::START {
        let segment = at.segment - usize::from(at.offset == 0);
        if segment == 0 {
            // The prompt itself is served, so its repeat needs no room.
            room.bytes += repeat;
        }
        if room.bytes == 0 || room.slices == 0 {
            break;
        }
        let round = source.round(segment)?;
        let fields = fields(&source.branch.prompt, round.as_ref());
        if !addresses(&fields, at.offset) {
            return Err(PageError::StaleCursor);
        }
        let length = length(&fields);
        let top = if at.offset == 0 { length } else { at.offset };
        let reached = room.reach_backward(&fields, top);
        if (reached > 0 && room.defers(top)) || (reached == top && top > 0) {
            break;
        }
        let taken: Vec<_> = placed(&fields)
            .into_iter()
            .filter_map(|field| source.slice(segment, field, reached, top))
            .collect();
        room.take(segment, &taken);
        taken_segments.push(taken);
        at = Position {
            segment,
            offset: reached,
        };
        if reached > 0 {
            break;
        }
    }
    let repeated = source.repeat(limit).filter(|_| at.segment > 0);
    let slices = repeated
        .into_iter()
        .chain(taken_segments.into_iter().rev().flatten())
        .collect();
    Ok(Span {
        start: at,
        end: to,
        slices,
    })
}

/// The largest prefix of `text` that fits `budget` bytes without
/// splitting a UTF-8 sequence.
fn take_budget(text: &str, budget: usize) -> usize {
    if text.len() <= budget {
        return text.len();
    }
    let mut end = budget;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// The session state a cursor was issued against.
struct Snapshot<'a> {
    session: &'a str,
    journal: &'a str,
    generation: u64,
    revision: u64,
    branch: &'a str,
}

impl Snapshot<'_> {
    fn prefix(&self) -> String {
        format!(
            "{}\t{}\t{}\t{}\t{}\t",
            self.session, self.journal, self.generation, self.revision, self.branch
        )
    }

    fn cursor(&self, at: Position) -> String {
        base64url(&format!("{}{}\t{}", self.prefix(), at.segment, at.offset))
    }

    fn position(&self, cursor: &str) -> Result<Position, PageError> {
        let raw = unbase64url(cursor).ok_or(PageError::StaleCursor)?;
        let (segment, offset) = raw
            .strip_prefix(&self.prefix())
            .and_then(|rest| rest.split_once('\t'))
            .ok_or(PageError::StaleCursor)?;
        Ok(Position {
            segment: segment.parse().map_err(|_| PageError::StaleCursor)?,
            offset: offset.parse().map_err(|_| PageError::StaleCursor)?,
        })
    }
}

fn base64url(input: &str) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let bytes = input.as_bytes();
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(ALPHABET[((n >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((n >> 6) & 63) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[(n & 63) as usize] as char);
        }
    }
    out
}

fn unbase64url(input: &str) -> Option<String> {
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'-' => Some(62),
            b'_' => Some(63),
            _ => None,
        }
    };
    let mut bytes = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0;
    for c in input.bytes() {
        acc = (acc << 6) | val(c)?;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            bytes.push((acc >> bits) as u8);
        }
    }
    String::from_utf8(bytes).ok()
}

fn digest_stub(text: &str) -> bool {
    text.starts_with("CTXDIGEST")
}

/// Serve one bounded page of a session's fields. Reads only; never
/// creates, repairs, or writes the store. `tail` ends at the branch end,
/// `before` ends at the cursor and `after` starts at it.
pub fn page_history(req: &PageRequest) -> Result<Page, PageError> {
    if !(PAGE_MIN..=PAGE_MAX).contains(&req.byte_limit) {
        return Err(PageError::Invalid(format!(
            "byte_limit must be {PAGE_MIN}..={PAGE_MAX}"
        )));
    }
    let invalid = |e: StoreError| match e {
        StoreError::Io(_) => PageError::NotFound,
        _ => PageError::Invalid(e.to_string()),
    };
    let view = ReadView::open(&req.session, &req.config_root)
        .map_err(invalid)?
        .ok_or(PageError::NotFound)?;
    let completed = match req.mode {
        PageMode::LastPrompt => None,
        _ => view.latest_completed(),
    };
    let selected = match (&req.branch, completed) {
        (Some(want), _) => Some(want.clone()),
        (None, Some(latest)) => Some(latest),
        (None, None) => view.newest().map_err(invalid)?,
    };
    let branch = match &selected {
        Some(selected) => Some(
            view.branch(selected)
                .map_err(invalid)?
                .ok_or_else(|| PageError::Invalid(format!("unknown branch {selected}")))?,
        ),
        None => None,
    };
    let snapshot = Snapshot {
        session: &req.session.id,
        journal: view.journal_id(),
        generation: view.generation(),
        revision: branch.as_ref().map_or(0, |_| view.state().next_branch_seq),
        branch: branch.as_ref().map_or("", |branch| &branch.branch_id),
    };
    let Some(branch) = &branch else {
        let empty = Span {
            start: Position::START,
            end: Position::START,
            slices: Vec::new(),
        };
        return Ok(page(&snapshot, empty, Position::START, false));
    };
    let source = Source {
        view: &view,
        branch,
    };
    let cursor = match &req.cursor {
        Some(cursor) if req.mode != PageMode::LastPrompt => Some(snapshot.position(cursor)?),
        _ => None,
    };
    let limit = req.byte_limit;
    let (span, backwards) = match req.mode {
        PageMode::Tail => (backward(&source, source.end(), limit)?, true),
        PageMode::Before => {
            let to = cursor.unwrap_or_else(|| source.end());
            (backward(&source, to, limit)?, to != Position::START)
        }
        PageMode::After => {
            let from = cursor.unwrap_or(Position::START);
            (forward(&source, from, limit)?, false)
        }
        PageMode::LastPrompt => (last_prompt(&source, limit), false),
    };
    let end = if req.mode == PageMode::LastPrompt {
        // Only the prompt was asked for, so its end is the end.
        Position::at(1)
    } else {
        source.end()
    };
    Ok(page(&snapshot, span, end, backwards))
}

/// The head of the branch's prompt.
fn last_prompt(source: &Source<'_>, limit: usize) -> Span {
    let prompt = fields(&source.branch.prompt, None);
    let to = take_budget(&source.branch.prompt, limit);
    let end = if to < source.branch.prompt.len() {
        Position {
            segment: 0,
            offset: to,
        }
    } else {
        Position::at(1)
    };
    Span {
        start: Position::START,
        end,
        slices: placed(&prompt)
            .into_iter()
            .filter_map(|field| source.slice(0, field, 0, to))
            .collect(),
    }
}

fn page(snapshot: &Snapshot<'_>, span: Span, end: Position, backwards: bool) -> Page {
    // The edge the reader is moving towards is the one that may be cut.
    let edge = if backwards { span.start } else { span.end };
    let truncated = edge.offset != 0;
    let gap = truncated || span.slices.iter().any(|s| digest_stub(&s.text));
    Page {
        next_cursor: snapshot.cursor(span.end),
        prev_cursor: snapshot.cursor(span.start),
        journal: snapshot.journal.to_string(),
        generation: snapshot.generation,
        truncated,
        gap,
        at_start: span.start == Position::START,
        at_end: span.end >= end,
        slices: span.slices,
    }
}
