//! Session read shapes. Storage payloads live in log_file::records.
use serde::{Deserialize, Serialize};

/// One round of the turn loop: the assistant message (with its tool calls) and the
/// executed results. A final no-tool round has empty `calls`; this is the
/// assistant's final response and is always persisted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundRecord {
    /// Safe readable thinking projection owned by this round.
    pub thinking: String,
    /// Private provider replay state; never a transcript display field.
    #[serde(deserialize_with = "required_continuation")]
    pub continuation: Option<crate::reasoning::Continuation>,
    /// Assistant text emitted alongside the tool calls of this round.
    pub assistant: String,
    /// The tool calls made in this round (empty for the final response).
    pub calls: Vec<ToolCallRecord>,
}

impl RoundRecord {
    /// A round of the running turn. Its reply is already saved, so only the calls are held.
    pub(crate) fn saved_reply() -> Self {
        Self {
            thinking: String::new(),
            continuation: None,
            assistant: String::new(),
            calls: Vec::new(),
        }
    }

    /// Lets go of the reply, which is already saved.
    pub(crate) fn release_reply(&mut self) {
        let calls = std::mem::take(&mut self.calls);
        *self = Self {
            calls,
            ..Self::saved_reply()
        };
    }
}

/// A recorded tool call for a persisted tool transcript.
#[derive(Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    /// The provider-assigned tool call id (persisted and replayed verbatim).
    pub id: String,
    pub name: String,
    /// Valid argument-object JSON in the adapter's semantic representation. Providers preserve
    /// malformed raw strings only long enough for the host to reject them before execution.
    pub args: String,
    /// Whether the tool run reported success.
    pub ok: bool,
    /// True when the host refused to run the call (budget exhaustion);
    /// refused records never consume tool-call budget. Naming failures have
    /// `ok=false, refused=false`: they consume budget without executing a capability.
    #[serde(default)]
    pub refused: bool,
    /// The persisted filter representation of the result: the compact record the
    /// checkpointed transcript and the context store keep (the CTXDIGEST or drop
    /// stub, or verbatim bytes below the bulk threshold).
    pub result: String,
    /// The live projection the provider request carries: the sanitized admitted
    /// content released only after the same ingress record was admitted and
    /// published (#66). Diverges from `result` only for bulk evidence.
    ///
    /// Transient by design: it is exactly the payload the durable representation
    /// exists to keep OUT of the transcript, so it is never serialized. The
    /// agent-owned rounds release it once the round's messages are saved, except in a
    /// one-command mission, which answers with it. Store-side transcript clones
    /// release it before checkpoint/finalize/fail publication; a reloaded
    /// record reads it back as the empty string (the compact `result` stays the
    /// only representation in this record).
    #[serde(default, skip_serializing)]
    pub result_live: String,
}

/// Debug intentionally omits the transient live payload.  Unlike `result`, that
/// payload is the admitted provider evidence and must never be exposed by a
/// diagnostic of an in-memory session record.
impl std::fmt::Debug for ToolCallRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolCallRecord")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("args", &self.args)
            .field("ok", &self.ok)
            .field("refused", &self.refused)
            .field("result", &self.result)
            .field("result_live_len", &self.result_live.len())
            .finish()
    }
}

/// One scheduled reissue of an interrupted SSE request. No partial reply is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamRetryRecord {
    pub round: usize,
    pub retry: u8,
    pub delay_ms: u64,
    pub events: usize,
}

/// Lifecycle of one branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lifecycle {
    Pending,
    Completed,
    Failed,
    Interrupted,
}

/// A single addressable attempt at one turn. `parent_*` records the lineage this
/// branch continues: the branch it was forked from, plus that parent's turn and attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BranchRecord {
    /// Per-call observations, never materialized as model context.
    pub telemetry: Option<crate::telemetry::Telemetry>,
    /// Globally unique branch id, allocated from a checked counter.
    pub branch_id: String,
    /// 1-based turn number within the session.
    pub turn: u32,
    /// Attempt id within this turn (1 for the first attempt, 2+ for branches).
    pub attempt: u32,
    /// The branch this one continues (its parent lineage). `None` for the root branch.
    pub parent_branch: Option<String>,
    pub parent_turn: u32,
    pub parent_attempt: u32,
    /// The exact prompt that started this attempt.
    pub prompt: String,
    pub digest: String,
    /// Lifecycle state of this branch.
    pub lifecycle: Lifecycle,
    /// Writer-maintained round count and transcript totals.
    #[serde(default)]
    pub round_count: usize,
    #[serde(default)]
    pub tool_entry_count: usize,
    #[serde(default)]
    pub assistant_bytes: usize,
    #[serde(default)]
    pub argument_bytes: usize,
    #[serde(default)]
    pub result_bytes: usize,
    /// Facts about the latest round used to validate completed lifecycle metadata.
    #[serde(default)]
    pub final_round_has_calls: bool,
    #[serde(default)]
    pub final_round_assistant_digest: [u8; 32],
    /// Transport reissues, independent of assistant/tool history.
    pub stream_retries: Vec<StreamRetryRecord>,
    /// Final plain-text summary (completed branches).
    #[serde(default)]
    pub summary: String,
    /// Terminal error description (failed branches).
    #[serde(default)]
    pub error: String,
}

/// Derived inspection view.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionState {
    pub first_turn: u32,
    /// Durable universal gateway protocol, replayed with the session transaction log.
    pub provider_epoch: u64,
    /// Running number of tool entries across every branch.
    #[serde(default)]
    pub tool_entry_count: usize,
    /// In-memory cross-check for branch round counts; reconstructed from branch metadata
    /// from the transcript and never serialized.
    #[serde(skip)]
    pub round_count_total: usize,
    pub render_contracts: Vec<crate::context_gateway::RenderPublication>,
    pub version: u32,
    pub session_id: String,
    /// Canonical working directory pinned on the first turn.
    pub cwd: Option<String>,
    /// Filesystem device and inode of the atomically opened workspace root.
    #[serde(default)]
    pub cwd_dev: u64,
    #[serde(default)]
    pub cwd_ino: u64,
    #[serde(default)]
    pub branches: Vec<BranchRecord>,
    /// Source of unique branch ids (checked increments).
    #[serde(default)]
    pub next_branch_seq: u64,
}

fn required_continuation<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<crate::reasoning::Continuation>, D::Error> {
    Option::deserialize(d)
}
