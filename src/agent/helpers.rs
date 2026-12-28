use super::{AgentError, CodingAgent};
use crate::adapter::ToolCall;
use crate::session::{
    ReservedRequest, RoundRecord, SessionStore, ToolCallRecord, ToolResultProjection,
};

pub(super) fn tool_call_record(
    call: &ToolCall,
    ok: bool,
    projection: ToolResultProjection,
) -> ToolCallRecord {
    ToolCallRecord {
        id: call.id.clone(),
        name: call.name.clone(),
        args: call.args_json.clone(),
        ok,
        refused: false,
        result: projection.persisted,
        result_live: projection.live,
    }
}

/// A budget refusal: persisted for transcript fidelity, never counted
/// as an executed tool call.
pub(super) fn refused_call_record(call: &ToolCall, result: String) -> ToolCallRecord {
    ToolCallRecord {
        id: call.id.clone(),
        name: call.name.clone(),
        args: call.args_json.clone(),
        ok: false,
        refused: true,
        // A refusal was never executed, so there is no admitted content at all:
        // both projections carry the refusal notice (#134).
        result_live: result.clone(),
        result,
    }
}

pub(super) fn final_summary_request() -> serdes_ai::core::ModelRequest {
    let mut request = serdes_ai::core::ModelRequest::new();
    request.add_user_prompt(crate::agent::prompts::get("final"));
    request
}

/// Whether the turn loop, not the user, wrote this prompt.
pub(super) fn is_runtime_prompt(text: &str) -> bool {
    [
        crate::agent::prompts::get("final"),
        crate::agent::prompts::get("retry-short"),
        crate::agent::prompts::get("retry-tool"),
    ]
    .contains(&text)
}

impl super::CodingAgent {
    pub fn workspace_cap(&self) -> &crate::tools::WorkspaceCap {
        &self.workspace
    }
}

/// How the turn tells the model what its tool-call budget looks like: the
/// plain remaining count, a wrap-up nudge near the end, and a final-replies-only
/// notice once nothing is left. An unlimited budget stays silent.
pub(crate) fn budget_notice(budget: Option<usize>, used: usize) -> String {
    let Some(max) = budget else {
        return String::new();
    };
    let left = max.saturating_sub(used);
    if left == 0 {
        crate::agent::prompts::get("exhausted")
            .replace("{left}", &left.to_string())
            .replace("{max}", &max.to_string())
    } else if left <= 3 {
        crate::agent::prompts::get("low")
            .replace("{left}", &left.to_string())
            .replace("{max}", &max.to_string())
    } else {
        crate::agent::prompts::get("remaining")
            .replace("{left}", &left.to_string())
            .replace("{max}", &max.to_string())
    }
}

/// Split off the tool calls that no longer fit the budget. Returns the
/// refused tail; `fit` keeps only the executable prefix.
/// Refusal text for a discussion-policy call. The model learns the policy
/// from the result, not from a silent drop.
pub(super) fn tools_disabled_refusal() -> &'static str {
    "tool call refused: tools are disabled for this discussion"
}

pub(super) fn split_over_budget(
    budget: Option<usize>,
    usage: &super::TurnUsage,
    fit: &mut Vec<crate::adapter::ToolCall>,
) -> Vec<crate::adapter::ToolCall> {
    let Some(max) = budget else {
        return Vec::new();
    };
    let allowed = max.saturating_sub(usage.total_calls);
    if allowed >= fit.len() {
        return Vec::new();
    }
    fit.split_off(allowed)
}

