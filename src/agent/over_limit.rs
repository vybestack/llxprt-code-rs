//! Recovery when a request is over the context limit.

mod diagnostics;

use diagnostics::over_limit_message;

type StoredCalls<'a> = std::collections::HashMap<&'a str, &'a crate::session::ToolCallRecord>;

/// This turn's earlier calls and its newest read, by call id.
pub(super) fn stored_calls(rounds: &[RoundRecord]) -> StoredCalls<'_> {
    rounds
        .iter()
        .enumerate()
        .flat_map(|(index, round)| {
            round
                .calls
                .iter()
                .filter(move |call| index + 1 < rounds.len() || call.name == "read_file")
        })
        .map(|call| (call.id.as_str(), call))
        .collect()
}

/// Replace the results of `calls` in `request` with their stored projections.
pub(super) fn use_stored_results(
    request: &mut serdes_ai::core::ModelRequest,
    calls: &StoredCalls<'_>,
) -> bool {
    use serdes_ai::core::ModelRequestPart;
    let mut changed = false;
    for part in &mut request.parts {
        let ModelRequestPart::ToolReturn(result) = part else {
            continue;
        };
        let Some(call) = result.tool_call_id.as_deref().and_then(|id| calls.get(id)) else {
            continue;
        };
        if text_len(&result.content).is_none_or(|sent| call.result.len() >= sent) {
            continue;
        }
        let replacement = if call.ok {
            serdes_ai::core::ToolReturnPart::success(&call.name, &call.result).content
        } else {
            serdes_ai::core::ToolReturnPart::error(&call.name, &call.result).content
        };
        if result.content != replacement {
            result.content = replacement;
            changed = true;
        }
    }
    changed
}

fn text_len(content: &serdes_ai::core::messages::ToolReturnContent) -> Option<usize> {
    use serdes_ai::core::messages::ToolReturnContent;
    match content {
        ToolReturnContent::Text { content } => Some(content.len()),
        ToolReturnContent::Error { error } => Some(error.message.len()),
        _ => None,
    }
}

/// Whether `request` carries `prompt`, which marks where the current turn starts.
pub(super) fn is_prompt(request: &serdes_ai::core::ModelRequest, prompt: &str) -> bool {
    if request.kind == crate::session::log_file::nudge::MARKER {
        return false;
    }
    request.parts.iter().any(|part| {
        if let serdes_ai::core::ModelRequestPart::UserPrompt(p) = part {
            p.content.as_text() == Some(prompt)
        } else {
            false
        }
    })
}

/// Total estimated bytes including serialized tool schemas.
pub(crate) fn request_total_bytes(
    requests: &[serdes_ai::core::ModelRequest],
    tools: &[crate::tools::ToolSpec],
) -> usize {
    let mut bytes = super::REQUEST_FIXED_OVERHEAD_BYTES;
    for request in requests {
        let projected = super::send_projection::request_for_sizing(request);
        bytes = bytes.saturating_add(super::request_budget::estimate_one_request(&projected));
    }
    bytes.saturating_add(crate::adapter::estimate_tool_schema_bytes(tools))
}

use super::{AttemptState, History};
use crate::agent::{AgentError, LlmResult};
use crate::session::{ReservedRequest, RoundRecord, SessionStore};

