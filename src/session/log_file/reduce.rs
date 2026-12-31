//! The same state machine checks prospective batches and authenticated crash suffixes.
use super::{
    format::FileHeader, records::*, reply_facts::ReplyFacts, store::Result, Offset, Record,
    RecordKind, Request, Store, StoreError,
};
use crate::{
    context_gateway::{hash_valid, ExecutionIntent, ProviderClass},
    limits::*,
    session::conversation::LlmResult,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, VecDeque};

#[derive(Clone)]
enum Phase {
    Prompt,
    Replacement,
    Ready,
    Sent,
    Assistant,
    Starting,
    Tools,
    ResultMessage(Box<ToolResult>),
    Final,
}

#[derive(Clone)]
pub(super) struct Turn {
    pub request: Request,
    pub nudges: super::nudge::Ledger,
    supports_nudges: bool,
    boundary: bool,
    /// The file this turn appends to.
    pub generation: u64,
    pub tip: Offset,
    pub totals: Totals,
    pub parent: Option<Offset>,
    pub calls: super::gateway::Calls,
    pub retry: Option<SendIntent>,
    phase: Phase,
    pub policy: Option<Policy>,
    pub context: super::ContextState,
    telemetry: bool,
    stopped: bool,
    pub(super) bare_root: bool,
    pub sends: BTreeSet<String>,
    pub ids: BTreeSet<String>,
    sent: Option<SendIntent>,
    planned: VecDeque<ToolStart>,
    pub pending: VecDeque<ToolStart>,
    answer_hash: [u8; 32],
    command_hash: Option<[u8; 32]>,
}

impl Store {
    pub(super) fn file_salt(&self) -> Result<[u8; 16]> {
        Ok(FileHeader::decode(self.log.codec.header)?.salt)
    }
    pub(super) fn begin(&self, frame: &Record) -> Result<Turn> {
        let s = self.read_start(frame)?;
        if s.branch != format!("b{}", self.head.next_branch_seq) {
            return Err(StoreError::Corrupt);
        }
        let request = Request {
            branch_id: s.branch,
            turn: s.turn,
            attempt: s.attempt,
            replay: false,
            retry: s.retry,
            round_count: 0,
            summary: String::new(),
            prompt: s.prompt,
            start: frame.offset,
            end: None,
            file_salt: self.file_salt()?,
        };
        Ok(Turn {
            nudges: Default::default(),
            supports_nudges: self.version() == crate::session::NUDGE_STORE_VERSION,
            boundary: false,
            request,
            generation: self.log.generation,
            tip: frame.offset,
            totals: Totals::default(),
            parent: s.parent,
            calls: self.selected_calls(s.parent)?,
            retry: None,
            phase: Phase::Prompt,
            policy: None,
            context: self.head.context.clone(),
            telemetry: false,
            stopped: false,
            bare_root: false,
            sends: BTreeSet::new(),
            ids: BTreeSet::new(),
            sent: None,
            planned: VecDeque::new(),
            pending: VecDeque::new(),
            answer_hash: [0; 32],
            command_hash: None,
        })
    }
}

impl From<&ExecutionIntent> for ToolStart {
    fn from(c: &ExecutionIntent) -> Self {
        Self {
            id: c.id.clone(),
            name: c.tool.clone(),
            argument_digest: Sha256::digest(&c.args).into(),
            read_only: c.read_only,
        }
    }
}

