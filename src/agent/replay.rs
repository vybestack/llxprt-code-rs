use super::{prompt_digest, AgentError, CodingAgent, CompletedRun};
use crate::session::{ReservedRequest, SessionStore};

impl CodingAgent {
    pub(super) fn replayed_run(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<CompletedRun, AgentError> {
        let mut tool_count = 0usize;
        let mut zero_call_tail = 0u64;
        for round in store.rounds(reserved).map_err(AgentError::from_store)? {
            tool_count += round.calls.iter().filter(|call| !call.refused).count();
            if round.calls.is_empty() {
                zero_call_tail = zero_call_tail.saturating_add(1);
            } else {
                zero_call_tail = 0;
            }
        }
        Ok(CompletedRun {
            telemetry: None,
            turn: reserved.turn,
            attempt: reserved.attempt,
            branch_id: reserved.branch_id.clone(),
            summary: reserved.summary.clone(),
            tool_count,
            prompt_digest: prompt_digest(&reserved.prompt),
            status: "ok".into(),
            branch: reserved.attempt > 1,
            declared_tool_calls: self.max_tool_calls,
            budget_exhausted: false,
            zero_call_tail,
            replayed: true,
            retry_attempts: 0,
            terminal_outcome: None,
        })
    }
}
