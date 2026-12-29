//! Bounded framed codec for the llxprt-code-rs tool worker wire protocol.
//!
//! One frame is a four-byte big-endian unsigned byte length (excluding the
//! prefix) followed by exactly one strict UTF-8 JSON object. Lengths outside
//! `1..=65536` are rejected before any allocation. Every object carries
//! `v: 2`, a `kind`, and a host-issued unsigned 64-bit `id`.
//!
//! Kinds:
//! - `hello` (host) / `ready` (worker): handshake, `id` must be 0.
//! - `call` / `args` / `end` (host) and `result` / `data` / `end` (worker):
//!   chunked argument and result transfer. A `call` carries the result byte
//!   allowance and, from the host, the per-call output, shell and shell
//!   timeout bounds. Chunks are numbered from zero
//!   per direction and per id, and `end` terminates the sequence.
//! - `cancel` (host) / `cancelled` (worker): for an open or executing id. A
//!   cancel that loses the race to the terminal result gets no reply.
//! - `close` (host) / `closed` (worker): `id` must be 0, only after
//!   retirement of every open id.
//!
//! The codec validates shape only: version, kind, id rules, per-kind field
//! sets, chunk ordering, and reconstruction bounds. It does not execute
//! tools, touch the filesystem, or decide admission. Unknown kinds, extra
//! fields, duplicate fields, gaps, empty chunks, oversize payloads, and
//! stale ids are typed [`WireError`]s, never a partial result.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::io::{Read, Write};

/// Protocol version spoken by this codec.
pub const PROTOCOL_VERSION: u64 = 2;
/// Maximum frame payload length in bytes (prefix excluded).
pub const MAX_FRAME_LEN: u32 = 65536;
/// Minimum frame payload length in bytes.
pub const MIN_FRAME_LEN: u32 = 1;
/// The reserved id for handshake and close frames.
pub const RESERVED_ID: u64 = 0;

/// Typed failures of the wire protocol. Every variant is a bounded,
/// fail-fast refusal: callers must not retry or reinterpret the frame.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    /// Frame length prefix was outside `1..=65536`; rejected before allocation.
    #[error("frame length {0} outside {MIN_FRAME_LEN}..={MAX_FRAME_LEN}")]
    LengthOutOfRange(u32),
    /// Payload was not valid UTF-8.
    #[error("frame payload is not valid UTF-8")]
    InvalidUtf8,
    /// Payload was not a single strict JSON object.
    #[error("frame payload is not a single JSON object: {0}")]
    InvalidJson(String),
    /// `v` was missing or not `1`.
    #[error("unsupported protocol version")]
    UnsupportedVersion,
    /// `kind` was missing, unknown, or not a string.
    #[error("unknown or missing frame kind")]
    UnknownKind,
    /// `id` was missing, not an unsigned integer, or reserved for the wrong phase.
    #[error("invalid frame id")]
    InvalidId,
    /// A frame carried fields outside its kind's allowed set.
    #[error("frame carries unexpected fields: {0}")]
    UnexpectedFields(String),
    /// A frame omitted a required field for its kind.
    #[error("frame missing required field: {0}")]
    MissingField(&'static str),
    /// A chunk sequence number was not the next expected value.
    #[error("chunk sequence gap for id {id}: expected {expected}, got {got}")]
    SequenceGap { id: u64, expected: u64, got: u64 },
    /// A chunk was empty.
    #[error("empty chunk for id {id}")]
    EmptyChunk { id: u64 },
    /// Reassembled payload exceeded the caller's byte allowance.
    #[error("reassembled payload for id {id} exceeds allowance of {allowance} bytes")]
    OverAllowance { id: u64, allowance: usize },
    /// A chunk or terminator arrived for an id that is not open.
    #[error("no open sequence for id {id}")]
    StaleId { id: u64 },
    /// A sequence was terminated twice, or a new sequence opened over one.
    #[error("duplicate sequence for id {id}")]
    DuplicateSequence { id: u64 },
    /// A `call`/`result` header arrived while a sequence for the id was open.
    #[error("sequence already open for id {id}")]
    SequenceAlreadyOpen { id: u64 },
    /// `close` arrived while ids were still open.
    #[error("close with {count} open sequence(s)")]
    CloseWithOpenSequences { count: usize },
    /// `cancel` arrived for an id that is not open.
    #[error("cancel for non-open id {id}")]
    CancelNotOpen { id: u64 },
    /// `data` was not a string, or `seq` was not a non-negative integer.
    #[error("invalid chunk fields for id {id}")]
    InvalidChunk { id: u64 },
    /// Underlying I/O failed while reading or writing a frame.
    #[error("wire I/O failed: {0}")]
    Io(String),
}

