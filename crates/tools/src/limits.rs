//! Bounds and name-safety rules shared by the tools crate.
//!
//! `MAX_TURN_OUTPUT_BYTES` is the host's turn output cap; the tools crate
//! uses it as the default tool output bound so both sides agree without a
//! host dependency. The host re-exports it from `crate::limits`.

/// Default aggregate output cap for one turn's tool results.
pub const MAX_TURN_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Baseline bulk-evidence admission floor: the default of the `digest-size-floor`
/// setting. The host re-exports it from `crate::context_ingress::filter`.
pub const DEFAULT_DIGEST_SIZE_FLOOR: usize = 1024;

/// Names are nonempty ASCII protocol identifiers, not commands, paths, or
/// invocation frames.
pub fn is_safe_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}