/// A naming slip is a failed, charged call, not an uncharged budget refusal.
/// Never dispatch it; only advertise capabilities enabled for this turn.
pub(super) fn naming_failure(tools: &[crate::tools::ToolSpec], name: &str) -> String {
    let roster = tools
        .iter()
        .map(|spec| spec.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    format!("error: unknown or disabled tool {name}; available: {roster}")
}

/// Record a refusal for every over-budget call so the assistant's tool
/// message stays protocol-valid and the model learns why nothing ran.
pub(super) fn refuse_over_budget(
    budget: Option<usize>,
    attempt: &mut super::AttemptState,
    round: &mut super::RoundRecord,
    skipped: &[crate::adapter::ToolCall],
) {
    for call in skipped {
        let notice = budget_notice(budget, attempt.usage.total_calls);
        let text = format!("tool call refused: tool-call budget exhausted\n\n{notice}");
        round.calls.push(refused_call_record(call, text));
    }
}

impl CodingAgent {
    /// Sets the digest admission floor (issue 125) the session resolved.
    ///
    /// Validated exactly like the settings layer: a floor below the version-1 baseline
    /// would tighten the filter registry (refused in-session) and break `safe_window`'s
    /// strictly-under invariant, so it is a typed `Config` error here rather than a value
    /// that silently never digests.
    pub fn with_digest_size_floor(
        mut self,
        floor: usize,
    ) -> Result<CodingAgent, crate::agent::AgentError> {
        if floor < crate::context_ingress::filter::DEFAULT_DIGEST_SIZE_FLOOR {
            return Err(crate::agent::AgentError::new(
                crate::envelope::Code::Config,
                "digest-size-floor",
                format!(
                    "digest-size-floor ({floor}) must be at least the baseline floor ({})",
                    crate::context_ingress::filter::DEFAULT_DIGEST_SIZE_FLOOR
                ),
            ));
        }
        self.digest_size_floor = floor;
        Ok(self)
    }
}

impl super::CodingAgent {
    /// Persist a terminal failure and surface it as an [`AgentError`]. The message is
    /// scrubbed first (every accepted secret and credential path), then bounded to
    /// [`crate::redact::MAX_ERROR_TEXT_BYTES`] at a UTF-8 boundary with the
    /// explicit `[truncated]` marker; that bounded scrubbed text is what the
    /// session fail and the CLI JSON both receive, so a huge provider body must leave a
    /// terminal failed lifecycle and retain the model exit code, never become
    /// session-persist. A persistence failure is never discarded: it becomes a
    /// session error that still carries the original scrubbed bounded message.
    pub(super) fn dead(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        key: &'static str,
        message: &str,
        rounds: &[RoundRecord],
    ) -> AgentError {
        self.dead_coded(
            store,
            reserved,
            crate::envelope::Code::Model,
            key,
            message,
            rounds,
        )
    }

    /// [`Self::dead`] for failures that already carry their own classification:
    /// the terminal record keeps the failing error's code and key instead of
    /// reclassifying every setup failure as a model failure.
    pub(super) fn dead_coded(
        &self,
        _store: &SessionStore,
        _reserved: &ReservedRequest,
        code: crate::envelope::Code,
        key: &'static str,
        message: &str,
        _rounds: &[RoundRecord],
    ) -> AgentError {
        let bounded = crate::redact::scrub_and_bound(message, &self.secrets);
        // The outer turn closes once, after collecting its terminal observations.
        AgentError::new(code, key, bounded)
    }
}

#[cfg(test)]
mod shell_policy_tests {
    use super::*;

    #[test]
    fn parsed_astramedium_projects_to_agent_executor() {
        let profile = crate::profile::parse_profile_value(
            &serde_json::from_str(include_str!(
                "../../tests/fixtures/task-profile/astramedium.json"
            ))
            .unwrap(),
            "astramedium",
        )
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut agent = CodingAgent::new_with_backend(
            Box::new(crate::agent::tests::MockBackend::new(vec![])),
            root.path(),
            true,
        )
        .unwrap();
        agent.shell_timeouts = profile.ephemeral.shell_timeouts;
        let config = agent.tools_config(true).unwrap();
        assert_eq!(
            config.shell.timeouts.default,
            Some(std::time::Duration::from_secs(2700))
        );
        assert_eq!(config.shell.timeouts.maximum, None);
        assert!(config.shell.allow_shell);
        assert_eq!(profile.ephemeral.timeout_ms, None);
    }
}
