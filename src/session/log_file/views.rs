//! Read one attempt at a time. A branch occupies a contiguous range, except
//! that the initial publication Head inside a seed is not a logical predecessor.
use super::{
    format::OVERHEAD, records::*, store::Result, Offset, Record, RecordKind, Request, Store,
    StoreError,
};
use crate::{
    context_gateway::{ExecutionIntent, Status, TurnKind},
    session::conversation::LlmResult,
    session::{RoundRecord, StreamRetryRecord, ToolCallRecord},
};
use std::collections::VecDeque;

const MAX_ARGS_BYTES: usize = 8192;

/// Conversation replies after the seed. A no-tool reply is the agent's current
/// answer, not another completed tool round.
pub struct Recovery {
    pub rounds: Vec<RoundRecord>,
    pub replies: Vec<Vec<u8>>,
}

/// Diagnostics need the admitted execution IDs, never response or result bodies.
pub struct ProviderTurn {
    #[cfg(test)]
    pub intent: SendIntent,
    pub identity: String,
    pub branch: String,
    pub kind: TurnKind,
    pub status: Status,
    pub executions: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct InFlight {
    pub tool: String,
    pub id: String,
    pub turn: u32,
    /// One-based round and zero-based position within the original call batch.
    pub round: usize,
    pub position: usize,
    pub args: String,
}

/// The log contains no signal or wall-clock start time. A batch may leave
/// several possibly executed calls, even if only the first ran.
#[derive(serde::Serialize)]
pub struct Cancellation {
    pub reason: Option<Interruption>,
    pub send: Option<String>,
    pub tools: Vec<InFlight>,
}

impl Store {
    /// The open turn, or the last interrupted attempt after a restart. This
    /// handle permits inspection only; it does not reopen a closed turn.
    pub fn current_request(&self) -> Result<Option<Request>> {
        if let Some(turn) = self.active.as_ref().or(self.admitted.as_ref()) {
            return Ok(Some(turn.request.clone()));
        }
        let Some(end) = self.last_end()? else {
            return Ok(None);
        };
        if !matches!(end.outcome, Outcome::Interrupted { .. }) {
            return Ok(None);
        }
        let start = self.read_start(&self.log.read_at(end.start)?)?;
        Ok(Some(Request {
            branch_id: start.branch,
            turn: start.turn,
            attempt: start.attempt,
            prompt: start.prompt,
            start: end.start,
            replay: false,
            retry: start.retry,
            round_count: end.totals.rounds,
            summary: String::new(),
            end: None,
            file_salt: self.file_salt()?,
        }))
    }

    pub fn rounds(&self, r: &Request) -> Result<Vec<RoundRecord>> {
        if r.file_salt != self.file_salt()? {
            return Err(StoreError::Stale);
        }
        let view = self.project(r.start, false)?;
        if view.start.branch != r.branch_id {
            return Err(StoreError::Stale);
        }
        Ok(view.rounds)
    }

    /// Explicit labels may scan candidate starts. Bulk readers use `rounds`
    /// with a known start instead of resolving the label for every ordinal.
    pub fn read_round(&self, branch: &str, ordinal: usize) -> Result<RoundRecord> {
        let (start, _) = self.branch_bounds(branch)?;
        self.project_mode(start, false, Some(ordinal))?
            .rounds
            .into_iter()
            .next()
            .ok_or(StoreError::Invalid("unknown round"))
    }

    pub fn recovery(&self, r: &Request) -> Result<Recovery> {
        let current = self.current_request()?.ok_or(StoreError::Transition)?;
        if current.file_salt != r.file_salt
            || current.start != r.start
            || current.branch_id != r.branch_id
        {
            return Err(StoreError::Stale);
        }
        let view = self.project(r.start, true)?;
        if view.pending_send().is_some() {
            return Err(StoreError::Invalid("indeterminate provider send"));
        }
        let mut rounds = Vec::new();
        let mut replies = Vec::new();
        for (index, bytes) in view.replies {
            let round = &view.rounds[index];
            if !round.calls.is_empty() {
                rounds.push(round.clone());
            }
            replies.push(bytes);
        }
        Ok(Recovery { rounds, replies })
    }

    pub fn in_flight(&self) -> Result<Option<Cancellation>> {
        self.in_flight_with_secrets(&[])
    }