impl From<std::io::Error> for WireError {
    fn from(e: std::io::Error) -> Self {
        WireError::Io(e.to_string())
    }
}

/// The kind of a frame, discriminated before any kind-specific validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Hello,
    Ready,
    Call,
    Args,
    End,
    Result,
    Data,
    Cancel,
    Cancelled,
    Close,
    Closed,
}

impl Kind {
    fn is_reserved_phase(self) -> bool {
        matches!(self, Kind::Hello | Kind::Ready | Kind::Close | Kind::Closed)
    }
}

/// One validated frame. `fields` retains the kind-specific payload as a
/// validated JSON value map; callers extract only the fields their kind
/// defines (see [`Frame::field`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub kind: Kind,
    pub id: u64,
    pub fields: serde_json::Map<String, serde_json::Value>,
}

impl Frame {
    /// Look up a kind-specific field by name.
    pub fn field(&self, name: &str) -> Option<&serde_json::Value> {
        self.fields.get(name)
    }

    /// Build a frame from kind, id and an explicit field set.
    pub fn new(kind: Kind, id: u64, fields: serde_json::Map<String, serde_json::Value>) -> Frame {
        Frame { kind, id, fields }
    }
}

/// Read exactly one frame from `reader`, enforcing length bounds before
/// allocation and strict JSON shape after reading.
pub fn read_frame<R: Read>(reader: &mut R) -> Result<Frame, WireError> {
    let mut prefix = [0u8; 4];
    reader.read_exact(&mut prefix).map_err(|e| match e.kind() {
        std::io::ErrorKind::UnexpectedEof => WireError::Io("unexpected EOF before frame".into()),
        _ => WireError::Io(e.to_string()),
    })?;
    let len = u32::from_be_bytes(prefix);
    if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&len) {
        return Err(WireError::LengthOutOfRange(len));
    }
    let mut payload = vec![0u8; len as usize];
    reader
        .read_exact(&mut payload)
        .map_err(|e| WireError::Io(e.to_string()))?;
    let text = String::from_utf8(payload).map_err(|_| WireError::InvalidUtf8)?;
    parse_frame(&text)
}

/// Serialize `frame` and write it as one length-prefixed frame.
pub fn write_frame<W: Write>(writer: &mut W, frame: &Frame) -> Result<(), WireError> {
    let mut object = serde_json::Map::new();
    object.insert("v".into(), serde_json::Value::from(PROTOCOL_VERSION));
    object.insert(
        "kind".into(),
        serde_json::Value::String(kind_name(frame.kind).into()),
    );
    object.insert("id".into(), serde_json::Value::from(frame.id));
    for (k, v) in &frame.fields {
        object.insert(k.clone(), v.clone());
    }
    let bytes = serde_json::to_vec(&serde_json::Value::Object(object))
        .map_err(|e| WireError::Io(e.to_string()))?;
    if !(MIN_FRAME_LEN..=MAX_FRAME_LEN).contains(&(bytes.len() as u32)) {
        return Err(WireError::LengthOutOfRange(bytes.len() as u32));
    }
    writer.write_all(&(bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&bytes)?;
    writer.flush()?;
    Ok(())
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Hello => "hello",
        Kind::Ready => "ready",
        Kind::Call => "call",
        Kind::Args => "args",
        Kind::End => "end",
        Kind::Result => "result",
        Kind::Data => "data",
        Kind::Cancel => "cancel",
        Kind::Cancelled => "cancelled",
        Kind::Close => "close",
        Kind::Closed => "closed",
    }
}

