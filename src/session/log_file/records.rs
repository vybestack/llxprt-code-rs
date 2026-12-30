//! Bodies are JSON inside the authenticated frame. The kind lives only in the frame.
use super::{format::OVERHEAD, Offset, Record, RecordKind, MAX_BODY_SIZE};
use crate::{
    context_gateway::{ExecutionIntent, ProviderClass, TurnKind},
    session::conversation::LlmUsage,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serdes_ai::core::{messages::ToolCallArgs, ModelRequestPart, ModelResponsePart};
use std::{
    fmt,
    io::{self, Write},
};

impl Serialize for Offset {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.get())
    }
}
impl<'de> Deserialize<'de> for Offset {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Self::new(u64::deserialize(deserializer)?).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PayloadError {
    #[error("unexpected record kind")]
    Kind,
    #[error("{0:?} exceeds its payload limits")]
    Limit(RecordKind),
    #[error("invalid {0:?} payload")]
    Json(RecordKind),
}

/// Measures a payload, so its buffer is allocated once with room to seal it in place.
struct Measure {
    len: usize,
    limit: usize,
}
impl Write for Measure {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.len {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.len += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub trait Payload: Serialize + DeserializeOwned {
    const KIND: RecordKind;
    const LIMIT: usize;
    fn validate(&self) -> Result<(), PayloadError> {
        Ok(())
    }
    fn encode(&self) -> Result<Vec<u8>, PayloadError> {
        self.validate()?;
        encode_json(self, Self::KIND, Self::LIMIT)
    }
    /// The length `encode` would produce, without holding the encoded bytes.
    fn encoded_len(&self) -> Result<usize, PayloadError> {
        self.validate()?;
        json_len(self, Self::KIND, Self::LIMIT)
    }
    fn decode(frame: &Record) -> Result<Self, PayloadError> {
        let payload: Self = decode_json(frame, Self::KIND, Self::LIMIT)?;
        payload.validate()?;
        Ok(payload)
    }
}

pub(super) fn json_len<T: Serialize>(
    value: &T,
    kind: RecordKind,
    limit: usize,
) -> Result<usize, PayloadError> {
    let mut size = Measure { len: 0, limit };
    serde_json::to_writer(&mut size, value).map_err(|err| {
        if err.is_io() {
            PayloadError::Limit(kind)
        } else {
            PayloadError::Json(kind)
        }
    })?;
    Ok(size.len)
}

pub(super) fn encode_json<T: Serialize>(
    value: &T,
    kind: RecordKind,
    limit: usize,
) -> Result<Vec<u8>, PayloadError> {
    let len = json_len(value, kind, limit)?;
    encode_measured(value, kind, len)
}

/// Encodes a value whose length [`json_len`] has already checked.
pub(super) fn encode_measured<T: Serialize>(
    value: &T,
    kind: RecordKind,
    len: usize,
) -> Result<Vec<u8>, PayloadError> {
    let mut bytes = Vec::with_capacity(len + OVERHEAD);
    serde_json::to_writer(&mut bytes, value).map_err(|_| PayloadError::Json(kind))?;
    Ok(bytes)
}

/// Serializes as the string that holds the value's JSON, without building that string.
/// The value must be one [`json_len`] has accepted.
pub(super) struct JsonText<'a, T>(pub &'a T);
impl<T: Serialize> Serialize for JsonText<'_, T> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}
impl<T: Serialize> fmt::Display for JsonText<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        serde_json::to_writer(TextWriter(f), self.0).map_err(|_| fmt::Error)
    }
}
struct TextWriter<'a, 'b>(&'a mut fmt::Formatter<'b>);
impl Write for TextWriter<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let text = std::str::from_utf8(buf).map_err(|_| io::ErrorKind::InvalidData)?;
        fmt::Write::write_str(self.0, text).map_err(io::Error::other)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn decode_json<T: DeserializeOwned>(
    frame: &Record,
    kind: RecordKind,
    limit: usize,
) -> Result<T, PayloadError> {
    if frame.kind != kind {
        return Err(PayloadError::Kind);
    }
    if frame.body.len() > limit {
        return Err(PayloadError::Limit(kind));
    }
    serde_json::from_slice(&frame.body).map_err(|_| PayloadError::Json(kind))
}

impl Payload for TurnStart {
    const KIND: RecordKind = RecordKind::TurnStart;
    const LIMIT: usize = 4 * 1024 * 1024;
}
impl Payload for Message {
    const KIND: RecordKind = RecordKind::Message;
    const LIMIT: usize = MAX_BODY_SIZE;
    fn encode(&self) -> Result<Vec<u8>, PayloadError> {
        encode_json(&StoredMessage::from(self), Self::KIND, Self::LIMIT)
    }
    fn encoded_len(&self) -> Result<usize, PayloadError> {
        json_len(&StoredMessage::from(self), Self::KIND, Self::LIMIT)
    }
    fn decode(frame: &Record) -> Result<Self, PayloadError> {
        let stored: LoadedMessage = decode_json(frame, Self::KIND, Self::LIMIT)?;
        let mut message = Message {
            parts: stored.parts,
            kind: stored.kind,
        };
        for (part, call) in stored.raw_arguments {
            restore_raw(&mut message, part, call).ok_or(PayloadError::Json(Self::KIND))?;
        }
        Ok(message)
    }
}

