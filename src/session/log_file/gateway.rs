use super::{
    records::*,
    store::{Batch, Result},
    Offset, Request, Store,
};
use crate::{context_gateway::TurnKind, session::StreamRetryRecord};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CalibrationPair {
    pub contract_hash: String,
    pub estimated_input: u64,
    pub observed_input: u64,
}
#[derive(Clone, Debug)]
pub struct AdmittedCall {
    pub contract_hash: String,
    pub request_hash: String,
    pub reported_input: Option<u64>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub reply: Vec<u8>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InheritedPrefix {
    pub epoch: u64,
    pub requests: usize,
    pub array_len: u64,
    pub tail_digest: [u8; 32],
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Calls {
    codex_bucket: Option<crate::session::buckets::ServingBucket>,
    pairs: Vec<CalibrationPair>,
    anchor: Option<Anchor>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Anchor {
    branch: String,
    contract_hash: String,
    request_hash: String,
    reply: Offset,
    prefix: InheritedPrefix,
}
impl Calls {
    pub fn admit<R>(
        &mut self,
        send: &SendIntent,
        reply: &Reply<R>,
        pos: Offset,
        prefix: InheritedPrefix,
    ) {
        if send.kind != TurnKind::Conversation {
            return;
        }
        if let Some(bucket) = &reply.codex_bucket {
            self.codex_bucket = Some(bucket.clone());
        }
        if self
            .anchor
            .as_ref()
            .is_some_and(|a| a.contract_hash != send.contract_hash)
        {
            self.pairs.clear();
        }
        if let Some(observed_input) = reply.input_tokens {
            self.pairs.push(CalibrationPair {
                contract_hash: send.contract_hash.clone(),
                estimated_input: send.estimated_input,
                observed_input,
            });
            if self.pairs.len() > 32 {
                self.pairs.remove(0);
            }
        }
        self.anchor = Some(Anchor {
            branch: send.branch.clone(),
            contract_hash: send.contract_hash.clone(),
            request_hash: send.request_hash.clone(),
            reply: pos,
            prefix,
        });
    }
}
impl Store {
    pub(super) fn selected_calls(&self, parent: Option<Offset>) -> Result<Calls> {
        if parent == self.head.latest_completed {
            return Ok(self.head.calls.clone());
        }
        match parent {
            Some(pos) => Ok(TurnEnd::decode(&self.log.read_at(pos)?)?.calls),
            None => Ok(Calls::default()),
        }
    }
    fn calls(&self) -> &Calls {
        self.active.as_ref().map_or(&self.head.calls, |t| &t.calls)
    }
    pub(crate) fn codex_bucket(&self) -> Option<crate::session::buckets::ServingBucket> {
        self.calls().codex_bucket.clone()
    }
    pub fn calibration_pairs(&self) -> Result<Vec<CalibrationPair>> {
        Ok(self.calls().pairs.clone())
    }
    pub fn last_admitted_call(&self, branch: &str) -> Result<Option<AdmittedCall>> {
        let Some(a) = self.calls().anchor.as_ref().filter(|a| a.branch == branch) else {
            return Ok(None);
        };
        let reply = Reply::decode(&self.log.read_at(a.reply)?)?;
        Ok(Some(AdmittedCall {
            contract_hash: a.contract_hash.clone(),
            request_hash: a.request_hash.clone(),
            reported_input: reply.usage.request_tokens,
            input_tokens: reply.input_tokens,
            output_tokens: reply.usage.response_tokens,
            reply: reply.response.into_bytes(),
        }))
    }
    pub fn inherited_prefix(&self, branch: &str, parent: &str) -> Result<Option<InheritedPrefix>> {
        let Some(t) = self
            .active
            .as_ref()
            .filter(|t| t.request.branch_id == branch)
        else {
            return Ok(None);
        };
        let inherited = self.selected_calls(t.parent)?;
        Ok(inherited
            .anchor
            .filter(|a| a.branch == parent)
            .map(|a| a.prefix))
    }
    pub(crate) fn inherited_prefix_for(
        &self,
        request: &Request,
        parent: &str,
    ) -> Result<Option<InheritedPrefix>> {
        Ok(self
            .selected_calls(request.end)?
            .anchor
            .filter(|anchor| anchor.branch == parent)
            .map(|anchor| anchor.prefix))
    }
    pub(crate) fn last_admitted_call_for(
        &self,
        request: &Request,
        branch: &str,
    ) -> Result<Option<AdmittedCall>> {
        let calls = self.selected_calls(request.end)?;
        let Some(anchor) = calls.anchor.filter(|anchor| anchor.branch == branch) else {
            return Ok(None);
        };
        let reply = Reply::decode(&self.log.read_at(anchor.reply)?)?;
        Ok(Some(AdmittedCall {
            contract_hash: anchor.contract_hash,
            request_hash: anchor.request_hash,
            reported_input: reply.usage.request_tokens,
            input_tokens: reply.input_tokens,
            output_tokens: reply.usage.response_tokens,
            reply: reply.response.into_bytes(),
        }))
    }
    pub(crate) fn calibration_pairs_for(&self, request: &Request) -> Result<Vec<CalibrationPair>> {
        Ok(self.selected_calls(request.end)?.pairs)
    }

    pub fn record_stream_retry(&mut self, r: &Request, record: StreamRetryRecord) -> Result<()> {
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(&Telemetry(serde_json::json!({"stream_retry":record})))?;
        self.commit_turn(turn.clone(), batch, 0, false)
    }
}

impl Store {
    pub(crate) fn publish_render_contract(
        &mut self,
        r: &Request,
        contract: &crate::context_gateway::RenderPublication,
    ) -> Result<bool> {
        let turn = self.current(r)?;
        let value = serde_json::to_value(contract)
            .map_err(|_| super::StoreError::Invalid("render contract"))?;
        if turn.policy.as_ref().unwrap_or(&self.head.policy).0 == value {
            return Ok(false);
        }
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(&super::policy::Delta::Binding(Policy(value)))?;
        self.commit_turn(turn.clone(), batch, 0, false)?;
        Ok(true)
    }
    pub(crate) fn conversation_send(
        &mut self,
        r: &Request,
        mut intent: SendIntent,
    ) -> Result<super::SendPermit> {
        let turn = self.current(r)?;
        let policy = turn.policy.as_ref().unwrap_or(&self.head.policy);
        if policy.0.get("contract_hash").and_then(|v| v.as_str())
            != Some(intent.contract_hash.as_str())
            || intent.kind != TurnKind::Conversation
        {
            return Err(super::StoreError::Transition);
        }
        intent.identity = format!(
            "{}:{}:{}:{}",
            self.log.name,
            self.journal_id(),
            r.branch_id,
            turn.sends.len() + 1
        );
        self.send_intent(r, intent)
    }
    pub(crate) fn reject_send(
        &mut self,
        r: &Request,
        identity: &str,
        retryable: bool,
    ) -> Result<()> {
        let turn = self.current(r)?;
        let mut batch = Batch::new(&self.log, Some(turn.tip));
        batch.push(&Telemetry(
            serde_json::json!({"rejected_send":identity, "retryable_transport":retryable}),
        ))?;
        self.commit_turn(turn.clone(), batch, 0, false)
    }
}