fn parse_kind(value: &serde_json::Value) -> Result<Kind, WireError> {
    match value.as_str() {
        Some("hello") => Ok(Kind::Hello),
        Some("ready") => Ok(Kind::Ready),
        Some("call") => Ok(Kind::Call),
        Some("args") => Ok(Kind::Args),
        Some("end") => Ok(Kind::End),
        Some("result") => Ok(Kind::Result),
        Some("data") => Ok(Kind::Data),
        Some("cancel") => Ok(Kind::Cancel),
        Some("cancelled") => Ok(Kind::Cancelled),
        Some("close") => Ok(Kind::Close),
        Some("closed") => Ok(Kind::Closed),
        _ => Err(WireError::UnknownKind),
    }
}

/// Allowed extra field names per kind (beyond `v`, `kind`, `id`).
fn allowed_fields(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Hello => &["build"],
        Kind::Ready => &["build", "protocol"],
        Kind::Call => &[
            "name",
            "result_cap",
            "output_cap",
            "shell_cap",
            "digest_floor",
            "shell_timeout_ms",
            "shell_timeout_max_ms",
            "read_hint",
        ],
        Kind::Args | Kind::Data => &["seq", "data"],
        Kind::End => &[],
        Kind::Result => &["ok"],
        Kind::Cancel => &[],
        Kind::Cancelled => &[],
        Kind::Close => &[],
        Kind::Closed => &[],
    }
}

fn required_fields(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Hello => &["build"],
        Kind::Ready => &["build", "protocol"],
        Kind::Call => &["name", "result_cap"],
        Kind::Args | Kind::Data => &["seq", "data"],
        Kind::End => &[],
        Kind::Result => &["ok"],
        Kind::Cancel | Kind::Cancelled | Kind::Close | Kind::Closed => &[],
    }
}

/// Parse and strictly validate one frame payload.
pub fn parse_frame(text: &str) -> Result<Frame, WireError> {
    // Parse exactly one JSON value and reject any trailing non-whitespace
    // bytes, so a frame cannot smuggle a second object past validation.
    // serde_json::from_str rejects trailing non-whitespace itself, so a
    // successful parse is exactly one JSON value.
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| WireError::InvalidJson(e.to_string()))?;
    let obj = value
        .as_object()
        .ok_or_else(|| WireError::InvalidJson("top level is not an object".into()))?;
    // serde_json does not preserve duplicate keys in a Map; reject by
    // re-scanning the raw text for repeated top-level keys.
    reject_duplicate_keys(text)?;
    let version = obj.get("v").and_then(serde_json::Value::as_u64);
    if version != Some(PROTOCOL_VERSION) {
        return Err(WireError::UnsupportedVersion);
    }
    let kind = parse_kind(obj.get("kind").ok_or(WireError::UnknownKind)?)?;
    let id = obj
        .get("id")
        .and_then(serde_json::Value::as_u64)
        .ok_or(WireError::InvalidId)?;
    if kind.is_reserved_phase() && id != RESERVED_ID {
        return Err(WireError::InvalidId);
    }
    if !kind.is_reserved_phase() && id == RESERVED_ID {
        return Err(WireError::InvalidId);
    }
    let allowed = allowed_fields(kind);
    let mut fields = serde_json::Map::new();
    for (k, v) in obj.iter() {
        if matches!(k.as_str(), "v" | "kind" | "id") {
            continue;
        }
        if !allowed.contains(&k.as_str()) {
            return Err(WireError::UnexpectedFields(k.clone()));
        }
        fields.insert(k.clone(), v.clone());
    }
    for required in required_fields(kind) {
        if !fields.contains_key(*required) {
            return Err(WireError::MissingField(required));
        }
    }
    validate_kind_fields(kind, id, &fields)?;
    Ok(Frame { kind, id, fields })
}