    /// Borrow the caller's redactions for this display only. Never persist credentials.
    pub fn in_flight_with_secrets(&self, secrets: &[String]) -> Result<Option<Cancellation>> {
        let Some(start) = self.latest_start()? else {
            return Ok(None);
        };
        Ok(self.project(start, false)?.cancellation(secrets))
    }

    /// Only SendIntent records in this generation have a recoverable status.
    /// A seed points at earlier rounds, not at the predecessor's provider ledger.
    pub fn inspect(&self) -> Result<Vec<ProviderTurn>> {
        let mut turns = vec![];
        for start in self.selected_starts()? {
            turns.extend(self.project(start, false)?.providers);
        }
        Ok(turns)
    }

    pub(super) fn latest_start(&self) -> Result<Option<Offset>> {
        if let Some(turn) = self.active.as_ref().or(self.admitted.as_ref()) {
            return Ok(Some(turn.request.start));
        }
        Ok(self.last_end()?.map(|end| end.start))
    }

    /// Follow parents from the latest attempt (including a crash suffix), not
    /// the last successful model history, which would hide interruption evidence.
    pub(super) fn selected_starts(&self) -> Result<Vec<Offset>> {
        let mut next = self.latest_start()?;
        let mut starts = vec![];
        while let Some(pos) = next {
            starts.push(pos);
            let start = self.read_start(&self.log.read_at(pos)?)?;
            next = start
                .parent
                .map(|parent| self.parent_start(parent))
                .transpose()?;
        }
        starts.reverse();
        Ok(starts)
    }

    pub(super) fn parent_start(&self, pos: Offset) -> Result<Offset> {
        let end = TurnEnd::decode(&self.log.read_at(pos)?)?;
        if end.start >= pos || !matches!(end.outcome, Outcome::Completed { .. }) {
            return Err(StoreError::Corrupt);
        }
        Ok(end.start)
    }

    pub(super) fn project(&self, start: Offset, recover: bool) -> Result<Projection> {
        self.project_mode(start, recover, None)
    }

