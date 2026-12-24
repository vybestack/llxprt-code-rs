//! Explicit inspection only. Reservation and request projection follow parent
//! offsets instead of materializing this all-attempts view.
use super::*;
use log_file::{TranscriptBranch, TranscriptLifecycle, TranscriptSelection};
use sha2::{Digest, Sha256};

impl SessionStore {
    pub fn context_state(&self) -> Result<log_file::ContextState, StoreError> {
        Ok(self.log()?.context().clone())
    }
    pub fn context_checkpoint(&self) -> Result<log_file::ContextCheckpoint, StoreError> {
        Ok(self.log()?.context().checkpoint.clone())
    }
    pub fn read_transcript_at(
        session: &SessionId,
        config: &Path,
    ) -> Result<SessionState, StoreError> {
        Self::open_in(session, config, None, true)?.snapshot()
    }
    pub fn snapshot(&self) -> Result<SessionState, StoreError> {
        let log = self.log()?;
        let view = log.transcript(TranscriptSelection::All)?;
        self.inspection(&log, view.branches)
    }
    pub(crate) fn headings(&self) -> Result<SessionState, StoreError> {
        let log = self.log()?;
        self.inspection(&log, log.headings()?)
    }
    pub(crate) fn inspection(
        &self,
        log: &Store,
        rows: Vec<TranscriptBranch>,
    ) -> Result<SessionState, StoreError> {
        let head = log.head();
        let branches = rows
            .into_iter()
            .map(BranchRecord::try_from)
            .collect::<Result<Vec<_>, _>>()?;
        let binding = &head.policy.0;
        let render_contracts = if binding.get("contract_hash").is_some() {
            vec![serde_json::from_value(binding.clone())
                .map_err(|_| StoreError::Corrupt("render contract".into()))?]
        } else {
            vec![]
        };
        let workspace = &head.workspace;
        Ok(SessionState {
            first_turn: head.first_turn,
            provider_epoch: log.context().epochs.records().last().map_or(0, |r| r.epoch),
            tool_entry_count: branches.iter().map(|b| b.tool_entry_count).sum(),
            round_count_total: branches.iter().map(|b| b.round_count).sum(),
            render_contracts,
            version: STORE_VERSION,
            session_id: self.session_id.clone(),
            cwd: (!workspace.cwd.is_empty()).then(|| workspace.cwd.clone()),
            cwd_dev: workspace.dev,
            cwd_ino: workspace.ino,
            branches,
            next_branch_seq: head.next_branch_seq,
        })
    }
}
impl TryFrom<TranscriptBranch> for BranchRecord {
    type Error = StoreError;
    fn try_from(b: TranscriptBranch) -> Result<Self, StoreError> {
        let lifecycle = match b.lifecycle {
            TranscriptLifecycle::Pending => Lifecycle::Pending,
            TranscriptLifecycle::Completed => Lifecycle::Completed,
            TranscriptLifecycle::Interrupted => Lifecycle::Interrupted,
            TranscriptLifecycle::Failed => Lifecycle::Failed,
        };
        let telemetry = b
            .telemetry
            .map(serde_json::from_value)
            .transpose()
            .map_err(|_| StoreError::Corrupt("terminal telemetry".into()))?;
        let calls = || b.rounds.iter().flat_map(|r| &r.calls);
        let last = b.rounds.last();
        Ok(BranchRecord {
            telemetry,
            branch_id: b.branch_id,
            turn: b.turn,
            attempt: b.attempt,
            parent_branch: b.parent_branch,
            parent_turn: b.parent_turn,
            parent_attempt: b.parent_attempt,
            digest: crate::limits::prompt_digest(&b.prompt),
            prompt: b.prompt,
            lifecycle,
            round_count: b.round_count,
            tool_entry_count: calls().count(),
            assistant_bytes: b
                .rounds
                .iter()
                .map(|r| r.assistant.len() + r.thinking.len())
                .sum(),
            argument_bytes: calls().map(|c| c.args.len()).sum(),
            result_bytes: calls().map(|c| c.result.len()).sum(),
            final_round_has_calls: last.is_some_and(|r| !r.calls.is_empty()),
            final_round_assistant_digest: last
                .map_or([0; 32], |r| Sha256::digest(&r.assistant).into()),
            stream_retries: b.stream_retries,
            summary: b.summary,
            error: b.error,
        })
    }
}