fn validate_kind_fields(
    kind: Kind,
    id: u64,
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), WireError> {
    match kind {
        Kind::Hello | Kind::Ready => {
            if fields["build"].as_str().filter(|s| !s.is_empty()).is_none() {
                return Err(WireError::InvalidJson(
                    "build must be a nonempty string".into(),
                ));
            }
            if kind == Kind::Ready && fields["protocol"].as_u64() != Some(PROTOCOL_VERSION) {
                return Err(WireError::UnsupportedVersion);
            }
        }
        Kind::Call => {
            if fields["name"].as_str().filter(|s| !s.is_empty()).is_none() {
                return Err(WireError::InvalidJson(
                    "name must be a nonempty string".into(),
                ));
            }
            validate_call_bounds(fields)?;
        }
        Kind::Args | Kind::Data => {
            if fields["seq"].as_u64().is_none() || fields["data"].as_str().is_none() {
                return Err(WireError::InvalidChunk { id });
            }
            if fields["data"]
                .as_str()
                .map(|s| s.is_empty())
                .unwrap_or(true)
            {
                return Err(WireError::EmptyChunk { id });
            }
        }
        Kind::End => {}
        Kind::Result => {
            if fields["ok"].as_bool().is_none() {
                return Err(WireError::InvalidJson("ok must be a boolean".into()));
            }
        }
        Kind::Cancel | Kind::Cancelled | Kind::Close | Kind::Closed => {}
    }
    Ok(())
}

/// Every byte and time bound is a positive integer. The three host bounds
/// travel together, and shell timeouts only accompany them (absent means
/// unlimited).
fn validate_call_bounds(
    fields: &serde_json::Map<String, serde_json::Value>,
) -> Result<(), WireError> {
    let invalid = |message: String| Err(WireError::InvalidJson(message));
    for (name, value) in fields.iter().filter(|(name, _)| *name != "name") {
        if *name == "read_hint" {
            if value.as_u64().is_none() {
                return invalid("read_hint must be a non-negative integer".into());
            }
            continue;
        }
        if value.as_u64().filter(|n| *n >= 1).is_none() {
            return invalid(format!("{name} must be >= 1"));
        }
    }
    let host = ["output_cap", "shell_cap", "digest_floor"]
        .iter()
        .filter(|name| fields.contains_key(**name))
        .count();
    let timed = ["shell_timeout_ms", "shell_timeout_max_ms"]
        .iter()
        .any(|name| fields.contains_key(*name));
    match host {
        3 => Ok(()),
        0 if !timed => Ok(()),
        _ => invalid("output_cap, shell_cap and digest_floor travel together".into()),
    }
}

/// Reject duplicate top-level object keys in the raw payload text. The
/// payload must be a single JSON object; anything before the first `{` or
/// after the matching `}` (other than whitespace) is invalid.
fn reject_duplicate_keys(text: &str) -> Result<(), WireError> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
        return Err(WireError::InvalidJson(
            "payload must be one JSON object".into(),
        ));
    }
    // Scan the top level, tracking string state and depth. Keys are
    // collected only at depth 1 in key position.
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    let mut keys: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                // Decode the string, then decide whether it is a key: a
                // depth-1 string followed by ':' is a top-level key.
                let (decoded, next) = read_string(trimmed, i)?;
                if depth == 1 {
                    let mut j = next;
                    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b':') {
                        if keys.contains(&decoded) {
                            return Err(WireError::InvalidJson(format!(
                                "duplicate key {decoded:?}"
                            )));
                        }
                        keys.push(decoded);
                    }
                }
                i = next;
            }
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
        i += 1;
    }
    Ok(())
}

fn read_string(text: &str, start: usize) -> Result<(String, usize), WireError> {
    let bytes = text.as_bytes();
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                i += 1;
                match bytes.get(i) {
                    Some(b'"') => out.push('"'),
                    Some(b'\\') => out.push('\\'),
                    Some(b'/') => out.push('/'),
                    Some(b'b') => out.push('\u{0008}'),
                    Some(b'f') => out.push('\u{000C}'),
                    Some(b'n') => out.push('\n'),
                    Some(b'r') => out.push('\r'),
                    Some(b't') => out.push('\t'),
                    Some(b'u') => {
                        let hex = text
                            .get(i + 1..i + 5)
                            .ok_or_else(|| WireError::InvalidJson("bad \\u escape".into()))?;
                        let cp = u32::from_str_radix(hex, 16)
                            .map_err(|_| WireError::InvalidJson("bad \\u escape".into()))?;
                        out.push(
                            char::from_u32(cp)
                                .ok_or_else(|| WireError::InvalidJson("bad \\u escape".into()))?,
                        );
                        i += 4;
                    }
                    _ => return Err(WireError::InvalidJson("bad escape".into())),
                }
                i += 1;
            }
            b'"' => return Ok((out, i + 1)),
            _ => {
                // Copy one UTF-8 char.
                let ch = text[i..]
                    .chars()
                    .next()
                    .ok_or_else(|| WireError::InvalidJson("unterminated string".into()))?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    Err(WireError::InvalidJson("unterminated string".into()))
}

