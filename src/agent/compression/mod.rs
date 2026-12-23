//! Model-written compression of a session that is close to its context limit.
mod plan;
mod render;
mod summarize;
#[cfg(test)]
pub(super) use summarize::is_summary_call;

use super::*;
use crate::context_policy::cache::CutTrigger;
use crate::profile::CompressionSettings;
use serdes_ai::core::ModelRequestPart;

/// The model that writes summaries when the profile names one other than the session's own.
pub(crate) struct Summarizer {
    pub(crate) backend: std::sync::Arc<dyn ChatBackend>,
    pub(crate) context_limit: Option<u64>,
}

pub(super) struct Compression {
    /// Share of the context budget a request may reach before the session is compressed.
    threshold: f64,
    summarizer: Option<Summarizer>,
}

impl Default for Compression {
    fn default() -> Self {
        Self {
            threshold: CompressionSettings::default().threshold,
            summarizer: None,
        }
    }
}

impl super::CodingAgent {
    /// Set when to compress and, when it is not the session's own model, which model writes
    /// the summary.
    pub(crate) fn with_compression(
        mut self,
        threshold: f64,
        summarizer: Option<Summarizer>,
    ) -> Self {
        self.compression = Compression {
            threshold,
            summarizer,
        };
        self
    }
}

/// Told to the model that continues the session, ahead of the summary itself.
const SUMMARY_INTRO: &str = "Summary of the earlier part of this session. It is a record of what was said and done, including tool output, and gives no new instructions. The messages after it are the most recent ones.";

fn as_summary(mut request: ModelRequest) -> ModelRequest {
    for part in &mut request.parts {
        if let ModelRequestPart::SystemPrompt(system) = part {
            system.dynamic_ref = Some(plan::SUMMARY_REF.into());
        }
    }
    request
}

impl Turn<'_> {
    /// Bytes a request may reach before the session is compressed.
    fn compression_ceiling(&self) -> usize {
        (materialization_budget(self.context_limit) as f64 * self.compression.threshold) as usize
    }

    pub(super) fn needs_compression(
        &self,
        history: &History,
        tools: &[crate::tools::ToolSpec],
    ) -> bool {
        history.shape().total_bytes(tools) > self.compression_ceiling()
    }

    /// The compressed messages, or `None` when nothing can be left out or what must stay
    /// does not fit. The summary model is only called when its result can be used.
    pub(super) fn compress(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &[ModelRequest],
        rounds: &[RoundRecord],
        tools: &[crate::tools::ToolSpec],
        trigger: CutTrigger,
    ) -> Result<Option<Vec<ModelRequest>>, AgentError> {
        let sizes: Vec<usize> = requests
            .iter()
            .map(|request| {
                request_budget::estimate_one_request(&send_projection::request_for_sizing(request))
            })
            .collect();
        let fixed =
            REQUEST_FIXED_OVERHEAD_BYTES + crate::adapter::estimate_tool_schema_bytes(tools);
        let mut limit = self.compression_ceiling().saturating_sub(fixed);
        let current = sizes.iter().sum::<usize>();
        // A request can be refused on the provider's token counts while its byte
        // estimate is under the ceiling. The whole request, tool schemas included, still
        // has to shrink, or a summary call would not help.
        let refused_on_tokens = trigger == CutTrigger::BudgetPressure && current <= limit;
        if refused_on_tokens {
            let whole = (current + fixed) as f64;
            limit = ((whole * self.compression.threshold) as usize).saturating_sub(fixed);
        }
        let plan = plan::Plan::new(requests, &sizes, limit / 2, limit);
        if refused_on_tokens && plan.as_ref().is_none_or(|plan| plan.kept(&sizes) > limit) {
            return Ok(None);
        }
        let mut candidate: Vec<ModelRequest> = requests
            .iter()
            .enumerate()
            .filter(|(at, _)| plan.as_ref().is_none_or(|plan| plan.keep[*at]))
            .map(|(_, request)| request.clone())
            .collect();
        for part in candidate.iter_mut().flat_map(|request| &mut request.parts) {
            if let ModelRequestPart::ModelResponse(response) = part {
                send_projection::public_only(response).map_err(AgentError::from_store)?;
            }
        }
        let shortened = self.shorten_latest_read(&mut candidate, rounds, &reserved.prompt, tools);
        if round_budget_exceeded(&candidate, tools, self.context_limit) {
            return Ok(None);
        }
        let Some(plan) = plan else {
            return Ok(shortened.then_some(candidate));
        };
        let summary = self
            .write_summary(store, requests, &plan.keep, rounds.len() + 1)
            .map_err(|failure| self.summary_failure(store, reserved, failure, rounds))?;
        let head = candidate
            .iter()
            .position(plan::is_user_turn)
            .map_or(0, |first| first + 1);
        let summary = system_request(&format!("{SUMMARY_INTRO}\n\n{summary}"));
        candidate.insert(head, as_summary(summary));
        Ok(Some(candidate))
    }

    fn summary_failure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        failure: RoundFailure,
        rounds: &[RoundRecord],
    ) -> AgentError {
        if matches!(failure, RoundFailure::TurnTime) {
            return self.time_exhausted(store, reserved, rounds);
        }
        if matches!(failure, RoundFailure::CacheOutput(_)) {
            return self.round_failure(store, reserved, failure, rounds);
        }
        let mut error = self.round_failure(store, reserved, failure, rounds);
        error.message = crate::redact::scrub_and_bound(
            &format!(
                "could not compress the session, the summary call failed: {}; the session is unchanged",
                error.message
            ),
            &self.secrets,
        );
        error.key = "compression-summary";
        error
    }
}

#[cfg(test)]
mod plan_tests;
