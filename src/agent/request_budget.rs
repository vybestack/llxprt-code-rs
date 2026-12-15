//! Request-budget constants, estimator helpers, and their tests for the agent loop.
//!
//! The shared per-turn byte and round caps now live in `crate::limits`; the same bounds
//! the session validator enforces on persisted transcripts. This module owns the free
//! estimator helpers and framing overhead constants below, which estimate the complete
//! outgoing request and materialized history so an over-budget turn is refused before the
//! backend call. Every accumulator here uses saturated arithmetic so an oversized request
//! or history can never wrap a smaller value.

pub(super) mod baseline;
pub mod calibration;
#[cfg(test)]
mod wire_tests;
use super::LlmResult;
/// Bounded framing overhead (bytes) folded into the conservative preflight estimate for
/// the **complete** outgoing request on top of the message parts: the model identifier
/// (capped at [`crate::profile::MAX_MODEL_NAME_BYTES`]), the full
/// chat-completions route (base URL capped at
/// [`crate::redact::MAX_ENDPOINT_BYTES`] plus the route suffix), the serialized
/// provider-settings fields, and the HTTP/JSON request framing. Every value here is
/// bounded by a fixed over-count; the live values are never echoed.
pub const REQUEST_FIXED_OVERHEAD_BYTES: usize = 8192;
/// Per-request overhead: the role wrapper, preserved call/turn ids, and JSON framing.
pub const PER_REQUEST_OVERHEAD_BYTES: usize = 512;
/// Per-part overhead: the part role/id and JSON framing.
pub const PER_PART_OVERHEAD_BYTES: usize = 128;

/// The aggregate raw tool-call argument bytes in one round (the bytes that would be
/// persisted as the round's tool calls and materialized back into the next request).
pub fn turn_args_bytes(result: &LlmResult) -> usize {
    result.calls.iter().map(|c| c.args_json.len()).sum()
}

/// A conservative per-request byte budget for the *materialized* history the model
/// sees, derived from the profile's `context-limit` at 3 bytes per configured token.
/// This is a memory/request-size heuristic, not a tokenizer or a guarantee that a provider
/// will accept the request. `None` falls back to a fixed cap so
/// memory stays bounded even without a profile.
pub fn materialization_budget(context_limit: Option<u64>) -> usize {
    match context_limit {
        Some(n) if n > 0 => (n as usize).saturating_mul(3).min(512 * 1024 * 1024),
        _ => 32 * 1024 * 1024,
    }
}

/// Whether materialized history is worth checking (it only grows across turns).
pub fn history_needs_check(history: &[crate::session::HistoryTurn]) -> bool {
    !history.is_empty()
}

/// Whether the materialized history is inside the byte budget.
pub fn history_within(history: &crate::session::HistoryCursor, budget: usize) -> bool {
    estimate_history_bytes(history) <= budget
}

/// Estimate materialized history from the byte totals recorded while rounds were committed.
pub fn estimate_history_bytes(history: &crate::session::HistoryCursor) -> usize {
    history.iter().fold(0usize, |bytes, turn| {
        bytes
            .saturating_add(turn.prompt.len())
            .saturating_add(turn.summary.len())
            .saturating_add(turn.assistant_bytes)
            .saturating_add(turn.argument_bytes)
            .saturating_add(turn.result_bytes)
            .saturating_add(16 * 1024)
    })
}

/// A conservative estimate of the *complete* outgoing request: every serialized part of
/// every `serdes_ai::core::ModelRequest` plus the model identifier, the route, the
/// provider-settings fields, and bounded framing/role/id overhead. This is a byte
/// estimate of `serde_json`-serialized parts alongside the fixed overhead constants, so
/// it is always a conservative over-count of the transport payload plus serialization
/// overhead, and the accumulator uses saturated arithmetic so an oversized request can
/// never wrap a smaller value.
struct ByteCounter(usize);

impl std::io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serialized_len(value: &impl serde::Serialize) -> usize {
    let mut counter = ByteCounter(0);
    if serde_json::to_writer(&mut counter, value).is_ok() {
        counter.0
    } else {
        0
    }
}

pub fn estimate_request_bytes(requests: &[serdes_ai::core::ModelRequest]) -> usize {
    requests
        .iter()
        .fold(REQUEST_FIXED_OVERHEAD_BYTES, |n, request| {
            n.saturating_add(estimate_one_request(request))
        })
}

pub(super) fn estimate_one_request(request: &serdes_ai::core::ModelRequest) -> usize {
    request
        .parts
        .iter()
        .fold(PER_REQUEST_OVERHEAD_BYTES, |n, part| {
            n.saturating_add(PER_PART_OVERHEAD_BYTES)
                .saturating_add(serialized_len(part))
        })
}

/// Whether the complete outgoing request (parts + tool schemas) is over the conservative
/// context budget, so it is refused before the backend call rather than sent over budget.
pub fn round_budget_exceeded(
    requests: &[serdes_ai::core::ModelRequest],
    tools: &[crate::tools::ToolSpec],
    context_limit: Option<u64>,
) -> bool {
    super::over_limit::request_total_bytes(requests, tools) > materialization_budget(context_limit)
}

/// The conservative refusal message for an over-budget outgoing request.
pub fn context_exceeded_message(
    requests: &[serdes_ai::core::ModelRequest],
    tools: &[crate::tools::ToolSpec],
    context_limit: Option<u64>,
) -> String {
    context_exceeded_total(
        estimate_request_bytes(requests)
            .saturating_add(crate::adapter::estimate_tool_schema_bytes(tools)),
        context_limit,
    )
}

