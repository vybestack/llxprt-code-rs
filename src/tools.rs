//! Host path for the shared tools library (issue #461).
//!
//! The tool catalogue, `WorkspaceCap`, execution entry points, and the
//! executor seam live in the `llxprt-tools` crate (`crates/tools`); this
//! module re-exports them at `crate::tools::*`.

pub use llxprt_tools::*;

#[cfg(test)]
mod tests;
