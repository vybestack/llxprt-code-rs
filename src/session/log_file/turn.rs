use super::{
    records::*,
    reduce::Turn,
    store::{Batch, Result},
    LogFile, Request, Store, StoreError,
};
use crate::{
    context_gateway::ExecutionIntent,
    session::conversation::{assistant_request_in, tool_return_request, LlmResult, Project},
    session::ToolCallRecord,
};
use sha2::{Digest, Sha256};

/// Only a successful live send boundary can construct a permit.
#[must_use]
pub struct SendPermit(SendIntent);
impl SendPermit {
    pub fn intent(&self) -> &SendIntent {
        &self.0
    }
    pub fn consume(self) -> SendIntent {
        self.0
    }
}

impl Store {
    pub(super) fn commit_turn(
        &mut self,
        turn: Turn,
        batch: Batch,
        skip: usize,
        sync: bool,
    ) -> Result<()> {
        self.commit_after(turn, |_| Ok(()), batch, skip, sync)
    }
    fn commit_after(
        &mut self,
        mut turn: Turn,
        lead: impl FnOnce(&mut LogFile) -> Result<()>,
        batch: Batch,
        skip: usize,
        sync: bool,
    ) -> Result<()> {
        batch.check_budget(turn.request.start)?;
        for frame in &batch.frames[skip..] {
            turn.apply(frame)?;
        }
        // Refuse counter overflow before releasing any effect, not at close.
        turn.advance(&self.head, turn.tip, false)?.encode()?;
        self.write_after(lead, batch, sync)?;
        self.active = Some(turn);
        Ok(())
    }
    pub fn send_intent(&mut self, r: &Request, mut intent: SendIntent) -> Result<SendPermit> {
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        intent.nudge_ids = turn.nudges.pending.clone();
        intent.retry = turn
            .retry
            .as_ref()
            .map_or(0, |old| old.retry.saturating_add(1));
        let epoch = turn.context.epochs.records().last().map_or(0, |e| e.epoch);
        intent.prefix = Some(self.history(r)?.prefix(epoch)?);
        batch.push(&intent)?;
        self.commit_turn(turn.clone(), batch, 0, true)?;
        Ok(SendPermit(intent))
    }
    pub fn admit_reply(
        &mut self,
        r: &Request,
        identity: &str,
        result: &mut LlmResult,
        executions: Vec<ExecutionIntent>,
    ) -> Result<()> {
        let input_tokens = result.usage.request_tokens;
        self.admit_measured_reply(r, identity, result, executions, input_tokens)
    }
    pub fn admit_measured_reply(
        &mut self,
        r: &Request,
        identity: &str,
        result: &mut LlmResult,
        executions: Vec<ExecutionIntent>,
        input_tokens: Option<u64>,
    ) -> Result<()> {
        let empty = serdes_ai::core::messages::ModelResponse::new();
        self.admit_projected_reply(
            r,
            identity,
            result,
            executions,
            input_tokens,
            (
                &|result, text| assistant_request_in(empty.clone(), result, text),
                None,
            ),
        )
    }
    /// Builds the message twice, once to check and measure it and once to write it, so
    /// neither it nor its record is held while the reply record is. Both builds must be
    /// identical, timestamp included. Each one borrows the text of `result`, which has it
    /// back when this returns.
    pub(crate) fn admit_projected_reply(
        &mut self,
        r: &Request,
        identity: &str,
        result: &mut LlmResult,
        executions: Vec<ExecutionIntent>,
        input_tokens: Option<u64>,
        projection: (Project<'_>, Option<crate::session::buckets::ServingBucket>),
    ) -> Result<()> {
        let mut turn = self.current(r)?.clone();
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        let (project, codex_bucket) = projection;
        let response_len = json_len(result, <Reply>::KIND, <Reply>::LIMIT)?;
        let reply = Reply {
            codex_bucket,
            input_tokens,
            identity: identity.into(),
            response: JsonText(&*result),
            usage: result.usage.clone(),
            executions,
        };
        // Nothing is appended until the whole group has passed.
        let parent = turn.tip;
        let reply_at = super::Offset::new(batch.next)?;
        turn.admit(&reply, response_len, reply_at)?;
        let reply_len = json_len(&reply, <Reply>::KIND, <Reply>::LIMIT)?;
        batch.reserve(reply_len)?;
        let reply = reply.with_response(());
        let message_at = super::Offset::new(batch.next)?;
        let message_len = result.with_request(project, |message| -> Result<usize> {
            turn.admit_message(message, message_at)?;
            Ok(message.encoded_len()?)
        })?;
        batch.reserve(message_len)?;
        for call in &reply.executions {
            batch.push(&ToolStart::from(call))?;
        }
        // No effect can escape a final reply. Share its sync with TurnEnd and Head.
        let sync = !reply.executions.is_empty();
        let lead = |log: &mut LogFile| {
            let reply = reply.with_response(JsonText(&*result));
            let body = encode_measured(&reply, <Reply>::KIND, reply_len)?;
            log.append(Some(parent), <Reply>::KIND, body)
                .map_err(StoreError::AppendDurabilityUnknown)?;
            let body = result.with_request(project, Message::encode)?;
            if body.len() != message_len {
                return Err(StoreError::Invalid("message changed while it was saved"));
            }
            log.append(Some(reply_at), Message::KIND, body)
                .map_err(StoreError::AppendDurabilityUnknown)?;
            Ok(())
        };
        self.commit_after(turn, lead, batch, 0, sync)
    }
    /// Supply only the sanitized output admitted by ingress, never raw tool bytes.
    pub fn complete_tool(&mut self, r: &Request, call: &ToolCallRecord) -> Result<()> {
        self.complete_admitted_tool(r, call, None).map(drop)
    }
    pub(crate) fn complete_admitted_tool(
        &mut self,
        r: &Request,
        call: &ToolCallRecord,
        admission: Option<Admission>,
    ) -> Result<Message> {
        let turn = self.current(r)?;
        let next = turn.pending.front().ok_or(StoreError::Transition)?;
        if next.id != call.id
            || next.name != call.name
            || next.argument_digest != <[u8; 32]>::from(Sha256::digest(&call.args))
        {
            return Err(StoreError::Invalid("tool identity"));
        }
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        let result = ToolResult {
            admission,
            id: call.id.clone(),
            ok: call.ok,
            refused: call.refused,
            compact: (call.result != call.result_live).then(|| call.result.clone()),
        };
        batch.push(&result)?;
        let message = tool_return_request(&call.name, &call.id, call.ok, &call.result_live);
        batch.push(&message)?;
        self.commit_turn(turn.clone(), batch, 0, true)?;
        Ok(message)
    }
    pub fn finalize(
        &mut self,
        r: &Request,
        summary: &str,
        telemetry: Option<Telemetry>,
    ) -> Result<()> {
        self.close(
            r,
            Outcome::Completed {
                summary: summary.into(),
            },
            telemetry,
        )
    }
    pub fn fail(&mut self, r: &Request, error: &str, telemetry: Option<Telemetry>) -> Result<()> {
        self.close(
            r,
            Outcome::Failed {
                error: error.into(),
            },
            telemetry,
        )
    }
    fn close(&mut self, r: &Request, outcome: Outcome, telemetry: Option<Telemetry>) -> Result<()> {
        if self.active.is_none() {
            self.idle()?;
            if !r.replay && self.file_salt()? == r.file_salt {
                if let Some(end) = self.last_end()?.filter(|end| end.start == r.start) {
                    return if end.outcome == outcome {
                        Ok(())
                    } else {
                        Err(StoreError::Invalid("conflicting terminal operation"))
                    };
                }
            }
            return Err(StoreError::Stale);
        }
        let turn = self.current(r)?;
        let end = turn.end(outcome)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        if let Some(value) = telemetry {
            if value.0.get("stream_retry").is_some() || value.0.get("rejected_send").is_some() {
                return Err(StoreError::Invalid("reserved telemetry tag"));
            }
            batch.push(&value)?;
        }
        let pos = batch.push(&end)?;
        let head = turn.advance(
            &self.head,
            pos,
            matches!(end.outcome, Outcome::Completed { .. }),
        )?;
        batch.push(&head)?;
        self.write(batch, true)?;
        self.head = head;
        self.pinned = Default::default();
        self.active = None;
        Ok(())
    }
}

impl Store {
    /// Host instructions (forced summary or corrective reissue) are new neutral
    /// messages, not edits to the input of an earlier send.
    pub(crate) fn follow_up(&mut self, r: &Request, message: &Message) -> Result<()> {
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(message)?;
        self.commit_turn(turn.clone(), batch, 0, false)
    }
}
