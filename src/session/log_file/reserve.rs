use super::{
    format::{RecordHeader, OVERHEAD},
    records::*,
    store::{Batch, Result},
    Offset, Record, RecordKind, Request, Store, StoreError,
};
use crate::{
    limits::prompt_digest,
    session::{conversation::user_request, HistoryTurn, MAX_PROMPT_BYTES},
};
use sha2::{Digest, Sha256};
use std::path::Path;

struct Completed {
    offset: Offset,
    end: TurnEnd,
    start: TurnStart,
}

impl Store {
    pub fn start_request(
        &mut self,
        turn: Option<u32>,
        branch: Option<&str>,
        prompt: &str,
        cwd: &Path,
    ) -> Result<Request> {
        self.prepare_workspace(cwd)?;
        if prompt.len() > MAX_PROMPT_BYTES {
            return Err(StoreError::Invalid("prompt exceeds session byte limit"));
        }
        let tip = match branch {
            Some(label) => Some(self.branch_end(label)?),
            None => self.head.latest_completed,
        };
        // Head already authenticates the last attempt and its parent. A different
        // prompt at that same tip abandons it; do not fetch its summary or prompt.
        let replaced = self.head.last_attempt.as_ref().filter(|a| {
            branch.is_none()
                && self.head.active_tip == tip
                && tip.is_some()
                && turn == Some(a.turn)
                && a.prompt_hash != <[u8; 32]>::from(Sha256::digest(prompt))
        });
        let mut selected = if replaced.is_some() {
            None
        } else {
            tip.map(|pos| self.completed(pos)).transpose()?
        };
        let next = match &selected {
            Some(c) => c.start.turn.checked_add(1).ok_or(StoreError::Limit)?,
            None => replaced.map_or(self.head.first_turn, |a| a.turn),
        };
        let target = turn.unwrap_or(next);
        if target < self.head.first_turn || target > next {
            return Err(StoreError::Invalid("turn gap beyond the selected lineage"));
        }
        let mut parent = replaced.map_or(tip, |a| a.parent);
        let mut previous = 0;
        while let Some(c) = selected {
            if c.start.turn < target {
                break;
            }
            parent = c.start.parent;
            if c.start.turn == target {
                if c.start.prompt == prompt {
                    return self.replay(c);
                }
                previous = c.start.attempt;
                break;
            }
            selected = parent.map(|pos| self.completed(pos)).transpose()?;
        }
        if let Some(request) = self.resume_answer(parent, target, prompt)? {
            return Ok(request);
        }
        let last = self
            .head
            .last_attempt
            .as_ref()
            .filter(|a| a.turn == target && a.parent == parent);
        let retry = self.head.active_tip != self.head.latest_completed
            && last.is_some_and(|a| a.prompt_hash == <[u8; 32]>::from(Sha256::digest(prompt)));
        let attempt = previous
            .max(last.map_or(0, |a| a.attempt))
            .checked_add(1)
            .ok_or(StoreError::Limit)?;
        let start = TurnStart {
            retry,
            turn: target,
            attempt,
            branch: format!("b{}", self.head.next_branch_seq),
            prompt: prompt.into(),
            prompt_digest: prompt_digest(prompt),
            workspace: self.head.workspace.clone(),
            settings_digest: self.settings_digest,
            parent,
        };
        self.reserve_turn(start)
    }

    fn prepare_workspace(&mut self, cwd: &Path) -> Result<()> {
        let workspace = Workspace::resolve(cwd)?;
        let unbound = self.head.workspace.cwd.is_empty() && self.log.end == Offset::FIRST.get();
        if !unbound && workspace != self.head.workspace {
            return Err(StoreError::Invalid(
                "session is pinned to another workspace identity",
            ));
        }
        self.idle()?;
        self.pinned = Default::default();
        self.check_evidence_tip()?;
        if unbound {
            self.head.workspace = workspace;
        }
        Ok(())
    }