impl super::Turn<'_> {
    /// Materialize the first request after one preservation-oriented recovery attempt.
    pub(super) fn preflight_recovery(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<History, AgentError> {
        store
            .log()
            .map_err(AgentError::from_store)?
            .bind_root_system(&reserved.request, || self.system_message())
            .map_err(|e| AgentError::from_store(e.into()))?;
        let pin = store
            .pin_messages(reserved)
            .map_err(AgentError::from_store)?;
        let mut history = if self.backend.streams_history() {
            History::saved(pin, Vec::new()).map_err(AgentError::from_store)?
        } else {
            use crate::session::messages::{collect_bounded, COLLECT_BUDGET};
            History::resident(
                collect_bounded(&pin, COLLECT_BUDGET).map_err(AgentError::from_store)?,
            )
        };
        let policy_changed = !reserved.history.is_empty()
            && history
                .refresh_system(&self.system_prompt())
                .map_err(AgentError::from_store)?;
        let tools = crate::tools::tool_specs(self.allow_shell);
        if policy_changed {
            let requests = history.requests().map_err(AgentError::from_store)?;
            store
                .checkpoint_system(reserved, &requests[0])
                .map_err(AgentError::from_store)?;
            self.baseline.borrow_mut().take();
            self.baseline_restored.set(true);
            self.checkpoint_pending.set(Some(
                crate::context_policy::cache::CutTrigger::ExplicitRequest,
            ));
        }
        if self.checkpoint_requested && !self.needs_compression(&history, &tools) {
            self.cut(
                store,
                reserved,
                &mut history,
                &[],
                &tools,
                crate::context_policy::cache::CutTrigger::ExplicitRequest,
            )?;
        }
        if !self.needs_compression(&history, &tools) {
            return Ok(history);
        }
        let original = history.shape().total_bytes(&tools);
        self.pressure(store, reserved, &mut history, &[], &tools)?;
        if history.over_budget(&tools, self.context_limit) {
            let message = over_limit_message(original, &history, &tools, self.context_limit)
                .map_err(AgentError::from_store)?;
            return Err(self.dead(store, reserved, "context-limit", &message, &[]));
        }
        Ok(history)
    }

    pub(super) fn provider_round_with_recovery(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        tools: &[crate::tools::ToolSpec],
        attempt: &mut AttemptState,
        phases: (&'static str, &'static str),
    ) -> Result<LlmResult, AgentError> {
        match self.profiled_round(
            &mut attempt.requests,
            tools,
            phases.0,
            phases.1,
            (store, reserved, attempt.rounds.len() + 1),
            &attempt.usage,
        ) {
            Ok(reply) => Ok(reply),
            Err(failure) if failure.context_limit_message().is_some() => {
                let first = failure
                    .context_limit_message()
                    .expect("context limit guard");
                if !self.pressure(
                    store,
                    reserved,
                    &mut attempt.requests,
                    &attempt.rounds,
                    tools,
                )? {
                    return Err(self.bound_unchanged_dead(
                        store,
                        reserved,
                        &first,
                        &attempt.rounds,
                    ));
                }
                let active = self.active(store, reserved);
                let (store, reserved) = active.pair();
                self.check_request_budget(
                    store,
                    reserved,
                    &attempt.requests,
                    tools,
                    &attempt.rounds,
                )?;
                match self.profiled_round(
                    &mut attempt.requests,
                    tools,
                    phases.0,
                    phases.1,
                    (store, reserved, attempt.rounds.len() + 1),
                    &attempt.usage,
                ) {
                    Ok(reply) => Ok(reply),
                    Err(failure) if failure.context_limit_message().is_some() => {
                        let second = failure
                            .context_limit_message()
                            .expect("context limit guard");
                        Err(self.bound_still_over_dead(
                            store,
                            reserved,
                            &first,
                            &second,
                            &attempt.rounds,
                        ))
                    }
                    Err(failure) => {
                        Err(self.round_failure(store, reserved, failure, &attempt.rounds))
                    }
                }
            }
            Err(failure) => Err(self.round_failure(store, reserved, failure, &attempt.rounds)),
        }
    }

    /// A single newest read that does not fit on its own is replaced by its stored handle.
    pub(super) fn shorten_latest_read(
        &self,
        seed: &mut super::compression::Seed<'_>,
        rounds: &[RoundRecord],
        tools: &[crate::tools::ToolSpec],
    ) -> Result<bool, crate::session::StoreError> {
        if !self.backend.supports_context_handles()
            || rounds.last().is_none_or(|round| round.calls.len() != 1)
            || seed.total_bytes(tools) <= super::materialization_budget(self.context_limit)
        {
            return Ok(false);
        }
        seed.use_stored_results(rounds)
    }

    pub(super) fn bound_unchanged_dead(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        first: &str,
        rounds: &[RoundRecord],
    ) -> AgentError {
        self.dead(
            store,
            reserved,
            "context-limit",
            &format!("{first}; compaction did not shrink the request; no retry sent"),
            rounds,
        )
    }

    pub(super) fn bound_still_over_dead(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        first: &str,
        second: &str,
        rounds: &[RoundRecord],
    ) -> AgentError {
        self.dead(
            store,
            reserved,
            "context-limit",
            &format!("calibrated bound attempt 1: {first}; retry after compaction: {second}"),
            rounds,
        )
    }

    pub(super) fn recover_request_budget(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &mut History,
        tools: &[crate::tools::ToolSpec],
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        if !self.needs_compression(requests, tools) {
            return Ok(());
        }
        let original = requests.shape().total_bytes(tools);
        self.pressure(store, reserved, requests, rounds, tools)?;
        if requests.over_budget(tools, self.context_limit) {
            let message = over_limit_message(original, requests, tools, self.context_limit)
                .map_err(AgentError::from_store)?;
            return Err(self.dead(store, reserved, "context-limit", &message, rounds));
        }
        Ok(())
    }
}