impl Turn {
    pub fn has_admitted_answer(&self) -> bool {
        matches!(self.phase, Phase::Final) && self.stopped && !self.telemetry
    }
    pub fn can_cut(&self) -> bool {
        matches!(self.phase, Phase::Ready) && self.retry.is_none()
    }
    pub fn resume(&mut self, seed: super::rollover::Seed, tip: Offset) {
        self.phase = Phase::Ready;
        self.tip = tip;
        self.totals = seed.totals;
        self.sends = seed.sends;
        self.nudges = seed.nudges;
        self.ids = seed.ids;
        self.request.round_count = self.totals.rounds;
    }
    pub fn apply(&mut self, frame: &Record) -> Result<()> {
        if self.telemetry || frame.back != Some(self.tip) {
            return Err(StoreError::Transition);
        }
        if self.nudges.expected.is_some() && frame.kind != RecordKind::Message {
            return Err(StoreError::Transition);
        }
        match (&self.phase, frame.kind) {
            (_, RecordKind::Nudge) if self.supports_nudges => {
                self.nudges.record(
                    super::nudge::RecordV1::decode(frame)?,
                    self.boundary && self.can_cut(),
                )?;
            }
            (Phase::Replacement, RecordKind::Message) => self.message(&Message::decode(frame)?)?,
            (Phase::Replacement, _) => return Err(StoreError::Transition),
            (Phase::ResultMessage(_), RecordKind::Message) => self.tool_result(frame)?,
            (Phase::ResultMessage(_), _) => return Err(StoreError::Transition),
            (_, RecordKind::Message) => self.message(&Message::decode(frame)?)?,
            (Phase::Ready, RecordKind::SendIntent) => self.send(SendIntent::decode(frame)?)?,
            (Phase::Sent, RecordKind::Reply) => {
                let reply = <Reply>::decode(frame)?;
                let facts = || serde_json::from_str(&reply.response);
                self.reply(&reply, reply.response.len(), facts, frame.offset)?
            }
            (Phase::Starting, RecordKind::ToolStart) => {
                let tool = ToolStart::decode(frame)?;
                if self.planned.pop_front().as_ref() != Some(&tool) {
                    return Err(StoreError::Transition);
                }
                self.pending.push_back(tool);
                if self.planned.is_empty() {
                    self.phase = Phase::Tools;
                }
            }
            (Phase::Tools, RecordKind::ToolResult) => {
                let result = ToolResult::decode(frame)?;
                let call = self.pending.front().ok_or(StoreError::Transition)?;
                if call.id != result.id || result.refused && result.ok {
                    return Err(StoreError::Transition);
                }
                // A torn batch must leave the tool pending until its output is durable.
                self.phase = Phase::ResultMessage(Box::new(result));
            }
            (phase, RecordKind::Policy) if !matches!(phase, Phase::Prompt) => {
                self.apply_policy(frame)?;
            }
            (_, RecordKind::Telemetry) => self.telemetry(frame)?,
            _ => return Err(StoreError::Transition),
        }
        self.tip = frame.offset;
        Ok(())
    }
    /// Applies a live reply before its record is encoded, and refuses one that could not be
    /// read again before any append. `len` is the length of the reply's own JSON.
    pub fn admit(
        &mut self,
        reply: &Reply<JsonText<'_, LlmResult>>,
        len: usize,
        pos: Offset,
    ) -> Result<()> {
        if self.telemetry || !matches!(self.phase, Phase::Sent) {
            return Err(StoreError::Transition);
        }
        self.reply(reply, len, || ReplyFacts::of(reply.response.0), pos)?;
        self.tip = pos;
        Ok(())
    }
    /// Applies the message of the reply just admitted, also before it is encoded.
    pub fn admit_message(&mut self, message: &Message, pos: Offset) -> Result<()> {
        if !matches!(self.phase, Phase::Assistant) {
            return Err(StoreError::Transition);
        }
        self.message(message)?;
        self.tip = pos;
        Ok(())
    }
    fn apply_policy(&mut self, frame: &Record) -> Result<()> {
        use super::policy::Delta;
        match Delta::decode(frame)? {
            Delta::Binding(p) if self.sends.is_empty() && self.policy.is_none() => {
                self.policy = Some(p)
            }
            change @ Delta::SystemHead { .. } => {
                if !self.can_cut() || !self.sends.is_empty() || self.parent.is_none() {
                    return Err(StoreError::Transition);
                }
                self.context.apply(change)?;
                self.phase = Phase::Replacement;
            }
            Delta::Floor(_) if !self.sends.is_empty() => {
                return Err(StoreError::Transition);
            }
            change => self.context.apply(change)?,
        }
        Ok(())
    }
    fn tool_result(&mut self, frame: &Record) -> Result<()> {
        let Phase::ResultMessage(result) = &mut self.phase else {
            return Err(StoreError::Transition);
        };
        let text = result
            .live_text(Message::decode(frame)?)
            .ok_or(StoreError::Transition)?;
        let call = self.pending.pop_front().ok_or(StoreError::Transition)?;
        if result.ok
            && call.name == "run_shell_command"
            && self.totals.rounds == 1
            && self.ids.len() == 1
        {
            let answer = if text.trim().is_empty() {
                "Named shell command completed successfully (no output)."
            } else {
                text.as_str()
            };
            self.command_hash = Some(Sha256::digest(answer).into());
        }
        if let Some(admission) = result.admission.take() {
            let bytes = admission.dropped.as_deref().unwrap_or(&text).as_bytes();
            let previous = &self.context.checkpoint;
            if admission.previous != self.context.evidence_tip
                || admission.start != previous.spine_len
                || admission.checkpoint.spine_len
                    != admission
                        .start
                        .checked_add(bytes.len() as u64)
                        .ok_or(StoreError::Limit)?
                || admission.checkpoint.applied
                    != previous.applied.checked_add(1).ok_or(StoreError::Limit)?
                || admission.handle
                    != crate::context_store::spine::SpineFrame::canonical_handle(
                        admission.start,
                        bytes,
                    )
            {
                return Err(StoreError::Transition);
            }
            self.context.evidence_tip = Some(super::EvidencePlace {
                generation: self.generation,
                offset: frame.offset,
            });
            self.context
                .apply(super::policy::Delta::Checkpoint(Box::new(
                    admission.checkpoint,
                )))?;
        }
        self.totals.tool_entries += 1;
        self.totals.result_bytes += result.compact.as_ref().unwrap_or(&text).len();
        self.boundary = self.pending.is_empty();
        self.phase = if self.pending.is_empty() {
            Phase::Ready
        } else {
            Phase::Tools
        };
        Ok(())
    }

