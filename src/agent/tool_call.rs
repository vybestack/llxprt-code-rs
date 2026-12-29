pub(super) struct ToolExecutionContext<'a> {
    pub(super) config: &'a crate::tools::ToolConfig,
    pub(super) store: &'a crate::session::SessionStore,
    pub(super) reserved: &'a crate::session::ReservedRequest,
    pub(super) direct_executor: &'a crate::tools::DirectExecutor<'a>,
}

/// The vendored model error's Display wording is the stable provider verdict.
pub(super) fn is_context_limit_error(message: &str) -> bool {
    message.contains("context length exceeded")
}

/// Per-call failure kinds that keep the caller's error codes intact.
pub(super) enum ToolCallFailure {
    Session(crate::session::StoreError),
    Invalid(String),
    OutputCap,
    OutputExhausted,
    /// Container execution evidence was lost: fail the turn with
    /// `container-interrupted`, never convert it into a tool result.
    Interrupted(String),
    /// The turn deadline cancelled a container call.
    TurnTime,
}
