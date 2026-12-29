//! Host admission seam for tool execution.
//!
//! The host validates a model call, admits it, and hands the executor an
//! [`AdmittedCall`] carrying only the tool name, validated argument object,
//! derived result byte allowance, optional shell byte allowance, timeout,
//! and read-window hint. The executor returns a bounded UTF-8
//! [`ToolOutcome`] or a distinct [`ExecutionLost`] when execution evidence
//! itself is lost (as opposed to the tool reporting `ok: false`).
//!
//! [`DirectExecutor`] is the local path: it executes in-process through the
//! shared [`crate::tools::execute_tool_with_limit`] with no pipes, frames,
//! or runtime probes. A worker attachment (issue #462+) implements the same
//! trait over the wire.

use serde_json::Value;

use crate::tools::{execute_tool_with_limit, ToolConfig};

/// A host-admitted tool call, ready for execution.
///
/// Only the host constructs this type; executors consume it. Argument
/// objects are validated JSON objects, never raw model bytes.
#[derive(Debug, Clone)]
pub struct AdmittedCall<'a> {
    /// Registered tool name (already gated by `known_tool`).
    pub name: &'a str,
    /// Validated argument object.
    pub args: Value,
    /// Derived result byte allowance for this call.
    pub result_cap: usize,
    /// Optional shell byte allowance (shell calls only).
    pub shell_cap: Option<usize>,
    /// Optional execution timeout in seconds (`None` = the configured
    /// shell timeout policy applies).
    pub timeout_seconds: Option<u64>,
    /// Read-window hint for `read_file` (bytes), when the host derived one.
    pub read_hint: Option<usize>,
}

/// The bounded result of one admitted call. `ok` distinguishes a tool
/// failure (still a result) from a successful call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolOutcome {
    pub ok: bool,
    pub text: String,
}

/// Loss of execution evidence: the executor could not establish what the
/// tool did. This is distinct from a tool returning `ok: false` and ends
/// dispatch rather than producing a result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExecutionLost {
    /// The executor itself failed (e.g. its retained root was lost).
    #[error("execution lost: {0}")]
    Executor(String),
    /// The execution channel was lost mid-call.
    #[error("execution channel lost")]
    ChannelLost,
}

/// Executes admitted calls. Implementations must return bounded UTF-8 text
/// or [`ExecutionLost`]; they never serialize, journal, or decide admission.
pub trait Executor {
    fn execute(&self, call: AdmittedCall<'_>) -> Result<ToolOutcome, ExecutionLost>;
}

/// In-process executor over the shared tools catalogue.
///
/// Wraps a [`ToolConfig`] bound to a retained [`crate::tools::WorkspaceCap`]
/// and executes through `execute_tool_with_limit`. No tool IPC, registry
/// lookup, helper process, or runtime probe is involved.
pub struct DirectExecutor<'a> {
    config: &'a ToolConfig,
}

impl<'a> DirectExecutor<'a> {
    pub fn new(config: &'a ToolConfig) -> DirectExecutor<'a> {
        DirectExecutor { config }
    }
}

impl Executor for DirectExecutor<'_> {
    fn execute(&self, call: AdmittedCall<'_>) -> Result<ToolOutcome, ExecutionLost> {
        let body_budget = call.result_cap.min(self.config.max_output_bytes);
        let (ok, text) = execute_tool_with_limit(
            std::path::Path::new("."),
            call.name,
            call.args,
            self.config,
            body_budget,
        );
        Ok(ToolOutcome { ok, text })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::tools::{ShellConfig, ShellTimeoutPolicy, ToolConfig, WorkspaceCap};
    use serde_json::json;

    fn test_config(dir: &std::path::Path) -> ToolConfig {
        let ws = WorkspaceCap::open(dir).unwrap();
        ToolConfig {
            ws,
            max_output_bytes: 4096,
            digest_size_floor: 1024,
            shell: ShellConfig {
                max_shell_output: 4096,
                timeouts: ShellTimeoutPolicy::default(),
                allow_shell: true,
                guest_env: Vec::new(),
            },
        }
    }

    #[test]
    fn direct_executor_reads_and_writes_a_real_tree() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note"), "red").unwrap();
        let config = test_config(dir.path());
        let executor = DirectExecutor::new(&config);
        let outcome = executor
            .execute(AdmittedCall {
                name: "read_file",
                args: json!({"path": "note"}),
                result_cap: 4096,
                shell_cap: None,
                timeout_seconds: None,
                read_hint: None,
            })
            .unwrap();
        assert!(outcome.ok);
        assert!(outcome.text.contains("red"));
        let outcome = executor
            .execute(AdmittedCall {
                name: "write_file",
                args: json!({"path": "sixth.txt", "content": "six"}),
                result_cap: 4096,
                shell_cap: None,
                timeout_seconds: None,
                read_hint: None,
            })
            .unwrap();
        assert!(outcome.ok);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sixth.txt")).unwrap(),
            "six"
        );
    }
}