    fn telemetry(&mut self, frame: &Record) -> Result<()> {
        let telemetry = Telemetry::decode(frame)?;
        if let Some(value) = telemetry.0.get("rejected_send") {
            let sent = self.sent.take().ok_or(StoreError::Transition)?;
            if value.as_str() != Some(&sent.identity) {
                return Err(StoreError::Transition);
            }
            // Transport backoff and stream loss share one reissue ordinal.
            // A subsequent send must match the same pinned input in both cases.
            if telemetry
                .0
                .get("retryable_transport")
                .and_then(|v| v.as_bool())
                == Some(true)
            {
                self.retry = Some(sent);
            }
            self.phase = Phase::Ready;
        } else if let Some(value) = telemetry.0.get("stream_retry") {
            let record: crate::session::StreamRetryRecord =
                serde_json::from_value(value.clone()).map_err(|_| StoreError::Transition)?;
            let sent = self.sent.take().ok_or(StoreError::Transition)?;
            if sent.class != ProviderClass::StatelessAttested
                || record.round != self.totals.rounds + 1
                || sent.retry.checked_add(1) != Some(record.retry)
            {
                return Err(StoreError::Transition);
            }
            self.retry = Some(sent);
            self.phase = Phase::Ready;
        } else {
            self.telemetry = true;
        }
        Ok(())
    }
    fn message(&mut self, message: &Message) -> Result<()> {
        use serdes_ai::core::ModelRequestPart::*;
        self.nudges.message(message)?;
        self.phase = match (&self.phase, message.parts.as_slice()) {
            (Phase::Replacement, [SystemPrompt(_)]) => Phase::Ready,
            (Phase::Prompt, [SystemPrompt(_)])
                if self.parent.is_none() && self.tip == self.request.start =>
            {
                Phase::Prompt
            }
            (Phase::Prompt, [UserPrompt(_)]) => {
                self.bare_root = self.parent.is_none() && self.tip == self.request.start;
                Phase::Ready
            }
            (Phase::Ready, [SystemPrompt(_)]) if self.bare_root && self.sends.is_empty() => {
                self.bare_root = false;
                Phase::Ready
            }
            (Phase::Ready | Phase::Final, [UserPrompt(_)]) if self.retry.is_none() => Phase::Ready,
            // The host may close a single-command mission with the successful
            // shell output itself. This message is not a provider reply.
            (Phase::Ready, [ModelResponse(response)]) => {
                let [serdes_ai::core::ModelResponsePart::Text(text)] = response.parts.as_slice()
                else {
                    return Err(StoreError::Transition);
                };
                self.answer_hash = Sha256::digest(&text.content).into();
                if self.command_hash.take() != Some(self.answer_hash) {
                    return Err(StoreError::Transition);
                }
                self.totals.rounds += 1;
                self.totals.assistant_bytes += text.content.len();
                Phase::Final
            }
            (Phase::Assistant, [ModelResponse(_)]) if self.planned.is_empty() => Phase::Final,
            (Phase::Assistant, [ModelResponse(_)]) => Phase::Starting,
            _ => return Err(StoreError::Transition),
        };
        Ok(())
    }
    fn send(&mut self, intent: SendIntent) -> Result<()> {
        self.boundary = false;
        if intent.nudge_ids != self.nudges.pending
            || (!intent.nudge_ids.is_empty()
                && intent.kind != crate::context_gateway::TurnKind::Conversation)
        {
            return Err(StoreError::Transition);
        }
        if let Some(old) = self.retry.take() {
            if old.retry.checked_add(1) != Some(intent.retry)
                || old.request_hash != intent.request_hash
                || old.contract_hash != intent.contract_hash
                || old.prefix != intent.prefix
                || old.class != intent.class
                || old.kind != intent.kind
                || old.size != intent.size
                || old.epoch != intent.epoch
            {
                return Err(StoreError::Transition);
            }
        } else if intent.retry != 0 {
            return Err(StoreError::Transition);
        }
        if intent.branch != self.request.branch_id
            || intent.attempt != self.request.attempt
            || intent.epoch == 0
            || intent.allowance == 0
            || intent.class == ProviderClass::Unattested
            || intent.identity.is_empty()
            || intent.identity.len() > 256
            || !hash_valid(&intent.request_hash)
            || !hash_valid(&intent.contract_hash)
            || !self.sends.insert(intent.identity.clone())
        {
            return Err(StoreError::Invalid("send intent"));
        }
        self.totals.request_bytes = add(self.totals.request_bytes, intent.size)?;
        self.command_hash = None;
        self.sent = Some(intent);
        self.phase = Phase::Sent;
        Ok(())
    }
    fn reply<R>(
        &mut self,
        reply: &Reply<R>,
        len: usize,
        facts: impl FnOnce() -> serde_json::Result<ReplyFacts>,
        pos: Offset,
    ) -> Result<()> {
        let sent = self.sent.take().ok_or(StoreError::Transition)?;
        self.nudges.pending.clear();
        if reply.identity != sent.identity || len > sent.allowance {
            return Err(StoreError::Invalid("response identity or allowance"));
        }
        let result = facts().map_err(|_| StoreError::Invalid("response"))?;
        if result.usage != reply.usage || result.calls.len() != reply.executions.len() {
            return Err(StoreError::Invalid("response metadata"));
        }
        // A recovery TurnEnd must fit even when all escaped IDs are unresolved.
        if result.calls.len() > 4096 {
            return Err(StoreError::Limit);
        }
        for (call, e) in result.calls.iter().zip(&reply.executions) {
            if call.id != e.id
                || call.name != e.tool
                || call.args_json != e.args
                || e.completion.is_some()
                || e.id.is_empty()
                || e.id.len() > MAX_TOOL_CALL_ID_BYTES
                || e.tool.is_empty()
                || e.tool.len() > MAX_TOOL_NAME_BYTES
                || !self.ids.insert(e.id.clone())
            {
                return Err(StoreError::Invalid("execution intent"));
            }
            self.totals.argument_bytes += e.args.len();
            self.planned.push_back(ToolStart::from(e));
        }
        self.calls.admit(
            &sent,
            reply,
            pos,
            sent.prefix.clone().ok_or(StoreError::Corrupt)?,
        );
        let t = &mut self.totals;
        t.rounds += usize::from(result.has_round_content());
        t.reply_bytes += len as u64;
        t.assistant_bytes += result.assistant_bytes();
        t.request_tokens += u128::from(reply.usage.request_tokens.unwrap_or_default());
        t.response_tokens += u128::from(reply.usage.response_tokens.unwrap_or_default());
        self.stopped = sent.kind == crate::context_gateway::TurnKind::Conversation
            && result.calls.is_empty()
            && !result.text.blank
            && matches!(
                result.finish_reason,
                Some(serdes_ai::core::messages::FinishReason::Stop)
            );
        self.answer_hash = result.text.hash;
        self.phase = Phase::Assistant;
        Ok(())
    }
    pub fn interruption(&self) -> Outcome {
        let reason = if let Some(sent) = &self.sent {
            Some(Interruption::SendIntent(sent.identity.clone()))
        } else if !self.pending.is_empty() {
            Some(Interruption::ToolStart(
                self.pending.iter().map(|c| c.id.clone()).collect(),
            ))
        } else {
            None
        };
        Outcome::Interrupted { reason }
    }
    pub fn end(&self, outcome: Outcome) -> Result<TurnEnd> {
        let valid = match &outcome {
            Outcome::Completed { summary } => {
                matches!(self.phase, Phase::Final)
                    && self.answer_hash == <[u8; 32]>::from(Sha256::digest(summary))
            }
            Outcome::Failed { .. } => true,
            Outcome::Interrupted { .. } => outcome == self.interruption(),
        };
        if !valid {
            return Err(StoreError::Transition);
        }
        Ok(TurnEnd {
            start: self.request.start,
            outcome,
            totals: self.totals.clone(),
            calls: self.calls.clone(),
        })
    }
    pub fn advance(&self, previous: &Head, pos: Offset, completed: bool) -> Result<Head> {
        let mut head = previous.clone();
        head.context = self.context.clone();
        head.seed_tip = None;
        head.active_tip = Some(pos);
        if completed {
            head.latest_completed = Some(pos);
            head.calls = self.calls.clone();
        }
        head.next_branch_seq = add(head.next_branch_seq, 1)?;
        head.turn_count = add(head.turn_count, 1)?;
        head.totals.accumulate(&self.totals)?;
        if let Some(policy) = &self.policy {
            head.policy = policy.clone();
        }
        head.last_attempt = Some(LastAttempt {
            turn: self.request.turn,
            attempt: self.request.attempt,
            parent: self.parent,
            prompt_hash: Sha256::digest(&self.request.prompt).into(),
        });
        Ok(head)
    }
}
fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or(StoreError::Limit)
}
impl Totals {
    fn accumulate(&mut self, other: &Self) -> Result<()> {
        self.rounds = self
            .rounds
            .checked_add(other.rounds)
            .ok_or(StoreError::Limit)?;
        self.tool_entries = self
            .tool_entries
            .checked_add(other.tool_entries)
            .ok_or(StoreError::Limit)?;
        self.assistant_bytes = self
            .assistant_bytes
            .checked_add(other.assistant_bytes)
            .ok_or(StoreError::Limit)?;
        self.argument_bytes = self
            .argument_bytes
            .checked_add(other.argument_bytes)
            .ok_or(StoreError::Limit)?;
        self.result_bytes = self
            .result_bytes
            .checked_add(other.result_bytes)
            .ok_or(StoreError::Limit)?;
        self.request_bytes = add(self.request_bytes, other.request_bytes)?;
        self.reply_bytes = add(self.reply_bytes, other.reply_bytes)?;
        self.request_tokens = self
            .request_tokens
            .checked_add(other.request_tokens)
            .ok_or(StoreError::Limit)?;
        self.response_tokens = self
            .response_tokens
            .checked_add(other.response_tokens)
            .ok_or(StoreError::Limit)?;
        Ok(())
    }
}
