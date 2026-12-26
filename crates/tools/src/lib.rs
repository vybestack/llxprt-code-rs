//! Shared local tools execution library.
//!
//! This crate owns the single tool catalogue (`list_directory`, `read_file`,
//! `search_file_content`, `write_file`, `replace`, `run_shell_command`), the
//! descriptor-relative [`WorkspaceCap`], write locking, atomic publication,
//! conflict checks, search/read bounds, and the bounded subprocess runner.
//! It has no model, registry, harness, settings, or session dependencies:
//! the host and the Linux worker both link it.
//!
//! Execution entry points take a retained root and per-call bounds. The
//! [`Executor`] seam separates admission (host) from execution (this crate):
//! [`DirectExecutor`] executes in-process; a future worker attachment
//! executes the same [`AdmittedCall`] over the wire.

pub mod digest;
pub mod executor;
pub mod limits;
pub mod output_limits;
pub mod process;
pub mod read_window;
pub mod tools;

pub use executor::{AdmittedCall, DirectExecutor, ExecutionLost, Executor, ToolOutcome};
pub use tools::{
    execute_tool, execute_tool_with_limit, is_known_tool_name, is_safe_tool_name, known_tool,
    open_regular_os_at, open_root, tool_specs, ShellConfig, ShellTimeoutPolicy, ToolConfig,
    ToolSpec, WorkspaceCap, TOOL_CATALOGUE,
};
