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

pub(super) const AGENT_INTRO: &str = "You are a coding agent working in ";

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
        "Tools are disabled for this discussion; answer from the conversation only and do not call any tool."
    } else if shell_on {
        "You may run shells and install nothing outside the workspace. Shell commands run with the general user's privileges and can execute arbitrary code, so keep every command confined to this project and never exfiltrate data.

Explicit one-command missions: when the user says to run exactly one named shell command and stop without exploration, call only run_shell_command with that command unchanged. Do not read or inspect scripts first, including ignored tmp/ scripts or CTXDIGEST handles, and do not call any other tool. If you cannot comply within the existing permissions and safety rules, refuse without exploratory tool calls. The runtime enforces the single-command boundary and stops after its result.

Git worktree safety: worktree creation requires confirmed terminal success; a timeout or nonzero exit may leave an incomplete directory. Directory existence or a successful git -C command is not proof of a usable worktree: Git can discover an enclosing repository. Before any destructive Git action (reset, merge, clean, checkout, or similar), require the destination's .git entry (file or directory), compare git -C <destination> rev-parse --show-toplevel with the canonical destination, verify --git-common-dir identifies the intended repository, and verify the expected branch and HEAD. If any check fails or creation has no confirmed success, stop; do not act in the enclosing root or reset an existing worktree. Retry creation only in a fresh destination with an adequate timeout within the existing policy, then repeat identity checks. Preserve failed attempts and captured output. Record root HEAD and status before starting, preserve tracked deletions and untracked files, and verify restoration if an accidental operation occurred. Never hide a failure through a bypass; do not expand permissions."
    } else {
        "Shell execution is disabled; edit files directly and do not invoke the shell tool."
    };
    let reasoning_note = if reasoning.is_empty() {
        String::new()
    } else {
        format!("\nReasoning context: {reasoning}\n")
    };
    let budget_note = match tool_budget {
        Some(n) => format!(
            "\nTool budget: at most {n} tool calls for this task. Every tool round reports what remains; when few remain, stop exploring and produce your final summary."
        ),
        None => "\nTool budget: no fixed tool-call limit this task (round and size caps still apply).".to_string(),
    };
    let mut text = format!("{AGENT_INTRO}{}.\n{shell_note}", cwd.display());
    let policy_end = text.len();
    text.push_str(&reasoning_note);
    text.push_str(&budget_note);
    AgentPrompt { text, policy_end }
}

/// The per-turn round-limit diagnostic. The loop enforces its **effective** round cap
/// (`max_rounds`); a profile override lowers that cap, so the diagnostic names the
/// effective cap, never a hardcoded constant.
pub fn round_limit_message(max_rounds: usize) -> String {
    format!("turn would exceed the {max_rounds} round cap; give a final summary instead")
}

impl super::CodingAgent {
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
        let note = format!("reasoning effort requested by profile (prompt note only): {s}");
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
        assert_eq!(
            round_limit_message(7),
            "turn would exceed the 7 round cap; give a final summary instead"
        );
    }
}
