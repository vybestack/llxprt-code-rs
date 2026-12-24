//! Preservation-oriented history compaction for context recovery.

pub(super) mod content;
mod diagnostics;
mod executions;

use diagnostics::over_limit_message;

/// Replace only previously observed results with their successfully admitted durable
/// projection. The newest tool round is mandatory live evidence; neither it nor the
/// call/return framing, instructions, correction notices or usage counters are changed.
fn compact_observed_results(
    requests: &mut [serdes_ai::core::ModelRequest],
    rounds: &[crate::session::RoundRecord],
    latest_read_handles: bool,
) -> bool {
    use serdes_ai::core::ModelRequestPart;
    let mut changed = false;
    let observed = rounds
        .iter()
        .enumerate()
        .filter(|(index, _)| latest_read_handles || *index + 1 < rounds.len());
    let calls: std::collections::HashMap<_, _> = observed
        .flat_map(|(index, round)| {
            round
                .calls
                .iter()
                .filter(move |call| index + 1 < rounds.len() || call.name == "read_file")
        })
        .filter(|call| call.result.len() < call.result_live.len())
        .map(|call| (call.id.as_str(), call))
        .collect();
    for part in requests.iter_mut().flat_map(|request| &mut request.parts) {
        let ModelRequestPart::ToolReturn(result) = part else {
            continue;
        };
        let Some(call) = result.tool_call_id.as_deref().and_then(|id| calls.get(id)) else {
            continue;
        };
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

/// Estimated bytes of the original history one compaction may hold; the candidate is
/// charged separately and never exceeds it, since compaction only shrinks content.
const COMPACTION_HISTORY_MAX: usize = 128 << 20;
/// Bytes of summaries and narration digests one compaction's facts pass may collect.
const COMPACTION_FACTS_MAX: usize = 32 << 20;

use super::{AttemptState, History};
use crate::agent::{AgentError, LlmResult};
use crate::session::{ReservedRequest, RoundRecord, SessionStore};

#[derive(Default)]
pub(super) struct CompactionFacts {
    summaries: std::collections::HashSet<String>,
    assistant_text_digests: std::collections::HashSet<[u8; 32]>,
    checkpoint_summary: String,
    /// Some summarized turn still has nonempty narration besides its summary.
    narration_eligible: bool,
}

impl CompactionFacts {
    fn from_history(
        store: &SessionStore,
        history: &crate::session::HistoryCursor,
    ) -> Result<Self, crate::session::StoreError> {
        let mut facts = Self::default();
        let mut charged = 0usize;
        let mut charge = |bytes: usize| -> Result<(), crate::session::StoreError> {
            charged = charged.saturating_add(bytes);
            if charged > COMPACTION_FACTS_MAX {
                return Err(crate::session::StoreError::Invalid(format!(
                    "compaction facts exceed {COMPACTION_FACTS_MAX} bytes"
                )));
            }
            Ok(())
        };
        for (turn_index, turn) in history.iter().enumerate() {
            facts.checkpoint_summary.clone_from(&turn.summary);
            if turn.summary.is_empty() {
                continue;
            }
            charge(2 * turn.summary.len())?;
            facts.summaries.insert(turn.summary.clone());
            for ordinal in 0..turn.round_count {
                let round = history.read_round(store, turn_index, ordinal)?;
                if round.continuation.is_none() && round.assistant != turn.summary {
                    facts.narration_eligible |= !round.assistant.is_empty();
                    charge(32)?;
                    facts
                        .assistant_text_digests
                        .insert(Self::digest(&round.assistant));
                }
            }
        }
        Ok(facts)
    }

    fn digest(text: &str) -> [u8; 32] {
        use sha2::Digest;
        sha2::Sha256::digest(text.as_bytes()).into()
    }
}

/// Test view of main's `compact_history`: reports whether the history has
/// eligible narration and clears it from `requests` the way a committed
/// compaction does.
#[cfg(test)]
pub(super) fn compact_history_narration(
    store: &SessionStore,
    reserved: &ReservedRequest,
    requests: &mut [serdes_ai::core::ModelRequest],
) -> bool {
    let facts = CompactionFacts::from_history(store, &reserved.history).unwrap();
    if facts.narration_eligible {
        content::compact_narration(requests, &facts);
    }
    facts.narration_eligible
}

impl super::Turn<'_> {
    /// Materialize the first request after one preservation-oriented recovery attempt.
    pub(super) fn preflight_recovery(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<History, AgentError> {
        self.renew(store, reserved)?;
        if let Some((_, count)) = store.seed_progress(reserved) {
            return self
                .seed_history(store, reserved, count)
                .map_err(AgentError::from_store);
        }
        let tail = |parent: &crate::session::HistoryTurn| -> Result<
            Vec<serdes_ai::core::ModelRequest>,
            crate::session::StoreError,
        > {
            let mut tail = Vec::new();
            if parent.round_count > 0 {
                let turn_index = reserved.history.len() - 1;
                let round =
                    reserved
                        .history
                        .read_round(store, turn_index, parent.round_count - 1)?;
                tail.extend(crate::adapter::persisted_round_requests(&round));
            }
            tail.push(crate::adapter::user_request(&reserved.prompt));
            Ok(tail)
        };
        let mut history = if self.backend.streams_history() {
            // The saved prefix stays on disk; only what follows it is built.
            match store
                .resume_pinned_prefix(reserved)
                .map_err(AgentError::from_store)?
            {
                Some(base) => {
                    let parent = reserved
                        .history
                        .last()
                        .expect("a resumed prefix has a parent");
                    let mut tail = tail(parent).map_err(AgentError::from_store)?;
                    super::send_projection::tag_parent(&mut tail, reserved, |parent| {
                        store.last_admitted_call(parent)
                    })
                    .map_err(AgentError::from_store)?;
                    History::saved(base, tail).map_err(AgentError::from_store)?
                }
                None => History::resident(
                    self.materialize_requests(store, reserved)
                        .map_err(AgentError::from_store)?,
                ),
            }
        } else {
            History::resident(
                store
                    .resume_request_prefix(
                        reserved,
                        || self.materialize_requests(store, reserved),
                        tail,
                    )
                    .map_err(AgentError::from_store)?,
            )
        };
        let policy_changed = !reserved.history.is_empty()
            && history
                .refresh_system(&self.system_prompt())
                .map_err(AgentError::from_store)?;
        let tools = crate::tools::tool_specs(self.allow_shell);
        let compacted = self.checkpoint_requested
            && self.compact_history(store, reserved, &mut history, &[], false)?;
        if policy_changed || compacted {
            self.checkpoint_pending.set(Some(
                crate::context_policy::cache::CutTrigger::ExplicitRequest,
            ));
        }
        if !history.over_budget(&tools, self.context_limit) {
            return Ok(history);
        }
        let original = history.shape().total_bytes(&tools);
        self.pressure(store, reserved, &mut history, &[], &tools)?;
        if history.over_budget(&tools, self.context_limit) {
            let message = over_limit_message(
                original,
                history.requests().map_err(AgentError::from_store)?,
                &tools,
                self.context_limit,
            );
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

    /// Commit recovery only for an eligible strict content reduction. Internal
    /// serialization timestamps still count in admission, never retry eligibility.
    pub(super) fn compact_provider_context(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &mut History,
        rounds: &[RoundRecord],
    ) -> Result<bool, AgentError> {
        self.compact_history(store, reserved, requests, rounds, true)
    }

    /// Compaction works on the requests as a vector, collected under the bounded adapter
    /// limit, and leaves the history resident.
    fn compact_history(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        history: &mut History,
        rounds: &[RoundRecord],
        remember: bool,
    ) -> Result<bool, AgentError> {
        let requests = history.requests().map_err(AgentError::from_store)?;
        let changed = self.compact_with(store, reserved, requests, rounds, remember)?;
        history.reindex();
        Ok(changed)
    }

    /// `remember` records a committed narration clear for the rest of the turn;
    /// the explicit checkpoint probe in preflight does not.
    fn compact_with(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &mut Vec<serdes_ai::core::ModelRequest>,
        rounds: &[RoundRecord],
        remember: bool,
    ) -> Result<bool, AgentError> {
        let original = super::request_budget::estimate_request_bytes(requests);
        if original > COMPACTION_HISTORY_MAX {
            return Err(self.dead(
                store,
                reserved,
                "context-limit",
                &format!(
                    "request history (about {original} bytes) exceeds the {COMPACTION_HISTORY_MAX} byte compaction bound; no request sent"
                ),
                rounds,
            ));
        }
        let history = CompactionFacts::from_history(store, &reserved.history)
            .map_err(AgentError::from_store)?;
        let mut candidate = requests.clone();
        // The resumed prefix can include live projections absent from the
        // transcript. Never splice it by a re-materialized transcript length.
        let current = content::current_prompt_start(requests, &reserved.prompt);
        let history_changed = history.narration_eligible && !self.narration_cleared.get();
        if history_changed {
            content::compact_narration(&mut candidate[..current], &history);
        }
        let results_changed = compact_observed_results(&mut candidate[current..], rounds, false);
        let tools = crate::tools::tool_specs(self.allow_shell);
        let mut changed = history_changed || results_changed;
        // Admitted results and completed summaries are the least destructive cut.
        // If they cannot fit (or a provider rejected an otherwise unchanged request),
        // reclaim older complete executions, never half of a call/result pair.
        if crate::agent::round_budget_exceeded(&candidate, &tools, self.context_limit) || !changed {
            changed |= executions::elide_oldest(&mut candidate, &history);
        }
        if !changed {
            changed = self.compact_latest_read(&mut candidate, rounds, &reserved.prompt, &tools);
        }
        if !changed {
            return Ok(false);
        }
        content::checkpoint_head(&mut candidate, &history);
        while crate::agent::round_budget_exceeded(&candidate, &tools, self.context_limit) {
            if !executions::elide_oldest(&mut candidate, &history) {
                break;
            }
        }
        // Only pressure remaining after all eligible older regions permits an
        // opted-in latest read to use its admitted durable handle.
        self.compact_latest_read(&mut candidate, rounds, &reserved.prompt, &tools);
        if !content::content_shrank(requests, &candidate) {
            return Ok(false);
        }
        self.checkpoint_pending.set(Some(
            crate::context_policy::cache::CutTrigger::BudgetPressure,
        ));
        *requests = candidate;
        if remember {
            self.narration_cleared.set(true);
        }
        Ok(true)
    }

    fn compact_latest_read(
        &self,
        candidate: &mut [serdes_ai::core::ModelRequest],
        rounds: &[RoundRecord],
        prompt: &str,
        tools: &[crate::tools::ToolSpec],
    ) -> bool {
        if !self.backend.supports_context_handles()
            || rounds.last().is_none_or(|round| round.calls.len() != 1)
            || !crate::agent::round_budget_exceeded(candidate, tools, self.context_limit)
        {
            return false;
        }
        let current = content::current_prompt_start(candidate, prompt);
        compact_observed_results(&mut candidate[current..], rounds, true)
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
        if !requests.over_budget(tools, self.context_limit) {
            return Ok(());
        }
        let original = requests.shape().total_bytes(tools);
        self.pressure(store, reserved, requests, rounds, tools)?;
        if requests.over_budget(tools, self.context_limit) {
            let message = over_limit_message(
                original,
                requests.requests().map_err(AgentError::from_store)?,
                tools,
                self.context_limit,
            );
            return Err(self.dead(store, reserved, "context-limit", &message, rounds));
        }
        Ok(())
    }
}