    fn resume_answer(
        &mut self,
        parent: Option<Offset>,
        target: u32,
        prompt: &str,
    ) -> Result<Option<Request>> {
        if let Some(admitted) = self.admitted.take() {
            if admitted.parent == parent
                && admitted.request.turn == target
                && admitted.request.prompt == prompt
            {
                let request = admitted.request.clone();
                self.active = Some(admitted);
                return Ok(Some(request));
            }
            self.close_recovered(admitted, None)?;
        }
        Ok(None)
    }

    fn reserve_turn(&mut self, start: TurnStart) -> Result<Request> {
        let mut batch = Batch::new(&self.log, start.parent);
        batch.push(&start)?;
        if start.parent.is_none() {
            if let Some(system) = &self.system_message {
                batch.push(system)?;
            }
        }
        batch.push(&user_request(&start.prompt))?;
        if let Some(policy) = &self.pending_policy {
            batch.push(&super::policy::Delta::Binding(policy.clone()))?;
        }
        if let Some(floor) = self.pending_floor.take() {
            batch.push(&super::policy::Delta::Floor(floor))?;
        }
        let active = self.begin(&batch.frames[0])?;
        let request = active.request.clone();
        self.commit_turn(active, batch, 1, false)?;
        self.pending_policy = None;
        Ok(request)
    }

    fn completed(&self, pos: Offset) -> Result<Completed> {
        let end = TurnEnd::decode(&self.log.read_at(pos)?)?;
        if !matches!(end.outcome, Outcome::Completed { .. }) {
            return Err(StoreError::Invalid("branch did not complete"));
        }
        if end.start >= pos {
            return Err(StoreError::Corrupt);
        }
        let frame = self.log.read_at(end.start)?;
        let start = self.read_start(&frame)?;
        Ok(Completed {
            offset: pos,
            end,
            start,
        })
    }
    pub(super) fn read_start(&self, frame: &Record) -> Result<TurnStart> {
        let start = if frame.kind == RecordKind::Seed {
            super::rollover::Seed::decode(frame)?.start
        } else {
            TurnStart::decode(frame)?
        };
        self.validate_start(frame, start)
    }
    pub(super) fn validate_start(&self, frame: &Record, start: TurnStart) -> Result<TurnStart> {
        if start.parent != frame.back
            || start.turn < self.head.first_turn
            || start.attempt == 0
            || start.prompt.len() > MAX_PROMPT_BYTES
            || start.prompt_digest != prompt_digest(&start.prompt)
            || start.workspace != self.head.workspace
        {
            return Err(StoreError::Corrupt);
        }
        Ok(start)
    }
    fn replay(&self, c: Completed) -> Result<Request> {
        let Outcome::Completed { summary } = c.end.outcome else {
            return Err(StoreError::Corrupt);
        };
        Ok(Request {
            branch_id: c.start.branch,
            turn: c.start.turn,
            attempt: c.start.attempt,
            replay: true,
            retry: false,
            round_count: c.end.totals.rounds,
            summary,
            prompt: c.start.prompt,
            start: c.end.start,
            end: Some(c.offset),
            file_salt: self.file_salt()?,
        })
    }
    fn branch_end(&self, label: &str) -> Result<Offset> {
        let (start, end) = self.branch_bounds(label)?;
        let end = end.ok_or(StoreError::Invalid("branch did not complete"))?;
        // Explicit selection must authenticate the requested turn before a new
        // reservation can append. Never read the payloads of sibling turns.
        let mut pos = end;
        while pos != start {
            let back = self.log.read_at(pos)?.back.ok_or(StoreError::Corrupt)?;
            if back < start || back >= pos {
                return Err(StoreError::Corrupt);
            }
            pos = back;
        }
        Ok(end)
    }
    pub(crate) fn project_request(
        &self,
        branch: Option<&str>,
        prompt: &str,
    ) -> Result<(Request, Vec<HistoryTurn>)> {
        let parent = match branch {
            Some(label) => Some(self.branch_end(label)?),
            None => self.head.latest_completed,
        };
        let salt = self.file_salt()?;
        let mut request = match parent {
            Some(pos) => {
                let c = self.completed(pos)?;
                Request {
                    branch_id: format!("b{}", self.head.next_branch_seq),
                    turn: c.start.turn.checked_add(1).ok_or(StoreError::Limit)?,
                    attempt: 1,
                    replay: false,
                    retry: false,
                    round_count: 0,
                    summary: String::new(),
                    prompt: prompt.into(),
                    start: c.end.start,
                    end: Some(c.offset),
                    file_salt: salt,
                }
            }
            None => {
                let mut request = Request::draft(prompt);
                request.file_salt = salt;
                request
            }
        };
        if let Some(latest) = self.head.latest_completed {
            let child = self.completed(latest)?;
            if child.start.parent == parent && child.start.prompt == prompt {
                request.replay = true;
            }
        }
        let history = self.prior_turns_from(parent, salt)?;
        Ok((request, history))
    }