/// Allocates strictly increasing positive ids, closing before wrap.
/// `next` returns `None` once the id space is exhausted.
#[derive(Debug, Default)]
pub struct IdAllocator {
    next: u64,
}

impl IdAllocator {
    pub fn new() -> IdAllocator {
        IdAllocator { next: 1 }
    }

    /// Allocate the next id. Returns `None` when the next value would be
    /// `u64::MAX` or would wrap; the allocator then stays closed.
    pub fn next_id(&mut self) -> Option<u64> {
        if self.next == u64::MAX {
            return None;
        }
        let id = self.next;
        self.next += 1;
        Some(id)
    }
}

/// Tracks open chunk sequences (args or data) per id and reassembles them
/// within a byte allowance. One owner per direction: a host owns the args
/// side, a worker owns the data side, but the state machine is shared.
#[derive(Debug, Default)]
pub struct Assembler {
    open: HashMap<u64, OpenSequence>,
}

#[derive(Debug)]
struct OpenSequence {
    next_seq: u64,
    allowance: usize,
    text: String,
    bytes: usize,
}

impl Assembler {
    pub fn new() -> Assembler {
        Assembler::default()
    }

    /// Open a sequence for `id` with a byte allowance. Fails if the id is
    /// already open (duplicate header).
    pub fn open(&mut self, id: u64, allowance: usize) -> Result<(), WireError> {
        if self.open.contains_key(&id) {
            return Err(WireError::SequenceAlreadyOpen { id });
        }
        self.open.insert(
            id,
            OpenSequence {
                next_seq: 0,
                allowance,
                text: String::new(),
                bytes: 0,
            },
        );
        Ok(())
    }

    /// Accept one chunk. Chunks must be nonempty, strictly sequential, and
    /// keep the reassembled byte count within the allowance.
    pub fn chunk(&mut self, id: u64, seq: u64, data: &str) -> Result<(), WireError> {
        let Some(state) = self.open.get_mut(&id) else {
            return Err(WireError::StaleId { id });
        };
        if data.is_empty() {
            return Err(WireError::EmptyChunk { id });
        }
        if seq != state.next_seq {
            return Err(WireError::SequenceGap {
                id,
                expected: state.next_seq,
                got: seq,
            });
        }
        let new_bytes = state.bytes.saturating_add(data.len());
        if new_bytes > state.allowance {
            return Err(WireError::OverAllowance {
                id,
                allowance: state.allowance,
            });
        }
        state.text.push_str(data);
        state.bytes = new_bytes;
        state.next_seq += 1;
        Ok(())
    }

    /// Terminate a sequence and return the reassembled text. Fails if the
    /// id is not open (stale or duplicate terminator).
    pub fn end(&mut self, id: u64) -> Result<String, WireError> {
        let Some(state) = self.open.remove(&id) else {
            return Err(WireError::StaleId { id });
        };
        Ok(state.text)
    }

    /// Whether `id` currently has an open sequence.
    pub fn is_open(&self, id: u64) -> bool {
        self.open.contains_key(&id)
    }

