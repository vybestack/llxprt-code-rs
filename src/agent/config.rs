use super::{CodingAgent, OutputCaps};

/// Build the coding-agent system prompt.
///
/// The head stays byte-stable within a configuration. A policy change needs a checkpoint.
/// Never include timestamps, request IDs, remaining budgets, or per-round data.
/// The compiled HTTP prefix tests guard this together with tool serialization.
pub fn coding_system_prompt(
    cwd: &std::path::Path,
    reasoning: &str,
    shell_on: bool,
    tool_budget: Option<usize>,
) -> String {
    agent_prompt(cwd, reasoning, shell_on, tool_budget).text
}

pub(crate) struct AgentPrompt {
    pub text: String,
    policy_end: usize,
}

impl AgentPrompt {
    /// Retain the exact cached head across restarts with the same permissions,
    /// even if a later turn uses a different nonzero call limit.
    pub(super) fn same_policy(&self, saved: &str) -> bool {
        saved.starts_with(&self.text[..self.policy_end])
    }
}

pub(crate) fn agent_prompt(
    cwd: &std::path::Path,
    reasoning: &str,
    shell_on: bool,
    tool_budget: Option<usize>,
) -> AgentPrompt {
    let shell_note = if tool_budget == Some(0) {
        crate::agent::prompts::get("no-tools")
    } else if shell_on {
        crate::agent::prompts::get("shell")
    } else {
        crate::agent::prompts::get("no-shell")
    };
    use super::prompts::get;
    let mut text = get("system").replace("{cwd}", &cwd.display().to_string());
    text.push('\n');
    text.push_str(shell_note);
    let policy_end = text.len();
    if !reasoning.is_empty() {
        text.push_str(&get("reasoning").replace("{reasoning}", reasoning));
    }
    match tool_budget {
        Some(n) => text.push_str(&get("budget").replace("{n}", &n.to_string())),
        None => text.push_str(get("unlimited")),
    }
    AgentPrompt { text, policy_end }
}

/// The per-turn round-limit diagnostic. The loop enforces its **effective** round cap
/// (`max_rounds`); a profile override lowers that cap, so the diagnostic names the
/// effective cap, never a hardcoded constant.
pub fn round_limit_message(max_rounds: usize) -> String {
    format!("turn would exceed the {max_rounds} round cap")
}

impl super::CodingAgent {
    /// Override the outbound model-request timeout (`None` = backend default).
    pub fn with_request_timeout(mut self, timeout: Option<std::time::Duration>) -> CodingAgent {
        self.request_timeout = timeout;
        self
    }

    /// Attach the optional process-memory event sink.
    pub fn with_profiler(
        mut self,
        profiler: Option<crate::memory_profile::Profiler>,
    ) -> CodingAgent {
        self.profiler = profiler;
        self
    }

    /// Attach the independent, explicitly requested cache-observation file.
    pub(crate) fn with_cache_output(mut self, output: Option<crate::cache_output::Output>) -> Self {
        self.cache_output = output;
        self
    }

    /// Attach explicit secret values this agent must scrub from provider error text before
    /// any CLI output, stderr, or session persistence. The values live only on this agent; there
    /// is no process-global secret state, so nothing can leak across requests or tests.
    pub fn with_secrets(mut self, secrets: Vec<String>) -> CodingAgent {
        self.secrets = secrets;
        self
    }

    /// Discussion turns: advertise no tools and refuse every call at execution.
    pub fn with_tools_disabled(mut self, disabled: bool) -> Self {
        self.tools_disabled = disabled;
        self
    }

    pub fn with_unattended(mut self, unattended: bool) -> Self {
        self.unattended = unattended;
        self
    }

    /// Propose a checkpoint through the same compactor and governor as pressure
    /// recovery. No eligible reduction means no cut (not a timer or rewrite).
    pub fn with_checkpoint_request(mut self) -> Self {
        self.checkpoint_requested = true;
        self
    }

    /// Override the agent's conservative per-request context budget (tests drive budget
    /// enforcement with an explicit token budget instead of a profile).
    pub fn with_context_limit(mut self, context_limit: Option<u64>) -> CodingAgent {
        self.context_limit = context_limit;
        self
    }