    pub(super) fn project_mode(
        &self,
        start: Offset,
        recover: bool,
        ordinal: Option<usize>,
    ) -> Result<Projection> {
        let frame = self.log.read_at(start)?;
        let seed = frame.kind == RecordKind::Seed;
        let mut view = if seed {
            let carry = super::rollover::Seed::decode(&frame)?;
            let older = self
                .ancestor(self.log.generation - 1, &carry)?
                .project_mode(carry.origin, false, ordinal)?;
            if older.start.branch != carry.start.branch {
                return Err(StoreError::Corrupt);
            }
            let mut view = Projection::new(self.validate_start(&frame, carry.start)?, ordinal);
            view.nudges = older.nudges;
            view.rounds = older.rounds;
            view.round_count = older.round_count;
            view.tool_entries = older.tool_entries;
            view.retries = older.retries;
            view
        } else {
            Projection::new(self.read_start(&frame)?, ordinal)
        };
        let mut tip = start;
        let mut next = start.get() + (OVERHEAD + frame.body.len()) as u64;
        drop(frame);
        while next < self.log.end {
            let frame = self.log.read_at(Offset::new(next)?)?;
            if frame.back != Some(tip) {
                return Err(StoreError::Corrupt);
            }
            next += (OVERHEAD + frame.body.len()) as u64;
            match frame.kind {
                RecordKind::Head if seed => {
                    if Head::decode(&frame)?.seed_tip != Some(tip) {
                        return Err(StoreError::Corrupt);
                    }
                    continue;
                }
                RecordKind::TurnEnd => {
                    view.finish(start, TurnEnd::decode(&frame)?)?;
                    view.after_end = Some(next);
                    return Ok(view);
                }
                _ => view.event(&frame, recover)?,
            }
            tip = frame.offset;
        }
        if let Some(end) = &self.preview {
            view.finish(start, end.clone())?;
        } else if self
            .active
            .as_ref()
            .or(self.admitted.as_ref())
            .is_none_or(|t| t.request.start != start || t.tip != tip)
        {
            return Err(StoreError::Corrupt);
        }
        Ok(view)
    }
}

pub(super) struct Projection {
    pub nudges: Vec<super::nudge::Delivery>,
    pub start: TurnStart,
    pub rounds: Vec<RoundRecord>,
    pub outcome: Option<Outcome>,
    pub after_end: Option<u64>,
    pub retries: Vec<StreamRetryRecord>,
    pub telemetry: Option<Telemetry>,
    providers: Vec<ProviderTurn>,
    replies: Vec<(usize, Vec<u8>)>,
    planned: VecDeque<ExecutionIntent>,
    pending: VecDeque<ExecutionIntent>,
    result: Option<ToolResult>,
    after_tool: bool,
    selected_round: Option<usize>,
    pub(super) round_count: usize,
    pub(super) round_tool_entries: usize,
    tool_entries: usize,
}

impl Projection {
    pub(super) fn new(start: TurnStart, selected_round: Option<usize>) -> Self {
        Self {
            nudges: Vec::new(),
            start,
            rounds: vec![],
            outcome: None,
            after_end: None,
            retries: vec![],
            telemetry: None,
            providers: vec![],
            replies: vec![],
            planned: VecDeque::new(),
            pending: VecDeque::new(),
            result: None,
            after_tool: false,
            selected_round,
            round_count: 0,
            round_tool_entries: 0,
            tool_entries: 0,
        }
    }
    fn event(&mut self, frame: &Record, recover: bool) -> Result<()> {
        // project has checked that this frame links directly to the ToolResult.
        if let Some(result) = self.result.take() {
            let live = result
                .live_text(Message::decode(frame)?)
                .ok_or(StoreError::Corrupt)?;
            self.after_tool = true;
            return self.complete(result, live);
        }
        match frame.kind {
            RecordKind::Nudge => self.nudges.push(super::nudge::Delivery::from_record(
                super::nudge::RecordV1::decode(frame)?,
            )),
            RecordKind::SendIntent => {
                self.after_tool = false;
                let send = SendIntent::decode(frame)?;
                super::nudge::Delivery::link(&mut self.nudges, &send)?;
                if send.branch != self.start.branch
                    || self.pending_send().is_some()
                    || !self.planned.is_empty()
                    || !self.pending.is_empty()
                {
                    return Err(StoreError::Corrupt);
                }
                if self.selected_round.is_some() {
                    self.providers.clear();
                    self.retries.clear();
                }
                self.providers.push(ProviderTurn {
                    #[cfg(test)]
                    intent: send.clone(),
                    identity: send.identity,
                    branch: send.branch,
                    kind: send.kind,
                    status: Status::Intent,
                    executions: vec![],
                });
            }
            RecordKind::Reply => self.admit(Reply::decode(frame)?, recover)?,
            RecordKind::ToolStart => {
                let call = self.planned.pop_front().ok_or(StoreError::Corrupt)?;
                if ToolStart::decode(frame)? != ToolStart::from(&call) {
                    return Err(StoreError::Corrupt);
                }
                self.pending.push_back(call);
            }
            RecordKind::ToolResult => self.result = Some(ToolResult::decode(frame)?),
            RecordKind::Message if self.after_tool => {
                if let [serdes_ai::core::ModelRequestPart::ModelResponse(response)] =
                    Message::decode(frame)?.parts.as_slice()
                {
                    let [serdes_ai::core::ModelResponsePart::Text(text)] =
                        response.parts.as_slice()
                    else {
                        return Err(StoreError::Corrupt);
                    };
                    self.push_round(RoundRecord {
                        thinking: String::new(),
                        assistant: text.content.clone(),
                        continuation: None,
                        calls: vec![],
                    });
                    self.after_tool = false;
                }
            }
            RecordKind::Telemetry => {
                self.observe_telemetry(frame)?;
            }
            RecordKind::Message | RecordKind::Policy => (),
            _ => return Err(StoreError::Corrupt),
        }
        Ok(())
    }
    fn observe_telemetry(&mut self, frame: &Record) -> Result<()> {
        let mut telemetry = Telemetry::decode(frame)?;
        if let Some(value) = telemetry.0.get("rejected_send") {
            let send = self.intent()?;
            if value.as_str() != Some(&send.identity) {
                return Err(StoreError::Corrupt);
            }
            send.status = Status::Rejected;
        } else if let Some(value) = telemetry.0.get_mut("stream_retry") {
            self.intent()?.status = Status::Rejected;
            self.retries
                .push(serde_json::from_value(value.take()).map_err(|_| StoreError::Corrupt)?);
        } else {
            self.telemetry = Some(telemetry);
        }
        Ok(())
    }
    fn intent(&mut self) -> Result<&mut ProviderTurn> {
        self.providers
            .last_mut()
            .filter(|p| p.status == Status::Intent)
            .ok_or(StoreError::Corrupt)
    }
    fn admit(&mut self, reply: Reply, recover: bool) -> Result<()> {
        for item in &mut self.nudges {
            if item.intent.as_ref() == Some(&reply.identity) {
                item.status = super::nudge::Status::Sent;
            }
        }
        let send = self.intent()?;
        if send.identity != reply.identity {
            return Err(StoreError::Corrupt);
        }
        let result: LlmResult =
            serde_json::from_str(&reply.response).map_err(|_| StoreError::Corrupt)?;
        send.status = Status::Admitted;
        send.executions = reply.executions.iter().map(|c| c.id.clone()).collect();
        if !result.has_round_content() {
            return Ok(());
        }
        if recover && send.kind == TurnKind::Conversation {
            self.replies
                .push((self.rounds.len(), reply.response.into_bytes()));
        }
        self.planned = reply.executions.into();
        self.push_round(RoundRecord {
            thinking: result.thinking,
            continuation: result.continuation,
            assistant: result.text,
            calls: vec![],
        });
        Ok(())
    }
    fn push_round(&mut self, round: RoundRecord) {
        let ordinal = self.round_count;
        self.round_count += 1;
        self.round_tool_entries = 0;
        if self.selected_round.is_none() || self.selected_round == Some(ordinal) {
            self.rounds.push(round);
        }
    }
    fn complete(&mut self, result: ToolResult, live: String) -> Result<()> {
        let call = self.pending.pop_front().ok_or(StoreError::Corrupt)?;
        if call.id != result.id || !self.planned.is_empty() || result.ok && result.refused {
            return Err(StoreError::Corrupt);
        }
        self.tool_entries += 1;
        self.round_tool_entries += 1;
        if self
            .selected_round
            .is_none_or(|i| Some(i) == self.round_count.checked_sub(1))
        {
            let round = self.rounds.last_mut().ok_or(StoreError::Corrupt)?;
            round.calls.push(ToolCallRecord {
                id: call.id,
                name: call.tool,
                args: call.args,
                ok: result.ok,
                refused: result.refused,
                result: result.compact.unwrap_or(live),
                result_live: String::new(),
            });
        }
        Ok(())
    }
    fn finish(&mut self, start: Offset, end: TurnEnd) -> Result<()> {
        if end.start != start
            || end.totals.rounds != self.round_count
            || end.totals.tool_entries != self.tool_entries
        {
            return Err(StoreError::Corrupt);
        }
        if let Some(send) = self
            .providers
            .last_mut()
            .filter(|p| p.status == Status::Intent)
        {
            send.status = Status::Indeterminate;
        }
        self.outcome = Some(end.outcome);
        Ok(())
    }
    fn pending_send(&self) -> Option<&str> {
        self.providers
            .last()
            .filter(|p| matches!(p.status, Status::Intent | Status::Indeterminate))
            .map(|p| p.identity.as_str())
    }
    pub fn cancellation(&self, secrets: &[String]) -> Option<Cancellation> {
        let send = self.pending_send().map(String::from);
        let reason = match &self.outcome {
            Some(Outcome::Interrupted { reason }) => reason.clone(),
            _ if self.pending.is_empty() && send.is_none() => return None,
            _ => None,
        };
        let completed = self.round_tool_entries;
        let tools = self
            .pending
            .iter()
            .enumerate()
            .map(|(index, c)| InFlight {
                tool: c.tool.clone(),
                id: c.id.clone(),
                turn: self.start.turn,
                round: self.round_count,
                position: completed + index,
                args: crate::redact::truncate_utf8(
                    crate::redact::scrub_secrets(&c.args, secrets),
                    MAX_ARGS_BYTES,
                ),
            })
            .collect();
        Some(Cancellation {
            reason,
            send,
            tools,
        })
    }
}
