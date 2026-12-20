use super::{
    format::{FileHeader, TAG_SIZE},
    policy::Delta,
    records::*,
    store::{Batch, Result},
    writer::log_name,
    *,
};
use crate::{
    adapter::LlmResult,
    context_policy::cache::{CheckpointCut, CutTrigger, EpochCache},
    session::{RoundRecord, ToolCallRecord},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

/// The agent checks provider fit before promotion. The store also checks the
/// neutral byte budget and derives the completed frontier from admitted events.
pub struct SeedCarry {
    pub trigger: CutTrigger,
    pub max_array_bytes: u64,
    pub tokens_invalidated: Option<u64>,
}
impl Default for SeedCarry {
    fn default() -> Self {
        Self {
            trigger: CutTrigger::BudgetPressure,
            max_array_bytes: MAX_BODY_SIZE as u64,
            tokens_invalidated: None,
        }
    }
}
#[derive(Serialize, Deserialize)]
pub(super) struct Seed {
    predecessor: String,
    tag: [u8; TAG_SIZE],
    pub start: TurnStart,
    pub totals: Totals,
    pub ids: BTreeSet<String>,
    pub sends: BTreeSet<String>,
    rounds: Vec<RoundRecord>,
    requests: usize,
    context: ContextState,
    policy: Policy,
}
impl Payload for Seed {
    const KIND: RecordKind = RecordKind::Seed;
    const LIMIT: usize = MAX_BODY_SIZE;
    fn validate(&self) -> std::result::Result<(), PayloadError> {
        self.context.validate()?;
        self.policy.validate()
    }
}
impl Seed {
    pub fn check(&self, old: &LogFile) -> std::result::Result<(), LogError> {
        if self.predecessor != log_name(&old.name, old.generation)? || self.tag != old.previous {
            return Err(LogError::Generation);
        }
        Ok(())
    }
}
impl Store {
    pub fn generation(&self) -> u64 {
        self.head.generation
    }
    pub fn journal_id(&self) -> &str {
        &self.head.journal_id
    }
    pub fn seed_progress(&self, r: &Request) -> Option<(usize, usize)> {
        let (branch, rounds, requests) = self.head.progress.as_ref()?;
        (branch == &r.branch_id).then_some((*rounds, *requests))
    }
    pub fn seed_rounds(&self) -> Result<Vec<RoundRecord>> {
        if self.generation() == 0 {
            return Ok(vec![]);
        }
        Ok(Seed::decode(&self.log.read_at(Offset::FIRST)?)?.rounds)
    }
    pub(super) fn check_link(&self) -> Result<()> {
        if self.head.generation != self.log.generation - 1 {
            return Err(StoreError::Corrupt);
        }
        if self.generation() == 0 {
            return Ok(());
        }
        let seed = Seed::decode(&self.log.read_at(Offset::FIRST)?)?;
        let generation = self.log.generation - 1;
        if generations::list(&self.log.dir, &self.log.name)?.contains(&generation) {
            let mut old = LogFile::locked(
                self.log.dir.try_clone().map_err(LogError::Io)?,
                &self.log.name,
                generation,
                false,
            )?;
            old.restore_tail()?;
            seed.check(&old)?;
        }
        Ok(())
    }
    fn rounds(&self, r: &Request) -> Result<Vec<RoundRecord>> {
        let mut at = self.current(r)?.tip;
        let mut events = vec![];
        while at != r.start {
            let frame = self.log.read_at(at)?;
            if matches!(frame.kind, RecordKind::Reply | RecordKind::ToolResult) {
                events.push(at);
            }
            at = frame.back.ok_or(StoreError::Corrupt)?;
        }
        let mut rounds = if self.seed_progress(r).is_some() {
            self.seed_rounds()?
        } else {
            vec![]
        };
        let mut calls = std::collections::VecDeque::new();
        for offset in events.into_iter().rev() {
            let frame = self.log.read_at(offset)?;
            if frame.kind == RecordKind::Reply {
                let reply = Reply::decode(&frame)?;
                let result: LlmResult =
                    serde_json::from_str(&reply.response).map_err(|_| StoreError::Corrupt)?;
                calls.extend(reply.executions);
                rounds.push(RoundRecord {
                    thinking: String::new(),
                    continuation: None,
                    assistant: result.text,
                    calls: vec![],
                });
            } else {
                let result = ToolResult::decode(&frame)?;
                let call = calls.pop_front().ok_or(StoreError::Corrupt)?;
                if result.id != call.id {
                    return Err(StoreError::Corrupt);
                }
                rounds
                    .last_mut()
                    .ok_or(StoreError::Corrupt)?
                    .calls
                    .push(ToolCallRecord {
                        id: call.id,
                        name: call.tool,
                        args: call.args,
                        ok: result.ok,
                        refused: result.refused,
                        result: result.compact,
                        result_live: String::new(),
                    });
            }
        }
        if !calls.is_empty() {
            return Err(StoreError::Transition);
        }
        Ok(rounds)
    }
    pub fn promote(
        &mut self,
        r: &Request,
        seed: Vec<Message>,
        carry: SeedCarry,
    ) -> Result<Request> {
        self.publish_seed(r, seed, carry, |_| Ok(()))
    }
    pub(super) fn publish_seed(
        &mut self,
        r: &Request,
        messages: Vec<Message>,
        carry: SeedCarry,
        point: impl Fn(u8) -> Result<()>,
    ) -> Result<Request> {
        let turn = self.current(r)?.clone();
        if !turn.can_cut() || messages.is_empty() {
            return Err(StoreError::Transition);
        }
        let prior = self.history(r)?.prefix(0)?;
        if self.seed_progress(r) == Some((turn.totals.rounds, prior.requests)) {
            return Err(StoreError::Transition);
        }
        let cache = cut(&messages, prior.array_len, carry)?;
        let mut start = self.read_start(&self.log.read_at(r.start)?)?;
        start.parent = None;
        let policy = turn
            .policy
            .clone()
            .unwrap_or_else(|| self.head.policy.clone());
        let seed = Seed {
            predecessor: log_name(&self.log.name, self.log.generation)?,
            tag: self.log.previous,
            start,
            totals: turn.totals.clone(),
            ids: turn.ids.clone(),
            sends: turn.sends.clone(),
            rounds: self.rounds(r)?,
            requests: messages.len(),
            context: turn.context.clone(),
            policy: policy.clone(),
        };
        let mut head = self.head.clone();
        head.generation = head.generation.checked_add(1).ok_or(StoreError::Limit)?;
        head.journal_id = format!("j{:032x}", u128::from_be_bytes(key::random()?));
        head.first_turn = r.turn;
        head.calls = Default::default();
        head.latest_completed = None;
        head.active_tip = None;
        head.last_attempt = None;
        head.context = turn.context.clone();
        head.context.epochs = cache.clone();
        head.policy = policy;
        head.progress = Some((r.branch_id.clone(), seed.rounds.len(), messages.len()));
        let mut batch = Batch::fresh();
        batch.push(&seed)?;
        for message in messages {
            batch.push(&message)?;
            batch.check_budget(Offset::FIRST)?;
        }
        let tip = batch.push(&Delta::Epoch(cache))?;
        head.seed_tip = Some(tip);
        batch.push(&head)?;
        batch.check_budget(Offset::FIRST)?;
        self.install(batch, head, turn, tip, point)
    }
    fn install(
        &mut self,
        batch: Batch,
        head: Head,
        mut turn: reduce::Turn,
        tip: Offset,
        point: impl Fn(u8) -> Result<()>,
    ) -> Result<Request> {
        self.log.sync()?;
        self.poisoned = true;
        let mut next = create_next(&self.log)?;
        point(1)?;
        for frame in batch.frames {
            if frame.kind == RecordKind::Head {
                point(3)?;
            }
            next.append(frame.back, frame.kind, &frame.body)?;
            if frame.kind == RecordKind::Seed {
                point(2)?;
            }
        }
        next.sync()?;
        ownership::sync_dir(&next.dir).map_err(LogError::Io)?;
        point(4)?;
        turn.request.file_salt = FileHeader::decode(next.codec.header)?.salt;
        turn.request.start = Offset::FIRST;
        turn.request.round_count = turn.totals.rounds;
        turn.tip = tip;
        turn.parent = None;
        turn.calls = Default::default();
        turn.context = head.context.clone();
        let request = turn.request.clone();
        self.syncs += 2;
        self.head = head;
        self.active = Some(turn);
        self.log = next;
        self.poisoned = false;
        Ok(request)
    }
}
fn cut(messages: &[Message], prior: u64, carry: SeedCarry) -> Result<EpochCache> {
    let mut len = 2;
    let mut hash = Sha256::new();
    hash.update(b"[");
    for (i, message) in messages.iter().enumerate() {
        let body = message.encode()?;
        if i > 0 {
            hash.update(b",");
            len += 1;
        }
        len += body.len() as u64;
        if len >= prior || len > carry.max_array_bytes {
            return Err(StoreError::Invalid("ineffective compression"));
        }
        hash.update(body);
    }
    hash.update(b"]");
    let mut cache = EpochCache::default();
    cache
        .cut(CheckpointCut {
            head_digest: format!("{:x}", hash.finalize()),
            head_requests: messages.len(),
            trigger: carry.trigger,
            armed: carry.trigger == CutTrigger::BudgetPressure,
            bytes_reclaimed: prior - len,
            bytes_invalidated: prior,
            tokens_invalidated: carry.tokens_invalidated,
        })
        .map_err(|_| StoreError::Limit)?;
    Ok(cache)
}