    // Only explicit selection scans physical headers. Authenticate candidate starts
    // and the selected end, never decode unrelated reply or message bodies.
    pub(super) fn branch_bounds(&self, label: &str) -> Result<(Offset, Option<Offset>)> {
        let mut pos = Offset::FIRST.get();
        let mut selected = None;
        while pos < self.log.end {
            let header = RecordHeader::decode(self.log.read_metadata(pos)?)?;
            let offset = Offset::new(pos)?;
            if matches!(header.kind, RecordKind::TurnStart | RecordKind::Seed) {
                if selected.is_some() {
                    return Err(StoreError::Corrupt);
                }
                if self.read_start(&self.log.read_at(offset)?)?.branch == label {
                    selected = Some(offset);
                }
            } else if let (RecordKind::TurnEnd, Some(start)) = (header.kind, selected) {
                let frame = self.log.read_at(offset)?;
                if TurnEnd::decode(&frame)?.start != start {
                    return Err(StoreError::Corrupt);
                }
                return Ok((start, Some(offset)));
            }
            pos += (OVERHEAD + header.body_len()) as u64;
        }
        selected
            .map(|start| (start, None))
            .ok_or(StoreError::Invalid("unknown branch"))
    }
}

impl Store {
    /// Follow only completed parent links. No branch catalogue or round reads.
    pub(crate) fn prior_turns(&self, r: &Request) -> Result<Vec<HistoryTurn>> {
        if r.replay {
            return Ok(Vec::new());
        }
        self.prior_turns_from(self.current(r)?.parent, r.file_salt)
    }

    fn prior_turns_from(
        &self,
        mut parent: Option<Offset>,
        file_salt: [u8; 16],
    ) -> Result<Vec<HistoryTurn>> {
        let mut turns = Vec::new();
        while let Some(pos) = parent {
            let c = self.completed(pos)?;
            parent = c.start.parent;
            let Outcome::Completed { summary } = c.end.outcome else {
                return Err(StoreError::Corrupt);
            };
            let t = c.end.totals;
            turns.push(HistoryTurn {
                turn: c.start.turn,
                attempt: c.start.attempt,
                branch_id: c.start.branch,
                prompt_len: c.start.prompt.len(),
                summary_len: summary.len(),
                round_count: t.rounds,
                assistant_bytes: t.assistant_bytes,
                argument_bytes: t.argument_bytes,
                result_bytes: t.result_bytes,
                file_salt,
                start: c.end.start,
                end: pos,
            });
        }
        turns.reverse();
        Ok(turns)
    }

    pub(crate) fn prior_prompt(&self, turn: &HistoryTurn) -> Result<String> {
        if self.file_salt()? != turn.file_salt {
            return Err(StoreError::Stale);
        }
        let start = self.read_start(&self.log.read_at(turn.start)?)?;
        if start.turn != turn.turn
            || start.attempt != turn.attempt
            || start.branch != turn.branch_id
            || start.prompt.len() != turn.prompt_len
        {
            return Err(StoreError::Corrupt);
        }
        Ok(start.prompt)
    }

    pub(crate) fn prior_summary(&self, turn: &HistoryTurn) -> Result<String> {
        if self.file_salt()? != turn.file_salt {
            return Err(StoreError::Stale);
        }
        let end = TurnEnd::decode(&self.log.read_at(turn.end)?)?;
        match end.outcome {
            Outcome::Completed { summary }
                if end.start == turn.start && summary.len() == turn.summary_len =>
            {
                Ok(summary)
            }
            _ => Err(StoreError::Corrupt),
        }
    }
}