    /// Override the per-turn round cap (tests drive round-cap enforcement with explicit
    /// budgets instead of the uncapped default).
    pub fn with_max_rounds(mut self, max_rounds: usize) -> CodingAgent {
        self.max_rounds = max_rounds;
        self
    }

    /// Override the resolved per-prompt tool-call budget (`None` = unlimited).
    pub fn with_max_tool_calls(mut self, max_tool_calls: Option<usize>) -> CodingAgent {
        self.max_tool_calls = max_tool_calls;
        self
    }

    /// Override the wall-clock turn budget (`None` = no time limit).
    pub fn with_turn_time(mut self, budget: Option<std::time::Duration>) -> CodingAgent {
        self.turn_time_budget = budget;
        self
    }

    /// Set validated profile shell timeouts. Both remain finite and the parser
    /// guarantees the default does not exceed the per-command ceiling.
    pub fn with_shell_timeouts(
        mut self,
        default_timeout: std::time::Duration,
        max_timeout: std::time::Duration,
    ) -> CodingAgent {
        self.shell_timeouts = crate::tools::ShellTimeoutPolicy {
            default: Some(default_timeout),
            maximum: Some(max_timeout),
        };
        self
    }

    /// Override the resolved output caps (issue 77): per-result shell/tool caps and the
    /// aggregate per-turn tool-output bound enforced by the turn loop.
    pub fn with_output_caps(mut self, caps: OutputCaps) -> CodingAgent {
        self.output_caps = caps;
        self
    }

    /// The resolved output caps this agent enforces.
    pub fn output_caps(&self) -> OutputCaps {
        self.output_caps
    }

    /// Build the tool configuration from the resolved output and shell-timeout policy.
    pub(super) fn tools_config(&self, shell_on: bool) -> Result<crate::tools::ToolConfig, String> {
        Ok(crate::tools::ToolConfig {
            ws: self.workspace.try_clone()?,
            max_output_bytes: self.output_caps.tool,
            digest_size_floor: self.digest_size_floor,
            shell: crate::tools::ShellConfig {
                max_shell_output: self.output_caps.shell,
                timeouts: self.shell_timeouts,
                allow_shell: shell_on,
                guest_env: Vec::new(),
            },
        })
    }

    /// Reason-effort (or other request-side) profile notes to append to the system
    /// prompt. This is a text note about the author's intent; the transport never
    /// forwards a reasoning field. The note is bounded (a profile value is capped at
    /// [`crate::redact::MAX_PROMPT_NOTE_BYTES`] and the accumulated prompt text
    /// carries its own documented cap in [`crate::redact::PROMPT_NOTE_CAP_MESSAGE`]).
    pub fn prompt_reason_note(profile: &crate::profile::Profile) -> Option<String> {
        let s = profile
            .ephemeral
            .prompt_notes
            .get("reasoning:reasoning.effort")?;
        let note = crate::agent::prompts::get("effort").replace("{s}", s);
        if note.len() > crate::redact::MAX_PROMPT_NOTE_BYTES {
            return Some(crate::redact::PROMPT_NOTE_CAP_MESSAGE.to_string());
        }
        Some(note)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_prompt_requires_terminal_success_and_exact_worktree_identity() {
        let prompt = coding_system_prompt(std::path::Path::new("/workspace"), "", true, Some(16));
        for required in [
            "confirmed terminal success",
            "Git can discover an enclosing repository",
            ".git entry (file or directory)",
            "git -C <destination> rev-parse --show-toplevel",
            "canonical destination",
            "--git-common-dir",
            "expected branch and HEAD",
            "reset, merge, clean, checkout",
            "Preserve failed attempts",
            "tracked deletions and untracked files",
            "do not expand permissions",
        ] {
            assert!(prompt.contains(required), "missing {required}: {prompt}");
        }
        let disabled =
            coding_system_prompt(std::path::Path::new("/workspace"), "", false, Some(16));
        assert!(!disabled.contains("git -C"));
        assert!(disabled.contains("Shell execution is disabled"));
    }

    #[test]
    fn round_limit_message_names_the_effective_cap() {
        assert_eq!(round_limit_message(7), "turn would exceed the 7 round cap");
    }
}