/// Tool arguments that are raw text and arguments that are a JSON string have the same
/// JSON form. The record lists the raw ones, so a message reads back as it was written.
#[derive(Serialize)]
struct StoredMessage<'a> {
    parts: &'a [ModelRequestPart],
    kind: &'a str,
    /// The request part and the reply part of each raw-text argument.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    raw_arguments: Vec<(usize, usize)>,
}
impl<'a> From<&'a Message> for StoredMessage<'a> {
    fn from(message: &'a Message) -> Self {
        Self {
            parts: &message.parts,
            kind: &message.kind,
            raw_arguments: raw_arguments(message),
        }
    }
}
#[derive(Deserialize)]
struct LoadedMessage {
    parts: Vec<ModelRequestPart>,
    kind: String,
    #[serde(default)]
    raw_arguments: Vec<(usize, usize)>,
}

fn raw_arguments(message: &Message) -> Vec<(usize, usize)> {
    let mut raw = Vec::new();
    for (index, part) in message.parts.iter().enumerate() {
        let ModelRequestPart::ModelResponse(reply) = part else {
            continue;
        };
        for (slot, part) in reply.parts.iter().enumerate() {
            let ModelResponsePart::ToolCall(call) = part else {
                continue;
            };
            if matches!(call.args, ToolCallArgs::String(_)) {
                raw.push((index, slot));
            }
        }
    }
    raw
}

fn restore_raw(message: &mut Message, part: usize, slot: usize) -> Option<()> {
    let ModelRequestPart::ModelResponse(reply) = message.parts.get_mut(part)? else {
        return None;
    };
    let ModelResponsePart::ToolCall(call) = reply.parts.get_mut(slot)? else {
        return None;
    };
    let ToolCallArgs::Json(serde_json::Value::String(text)) = &mut call.args else {
        return None;
    };
    call.args = ToolCallArgs::String(std::mem::take(text));
    Some(())
}
impl Payload for SendIntent {
    const KIND: RecordKind = RecordKind::SendIntent;
    const LIMIT: usize = 8192;
}
impl Payload for Reply {
    const KIND: RecordKind = RecordKind::Reply;
    const LIMIT: usize = MAX_BODY_SIZE;
}
impl Payload for ToolStart {
    const KIND: RecordKind = RecordKind::ToolStart;
    const LIMIT: usize = 4096;
}
impl Payload for ToolResult {
    const KIND: RecordKind = RecordKind::ToolResult;
    const LIMIT: usize = MAX_BODY_SIZE;
}
// Leave room below serde_json's recursion limit for embedding values in Head.
fn check_depth(
    value: &serde_json::Value,
    kind: RecordKind,
    depth: usize,
) -> Result<(), PayloadError> {
    if depth > 64 {
        return Err(PayloadError::Limit(kind));
    }
    match value {
        serde_json::Value::Array(items) => items
            .iter()
            .try_for_each(|v| check_depth(v, kind, depth + 1)),
        serde_json::Value::Object(fields) => fields
            .values()
            .try_for_each(|v| check_depth(v, kind, depth + 1)),
        _ => Ok(()),
    }
}
impl Payload for Policy {
    fn validate(&self) -> Result<(), PayloadError> {
        check_depth(&self.0, Self::KIND, 0)
    }
    const KIND: RecordKind = RecordKind::Policy;
    const LIMIT: usize = 64 * 1024;
}
impl Payload for Telemetry {
    fn validate(&self) -> Result<(), PayloadError> {
        check_depth(&self.0, Self::KIND, 0)
    }
    const KIND: RecordKind = RecordKind::Telemetry;
    const LIMIT: usize = 1024 * 1024;
}
impl Payload for TurnEnd {
    const KIND: RecordKind = RecordKind::TurnEnd;
    const LIMIT: usize = 8 * 1024 * 1024;
}
impl Payload for Head {
    fn validate(&self) -> Result<(), PayloadError> {
        self.context.validate()?;
        self.policy.validate()
    }
    const KIND: RecordKind = RecordKind::Head;
    const LIMIT: usize = 256 * 1024;
}
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub cwd: String,
    pub dev: u64,
    pub ino: u64,
}

