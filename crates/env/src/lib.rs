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
pub use llxprt_env_primitives::lease;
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

/// Tool names are owned by the shared execution crate so the manager and
/// agent cannot accept different grant catalogues.
pub fn is_known_tool(name: &str) -> bool {
    llxprt_tools::is_known_tool_name(name)
}
