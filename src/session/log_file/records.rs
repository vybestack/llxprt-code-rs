//! Bodies are JSON inside the authenticated frame. The kind lives only in the frame.
use super::{Offset, Record, RecordKind, MAX_BODY_SIZE};
use crate::{
    context_gateway::{ExecutionIntent, ProviderClass, TurnKind},
    session::conversation::LlmUsage,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::io::{self, Write};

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

struct Bounded {
    bytes: Vec<u8>,
    limit: usize,
}
impl Write for Bounded {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::ErrorKind::WriteZero.into());
        }
        self.bytes.extend_from_slice(buf);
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
        let mut out = Bounded {
            bytes: Vec::new(),
            limit: Self::LIMIT,
        };
        serde_json::to_writer(&mut out, self).map_err(|err| {
            if err.is_io() {
                PayloadError::Limit(Self::KIND)
            } else {
                PayloadError::Json(Self::KIND)
            }
        })?;
        Ok(out.bytes)
    }
    fn decode(frame: &Record) -> Result<Self, PayloadError> {
        if frame.kind != Self::KIND {
            return Err(PayloadError::Kind);
        }
        if frame.body.len() > Self::LIMIT {
            return Err(PayloadError::Limit(Self::KIND));
        }
        let payload: Self =
            serde_json::from_slice(&frame.body).map_err(|_| PayloadError::Json(Self::KIND))?;
        payload.validate()?;
        Ok(payload)
    }
}

impl Payload for TurnStart {
    const KIND: RecordKind = RecordKind::TurnStart;
    const LIMIT: usize = 4 * 1024 * 1024;
}
impl Payload for Message {
    const KIND: RecordKind = RecordKind::Message;
    const LIMIT: usize = MAX_BODY_SIZE;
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

/// The container environment a session executes in. Absent means local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerBinding {
    pub name: String,
    pub generation: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerBinding>,
}

pub type Message = serdes_ai::core::ModelRequest;

/// Logical transport coordinates, independent of the file location and process.
#[derive(Clone, Serialize, Deserialize)]
pub struct SendIntent {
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
pub struct Reply {
    pub codex_bucket: Option<crate::session::buckets::ServingBucket>,
    pub identity: String,
    /// Exact UTF-8 JSON bytes of the validated adapter LlmResult.
    pub response: String,
    pub usage: LlmUsage,
    pub input_tokens: Option<u64>,
    pub executions: Vec<ExecutionIntent>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<ContainerBinding>,
}