#[derive(Serialize, Deserialize)]
pub struct TurnStart {
    /// A fork also increments attempt. Keep the reservation decision here so
    /// a reader need not open a failed sibling to distinguish the two.
    #[serde(default)]
    pub retry: bool,
    pub turn: u32,
    pub attempt: u32,
    pub branch: String,
    pub prompt: String,
    pub prompt_digest: String,
    pub workspace: Workspace,
    pub settings_digest: [u8; 32],
    pub parent: Option<Offset>,
}

pub type Message = serdes_ai::core::ModelRequest;

/// Logical transport coordinates, independent of the file location and process.
#[derive(Clone, Serialize, Deserialize)]
pub struct SendIntent {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nudge_ids: Vec<String>,
    pub identity: String,
    pub branch: String,
    pub epoch: u64,
    pub context_version: u64,
    pub allowance: usize,
    pub class: ProviderClass,
    pub kind: TurnKind,
    pub attempt: u32,
    pub request_hash: String,
    pub contract_hash: String,
    pub size: u64,
    pub estimated_input: u64,
    pub retry: u8,
    pub prefix: Option<super::InheritedPrefix>,
}

#[derive(Serialize, Deserialize)]
pub struct Reply<R = String> {
    pub codex_bucket: Option<crate::session::buckets::ServingBucket>,
    pub identity: String,
    /// Exact UTF-8 JSON bytes of the validated adapter LlmResult.
    pub response: R,
    pub usage: LlmUsage,
    pub input_tokens: Option<u64>,
    pub executions: Vec<ExecutionIntent>,
}

impl<R> Reply<R> {
    pub(super) fn with_response<S>(self, response: S) -> Reply<S> {
        Reply {
            codex_bucket: self.codex_bucket,
            identity: self.identity,
            response,
            usage: self.usage,
            input_tokens: self.input_tokens,
            executions: self.executions,
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStart {
    pub id: String,
    pub name: String,
    pub argument_digest: [u8; 32],
    pub read_only: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ToolResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) admission: Option<Admission>,
    pub id: String,
    pub ok: bool,
    pub refused: bool,
    /// Omitted when the linked return Message already contains this text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact: Option<String>,
}

impl ToolResult {
    /// Read the exact text written by tool_return_request, including unprefixed errors.
    pub(super) fn live_text(&self, message: Message) -> Option<String> {
        use serdes_ai::core::{messages::ToolReturnContent, ModelRequestPart};
        let mut parts = message.parts.into_iter();
        let ModelRequestPart::ToolReturn(part) = parts.next()? else {
            return None;
        };
        if parts.next().is_some() || part.tool_call_id.as_deref() != Some(&self.id) {
            return None;
        }
        match part.content {
            ToolReturnContent::Text { content } if self.ok => Some(content),
            ToolReturnContent::Error { error } if !self.ok => Some(error.message),
            _ => None,
        }
    }
}

/// For pass and digest verdicts the admitted bytes live in the return Message.
/// A drop stub must never replace the evidence in a range read.
#[derive(Clone, Serialize, Deserialize)]
pub struct Admission {
    pub(crate) previous: Option<super::EvidencePlace>,
    pub(crate) checkpoint: super::ContextCheckpoint,
    pub(crate) events: Vec<serde_json::Value>,
    pub(crate) start: u64,
    pub(crate) handle: String,
    pub(crate) dropped: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Policy(pub serde_json::Value);
#[derive(Serialize, Deserialize)]
pub struct Telemetry(pub serde_json::Value);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub rounds: usize,
    pub tool_entries: usize,
    pub assistant_bytes: usize,
    pub argument_bytes: usize,
    pub result_bytes: usize,
    pub request_bytes: u64,
    pub reply_bytes: u64,
    // Each reply can report u64::MAX. The sum of up to usize::MAX
    // replies fits in u128 even when the public u64 aggregate is unavailable.
    pub request_tokens: u128,
    pub response_tokens: u128,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Interruption {
    SendIntent(String),
    ToolStart(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Completed { summary: String },
    Failed { error: String },
    Interrupted { reason: Option<Interruption> },
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnEnd {
    pub(super) calls: super::gateway::Calls,
    pub start: Offset,
    pub outcome: Outcome,
    pub totals: Totals,
}

/// Keep retry metadata here so reservation need not open the failed branch.
#[derive(Clone, Serialize, Deserialize)]
pub struct LastAttempt {
    pub turn: u32,
    pub attempt: u32,
    pub parent: Option<Offset>,
    pub prompt_hash: [u8; 32],
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Head {
    pub generation: u64,
    pub journal_id: String,
    pub progress: Option<(String, usize, usize)>,
    pub seed_tip: Option<Offset>,
    pub(super) calls: super::gateway::Calls,
    pub active_tip: Option<Offset>,
    pub latest_completed: Option<Offset>,
    pub next_branch_seq: u64,
    pub first_turn: u32,
    pub turn_count: u64,
    pub totals: Totals,
    pub policy: Policy,
    pub context: super::ContextState,
    pub workspace: Workspace,
    pub last_attempt: Option<LastAttempt>,
}
