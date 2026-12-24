//! `llxprt-env` manager library: registry, runtime adapters, isolation
//! verification, mount/layer/recipe validation and lifecycle.
//!
//! The helper is the sole writer of the account registry and the only code
//! that knows Docker/Podman command syntax. All runtime interaction goes
//! through argument vectors with a cleared client environment.

pub mod attach;
pub mod error;
pub mod isolation;
pub mod layers;
pub mod lifecycle;
pub mod mounts;
pub mod recipe;
pub mod record;
pub mod registry;
pub mod runtime;

pub use error::EnvError;
pub use recipe::CreateRequest;
pub use record::{Limits, MountRecord, Record};

pub use llxprt_tool_wire::PROTOCOL_VERSION;
pub const TOOLS: &[&str] = &[
    "list_directory",
    "read_file",
    "search_file_content",
    "write_file",
    "replace",
    "run_shell_command",
];

pub fn is_known_tool(name: &str) -> bool {
    TOOLS.contains(&name)
}