    /// Number of currently open sequences.
    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Drop every open sequence without returning payloads (retirement).
    pub fn clear(&mut self) {
        self.open.clear();
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(kind_name(*self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn frame_bytes(obj: &serde_json::Value) -> Vec<u8> {
        let payload = serde_json::to_vec(obj).unwrap();
        let mut out = (payload.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(&payload);
        out
    }

    #[test]
    fn round_trips_a_call_frame() {
        let mut fields = serde_json::Map::new();
        fields.insert("name".into(), json!("read_file"));
        fields.insert("result_cap".into(), json!(4096));
        let frame = Frame::new(Kind::Call, 7, fields);
        let mut buf = Vec::new();
        write_frame(&mut buf, &frame).unwrap();
        let read = read_frame(&mut &buf[..]).unwrap();
        assert_eq!(read, frame);
    }

    #[test]
    fn rejects_zero_and_oversized_lengths_before_allocation() {
        let mut zero = 0u32.to_be_bytes().to_vec();
        zero.extend_from_slice(b"{}");
        assert_eq!(
            read_frame(&mut &zero[..]),
            Err(WireError::LengthOutOfRange(0))
        );
        let mut big = 65537u32.to_be_bytes().to_vec();
        big.extend_from_slice(b"{}");
        assert_eq!(
            read_frame(&mut &big[..]),
            Err(WireError::LengthOutOfRange(65537))
        );
    }

    #[test]
    fn rejects_bad_version_kind_and_reserved_ids() {
        assert_eq!(
            parse_frame(r#"{"v":1,"kind":"hello","id":0,"build":"b"}"#),
            Err(WireError::UnsupportedVersion)
        );
        assert_eq!(
            parse_frame(r#"{"v":2,"kind":"nope","id":0}"#),
            Err(WireError::UnknownKind)
        );
        assert_eq!(
            parse_frame(r#"{"v":2,"kind":"hello","id":3,"build":"b"}"#),
            Err(WireError::InvalidId)
        );
        assert_eq!(
            parse_frame(r#"{"v":2,"kind":"call","id":0,"name":"x","result_cap":1}"#),
            Err(WireError::InvalidId)
        );
    }

    #[test]
    fn rejects_extra_and_duplicate_fields() {
        assert!(matches!(
            parse_frame(r#"{"v":2,"kind":"close","id":0,"extra":1}"#),
            Err(WireError::UnexpectedFields(_))
        ));
        assert!(matches!(
            parse_frame(r#"{"v":2,"v":2,"kind":"close","id":0}"#),
            Err(WireError::InvalidJson(_))
        ));
    }

    #[test]
    fn rejects_empty_chunk_and_bad_status() {
        assert_eq!(
            parse_frame(r#"{"v":2,"kind":"args","id":1,"seq":0,"data":""}"#),
            Err(WireError::EmptyChunk { id: 1 })
        );
        assert!(matches!(
            parse_frame(r#"{"v":2,"kind":"end","id":1,"status":"maybe"}"#),
            Err(WireError::UnexpectedFields(_))
        ));
        assert!(parse_frame(r#"{"v":2,"kind":"end","id":1}"#).is_ok());
    }

    #[test]
    fn assembler_reassembles_and_enforces_order_and_allowance() {
        let mut a = Assembler::new();
        a.open(1, 5).unwrap();
        a.chunk(1, 0, "ab").unwrap();
        assert_eq!(
            a.chunk(1, 2, "cd"),
            Err(WireError::SequenceGap {
                id: 1,
                expected: 1,
                got: 2
            })
        );
        assert_eq!(
            a.chunk(1, 1, "cdef"),
            Err(WireError::OverAllowance {
                id: 1,
                allowance: 5
            })
        );
        a.chunk(1, 1, "cd").unwrap();
        assert_eq!(a.end(1).unwrap(), "abcd");
        assert_eq!(a.end(1), Err(WireError::StaleId { id: 1 }));
        assert_eq!(a.chunk(1, 0, "x"), Err(WireError::StaleId { id: 1 }));
    }

    #[test]
    fn id_allocator_increases_and_closes_before_wrap() {
        let mut alloc = IdAllocator::new();
        assert_eq!(alloc.next_id(), Some(1));
        assert_eq!(alloc.next_id(), Some(2));
        assert_eq!(alloc.next_id(), Some(3));
        // Construct the wrap boundary directly: the allocator must hand
        // out u64::MAX - 1 and then close rather than wrap to 0.
        let mut near = IdAllocator { next: u64::MAX - 1 };
        assert_eq!(near.next_id(), Some(u64::MAX - 1));
        assert_eq!(near.next_id(), None);
        assert_eq!(near.next_id(), None);
    }

    #[test]
    fn split_prefix_and_split_utf8_still_parse() {
        // A frame whose prefix and payload arrive in separate reads is
        // handled by read_exact; a multi-byte char inside a data chunk
        // parses as one JSON string.
        let bytes = frame_bytes(&json!({
            "v": PROTOCOL_VERSION, "kind": "data", "id": 9, "seq": 0, "data": "héllo"
        }));
        let read = read_frame(&mut &bytes[..]).unwrap();
        assert_eq!(read.field("data").and_then(|v| v.as_str()), Some("héllo"));
    }
}
