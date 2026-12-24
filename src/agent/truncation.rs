//! One bounded re-issue of a turn's first completion when the output cap truncates it
//! (issue 153).
//!
//! A single over-long completion is a per-turn event, but it used to end the whole
//! session: the first `finish_reason: length` on a turn that had produced no tool call
//! failed the run even though the next attempt on the same prompt usually succeeds. When
//! no tool has run, nothing is lost by asking again, so the truncated completion is
//! dropped (it never reaches the request list or the transcript) and the turn is
//! re-issued once with a terse nudge. Exactly one re-issue runs, never a loop: a second
//! truncation keeps the typed finish-reason failure and its remediation text and only
//! adds the [`TRUNCATED_OUTPUT_RETRIED_KEY`] terminal outcome, so a supervisor can tell
//! an exhausted retry from an immediate failure. A truncation after tool calls keeps the
//! existing fatal path unchanged, because mid-work truncation loses tool context.

use super::*;
use serdes_ai::core::FinishReason;

/// Terse reminder appended for the single re-issue: the discarded reply was cut by the
/// output cap, so the replacement must stay short and act.
pub(super) const NUDGE: &str =
    "Your previous reply hit the maxOutputTokens cap and was discarded. \
                     Reply again, much shorter: no preamble and no restating of the plan; \
                     call a tool, or give the final summary.";

/// Whether a completion was cut off by the output-token cap.
pub fn is_output_truncation(result: &LlmResult) -> bool {
    matches!(result.finish_reason.as_ref(), Some(FinishReason::Length))
}

/// Whether a truncation is retryable: the attempt has persisted no tool round yet, so
/// re-issuing the turn loses no tool context. `rounds` are the attempt's persisted rounds.
pub fn retryable(rounds: &[RoundRecord], result: &LlmResult) -> bool {
    rounds.is_empty() && is_output_truncation(result)
}

/// The user-side nudge request for the single re-issue. The re-issue reuses the turn's own
/// request list, which already carries injected instructions (the forced-summary request,
/// the budget notices), so the nudge is one more request part rather than a history
/// mutation: the truncated completion itself is never replayed as an assistant part.
fn nudge_request() -> serdes_ai::core::ModelRequest {
    user_request(NUDGE)
}

impl super::Turn<'_> {
    /// Issue the turn's first completion, re-issuing it exactly once when the output cap
    /// truncates it before any tool call. `requests` is the turn's live request list: the
    /// nudge is appended to it and stays for the rest of the turn, while the truncated
    /// completion is dropped, so its bytes never count against the turn's assistant cap.
    pub(super) fn first_completion(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &mut History,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<LlmResult, AgentError> {
        let usage = TurnUsage {
            assistant_bytes: 0,
            args_bytes: 0,
            output_bytes: 0,
            total_calls: 0,
        };
        let first = match self.opening_round(requests, tools, &usage, (store, reserved, 1)) {
            Ok(reply) => reply,
            Err(failure) if failure.context_limit_message().is_some() => {
                let first = failure
                    .context_limit_message()
                    .expect("context limit guard");
                if !self.pressure(store, reserved, requests, &[], tools)? {
                    return Err(self.bound_unchanged_dead(store, reserved, &first, &[]));
                }
                let active = self.active(store, reserved);
                let (store, reserved) = active.pair();
                self.check_request_budget(store, reserved, requests, tools, &[])?;
                match self.opening_round(requests, tools, &usage, (store, reserved, 1)) {
                    Ok(reply) => reply,
                    Err(failure) if failure.context_limit_message().is_some() => {
                        let second = failure
                            .context_limit_message()
                            .expect("context limit guard");
                        return Err(self.bound_still_over_dead(
                            store,
                            reserved,
                            &first,
                            &second,
                            &[],
                        ));
                    }
                    Err(failure) => return Err(self.round_failure(store, reserved, failure, &[])),
                }
            }
            Err(failure) => return Err(self.round_failure(store, reserved, failure, &[])),
        };
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        if !retryable(&[], &first) {
            return Ok(first);
        }
        let nudge = nudge_request();
        requests.push(nudge.clone());
        self.check_request_budget(store, reserved, requests, tools, &[])?;
        store
            .follow_up(reserved, &nudge)
            .map_err(AgentError::from_store)?;
        let second = self
            .opening_round(requests, tools, &usage, (store, reserved, 1))
            .map_err(|failure| self.round_failure(store, reserved, failure, &[]))?;
        if is_output_truncation(&second) {
            return Err(self.exhausted_retry(store, reserved));
        }
        Ok(second)
    }

    /// One model call of the turn's opening, with the shared profiling and failure mapping.
    fn opening_round(
        &self,
        requests: &mut History,
        tools: &[crate::tools::ToolSpec],
        usage: &TurnUsage,
        context: (&SessionStore, &ReservedRequest, usize),
    ) -> Result<LlmResult, RoundFailure> {
        self.profiled_round(
            requests,
            tools,
            "model_call_before",
            "model_call_after",
            context,
            usage,
        )
    }

    /// The single re-issue also truncated: keep the typed finish-reason failure with its
    /// remediation text and declare the distinct terminal outcome. A persistence
    /// escalation inside `dead` keeps its own error key, so the outcome is attached only
    /// when the finish-reason failure itself is the one surfaced.
    fn exhausted_retry(&self, store: &SessionStore, reserved: &ReservedRequest) -> AgentError {
        let mut error = self.dead(
            store,
            reserved,
            "finish-reason",
            finish::LENGTH_TRUNCATION_MESSAGE,
            &[],
        );
        if error.key == "finish-reason" {
            error.terminal_outcome = Some(TRUNCATED_OUTPUT_RETRIED_KEY);
        }
        error
    }
}

#[cfg(test)]
mod tests;