/// [`context_exceeded_message`] for an estimate already computed.
pub fn context_exceeded_total(total: usize, context_limit: Option<u64>) -> String {
    let budget = materialization_budget(context_limit);
    match context_limit {
        Some(n) => format!(
            "the estimated complete outgoing request would be {total} bytes, over the configured context-limit of {n} tokens ({budget}-byte heuristic guard); no request is sent"
        ),
        None => format!(
            "the estimated complete outgoing request would be {total} bytes, over the {budget} byte context budget; no request is sent"
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::{system_request, user_request};

    fn materialized_request_fixture(
        prompt: &str,
    ) -> (
        Vec<serdes_ai::core::ModelRequest>,
        Vec<crate::tools::ToolSpec>,
    ) {
        let system =
            crate::agent::coding_system_prompt(std::env::temp_dir().as_path(), "", false, None);
        (
            vec![system_request(&system), user_request(prompt)],
            crate::tools::tool_specs(false),
        )
    }

    /// The complete-request preflight includes the fixed overhead (model id, route,
    /// provider settings, framing) so a request of only part bytes can still trip the
    /// conservative budget gate; it is refused before any backend call.
    #[test]
    fn estimate_request_bytes_includes_fixed_overhead() {
        let (reqs, tools) = materialized_request_fixture("a");
        let est = estimate_request_bytes(&reqs);
        assert!(est > 256);
        assert!(
            round_budget_exceeded(&reqs, &tools, Some(10)),
            "a tiny context budget must refuse the complete request"
        );
        assert!(
            !round_budget_exceeded(&reqs, &tools, None),
            "the default 32MiB budget still accepts a one-prompt request"
        );
        assert_eq!(REQUEST_FIXED_OVERHEAD_BYTES, 8192);
        assert_eq!(
            REQUEST_FIXED_OVERHEAD_BYTES,
            crate::redact::MAX_ERROR_TEXT_BYTES
        );
        assert_eq!(crate::redact::TRUNCATION_MARKER, "[truncated]");
    }

    #[test]
    fn exact_materialized_request_budget_is_inclusive() {
        let mut prompt = String::from("boundary");
        let (requests, tools, total) = loop {
            let (requests, tools) = materialized_request_fixture(&prompt);
            let total = estimate_request_bytes(&requests)
                .saturating_add(crate::adapter::estimate_tool_schema_bytes(&tools));
            if total.checked_rem(3) == Some(0) {
                break (requests, tools, total);
            }
            prompt.push('x');
        };
        let exact_tokens = u64::try_from(total / 3).unwrap();
        assert!(!round_budget_exceeded(
            &requests,
            &tools,
            Some(exact_tokens)
        ));
        assert!(round_budget_exceeded(
            &requests,
            &tools,
            Some(exact_tokens - 1)
        ));
    }

    #[test]
    fn omitting_the_system_prompt_changes_a_budget_decision() {
        let (requests, tools) = materialized_request_fixture("a");
        let incomplete = vec![user_request("a")];
        let incomplete_total = estimate_request_bytes(&incomplete)
            .saturating_add(crate::adapter::estimate_tool_schema_bytes(&tools));
        let fixture_tokens = u64::try_from(incomplete_total.div_ceil(3)).unwrap();
        assert!(!round_budget_exceeded(
            &incomplete,
            &tools,
            Some(fixture_tokens)
        ));
        assert!(round_budget_exceeded(
            &requests,
            &tools,
            Some(fixture_tokens)
        ));
    }

    /// A giant prompt request stays over the complete-request budget: the saturated
    /// estimate cannot wrap to a smaller total, so an over-cap complete request is refused
    /// before any backend call. (A single small request stays *under* the default 32 MiB
    /// budget regardless of the 8192-byte fixed overhead.)
    #[test]
    fn estimate_request_bytes_saturates_and_refuses_oversized() {
        let (reqs, tools) = materialized_request_fixture(&"x".repeat(16 * 1024 * 1024));
        assert!(estimate_request_bytes(&reqs) > 16 * 1024 * 1024);
        assert!(
            round_budget_exceeded(&reqs, &tools, Some(7)),
            "the configured 7-token context-limit (a 21-byte budget) has a tiny byte budget and so refuses a 16 MiB request"
        );
        let (tiny, tiny_tools) = materialized_request_fixture("a");
        let _ = estimate_request_bytes(&tiny);
        assert!(
            !round_budget_exceeded(&tiny, &tiny_tools, None),
            "a single small request stays under the default budget"
        );
    }

    #[test]
    fn oversized_history_is_outside_the_budget() {
        let huge = crate::session::HistoryTurn {
            turn: 1,
            attempt: 1,
            branch_id: "b1".into(),
            prompt: "x".repeat(1_000),
            round_count: 0,
            assistant_bytes: 0,
            argument_bytes: 0,
            result_bytes: 0,
            summary: String::new(),
        };
        let history = crate::session::HistoryCursor::new(vec![huge]);
        assert!(history_needs_check(&history));
        assert!(!history_within(&history, 10));
        assert!(history_within(&history, 10 * 1024 * 1024));
        assert!(!history_needs_check(&[]));
    }

    #[test]
    fn saved_prefix_first_call_estimates_history_without_archive_decodes() {
        let history = crate::session::HistoryCursor::new(vec![crate::session::HistoryTurn {
            turn: 1,
            attempt: 1,
            branch_id: "b1".into(),
            prompt: "prompt".into(),
            round_count: 3,
            assistant_bytes: 12,
            argument_bytes: 7,
            result_bytes: 9,
            summary: "summary".into(),
        }]);

        assert_eq!(
            estimate_history_bytes(&history),
            "prompt".len() + "summary".len() + 12 + 7 + 9 + 16 * 1024
        );
    }

    #[test]
    fn model_response_cap_is_a_positive_bound() {
        assert_ne!(crate::limits::MAX_RESPONSE_BYTES, 0);
    }
}
