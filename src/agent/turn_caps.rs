//! Request, round and aggregate per-turn caps. Each refusal is a typed terminal failure
//! recorded on the branch before the next side effect runs.
use super::*;

impl Turn<'_> {
    pub(super) fn check_request_budget(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        requests: &History,
        tools: &[crate::tools::ToolSpec],
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        if requests.over_budget(tools, self.context_limit) {
            return Err(self.dead(
                store,
                reserved,
                "context-limit",
                &requests.exceeded_message(tools, self.context_limit),
                rounds,
            ));
        }
        Ok(())
    }
    pub(super) fn check_round_limit(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        if rounds.len() + 1 > self.max_rounds {
            return Err(self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                &round_limit_message(self.max_rounds),
                rounds,
            ));
        }
        Ok(())
    }

    pub(super) fn enforce_usage(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
        usage: &TurnUsage,
    ) -> Result<(), AgentError> {
        self.enforce_turn_caps(
            usage.assistant_bytes,
            usage.args_bytes,
            usage.output_bytes,
            store,
            reserved,
            rounds,
        )
    }

    pub(super) fn check_finish(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        result: &LlmResult,
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        match finish_check(result) {
            Ok(()) => Ok(()),
            Err(e) => Err(self.dead(store, reserved, "finish-reason", &e, rounds)),
        }
    }

    /// Enforce the aggregate per-turn caps for the whole attempt so far: combined assistant
    /// text (including a forced final summary), raw tool-call arguments, and tool-output
    /// bytes. Checked before every checkpoint and before every model call, and the forced
    /// response is folded into the assistant total and re-asserted before the finalize, so
    /// the cumulative sizes across every round (ordinary and final) all count, not just one
    /// oversized individual round. An over-cap attempt is a typed terminal failure. The
    /// round cap is enforced separately at the top of the loop, before any side effect of
    /// the next round runs.
    pub(super) fn enforce_turn_caps(
        &self,
        assistant_bytes: usize,
        args_bytes: usize,
        output_bytes: usize,
        store: &SessionStore,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        if assistant_bytes > MAX_TURN_ASSISTANT_BYTES {
            return Err(self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                &format!(
                    "turn assistant content would exceed the {MAX_TURN_ASSISTANT_BYTES} byte cap",
                ),
                rounds,
            ));
        }
        if args_bytes > MAX_TURN_ARGS_BYTES {
            return Err(self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                &format!(
                    "turn tool-call arguments would exceed the {MAX_TURN_ARGS_BYTES} byte cap",
                ),
                rounds,
            ));
        }
        if output_bytes > self.output_caps.turn {
            return Err(self.dead_coded(
                store,
                reserved,
                crate::envelope::Code::Turn,
                "turn-budget",
                &format!(
                    "turn tool output would exceed the {} byte cap",
                    self.output_caps.turn
                ),
                rounds,
            ));
        }
        Ok(())
    }
}
