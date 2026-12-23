//! Chooses which messages a compression keeps and which the model summarizes.
use serdes_ai::core::{ModelRequest, ModelRequestPart, ModelResponsePart};
use std::ops::Range;

/// Completed turns that stay in the context with their real tool calls.
const KEEP_TURNS: usize = 2;
/// Marks the message that carries the model-written summary.
/// The Anthropic adapter also reads it to cache a system prompt that has a summary.
pub(super) const SUMMARY_REF: &str = "context-checkpoint";

/// `keep[i]` is true when message `i` is carried over as it is. The rest is summarized.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Plan {
    pub(super) keep: Vec<bool>,
}

pub(super) fn is_summary(request: &ModelRequest) -> bool {
    matches!(request.parts.as_slice(), [ModelRequestPart::SystemPrompt(p)]
        if p.dynamic_ref.as_deref() == Some(SUMMARY_REF))
}

/// A prompt the user wrote, as opposed to one the turn loop adds.
pub(super) fn is_user_turn(request: &ModelRequest) -> bool {
    matches!(request.parts.as_slice(), [ModelRequestPart::UserPrompt(p)]
        if p.content.as_text().is_none_or(|text| !crate::agent::is_runtime_prompt(text)))
}

fn has_calls(request: &ModelRequest) -> bool {
    request.parts.iter().any(|part| {
        matches!(part, ModelRequestPart::ModelResponse(response)
            if response.parts.iter().any(|part| matches!(part, ModelResponsePart::ToolCall(_))))
    })
}

fn is_tool_return(request: &ModelRequest) -> bool {
    !request.parts.is_empty()
        && request
            .parts
            .iter()
            .all(|part| matches!(part, ModelRequestPart::ToolReturn(_)))
}

/// Each tool round in `span`: the reply that made the calls and all of its results.
fn tool_rounds(requests: &[ModelRequest], span: Range<usize>) -> Vec<Range<usize>> {
    let mut rounds = Vec::new();
    let mut at = span.start;
    while at < span.end {
        if !has_calls(&requests[at]) {
            at += 1;
            continue;
        }
        let start = at;
        at += 1;
        while at < span.end && is_tool_return(&requests[at]) {
            at += 1;
        }
        rounds.push(start..at);
    }
    rounds
}

impl Plan {
    /// `sizes` holds the estimated bytes of each message and `target` the bytes the kept
    /// messages may use. Returns `None` when there is nothing to summarize.
    ///
    /// Tool rounds leave the kept turns only when those turns are over `target`: the
    /// current turn gives up its older rounds while it holds more than half of the target,
    /// then the completed turns do, oldest first. The newest round always stays.
    ///
    /// Completed turns are summarized whole, oldest first, only when the kept messages are
    /// still over `limit`, since the session could not continue otherwise.
    pub(super) fn new(
        requests: &[ModelRequest],
        sizes: &[usize],
        target: usize,
        limit: usize,
    ) -> Option<Self> {
        debug_assert_eq!(requests.len(), sizes.len());
        let turns: Vec<usize> = (0..requests.len())
            .filter(|&at| is_user_turn(&requests[at]))
            .collect();
        let (&first, &current) = (turns.first()?, turns.last()?);
        let recent_turns = &turns[turns.len().saturating_sub(KEEP_TURNS + 1)..];
        let recent = recent_turns[0];
        let mut keep: Vec<bool> = (0..requests.len())
            .map(|at| (at <= first || at >= recent) && !is_summary(&requests[at]))
            .collect();

        let mut live = tool_rounds(requests, current..requests.len());
        live.pop();
        let mut live = live.into_iter().peekable();
        let mut completed = tool_rounds(requests, recent..current).into_iter();
        let bytes = |range: Range<usize>| sizes[range].iter().sum::<usize>();
        let mut live_bytes = bytes(current..requests.len());
        let mut total: usize = (0..requests.len())
            .filter(|&at| keep[at])
            .map(|at| sizes[at])
            .sum();
        while total > target {
            let from_live = live_bytes > target / 2 && live.peek().is_some();
            let round = if from_live {
                live.next()
            } else {
                completed.next().or_else(|| live.next())
            };
            let Some(round) = round else { break };
            let freed = bytes(round.clone());
            if round.start >= current {
                live_bytes -= freed;
            }
            total -= freed;
            keep[round].fill(false);
        }
        for turn in recent_turns.windows(2) {
            if total <= limit {
                break;
            }
            for at in (turn[0]..turn[1]).filter(|&at| at > first) {
                if std::mem::replace(&mut keep[at], false) {
                    total -= sizes[at];
                }
            }
        }
        // An earlier summary alone is not worth another model call.
        let worthwhile = (0..requests.len()).any(|at| !keep[at] && !is_summary(&requests[at]));
        worthwhile.then_some(Self { keep })
    }
}
