//! The turn in flight: provisional previews, then authoritative round
//! events that replace them.

use super::doc::{CallStatus, Text, TurnDoc, LIVE_BRANCH, LIVE_BUDGET};
use crate::bridge::WorkerEvent;

pub fn begin(prompt: &str) -> TurnDoc {
    let mut doc = TurnDoc {
        branch: LIVE_BRANCH.to_string(),
        prompt: Text::new(prompt),
        ..TurnDoc::default()
    };
    bound(&mut doc, true);
    doc
}

/// Apply one event. `keep_tail` says the reader follows the tail, so
/// over budget the oldest bytes are evicted rather than the new ones.
pub fn apply(doc: &mut TurnDoc, event: WorkerEvent, keep_tail: bool) {
    match event {
        WorkerEvent::Thinking { turn, round, text } => {
            doc.turn = Some(turn);
            doc.round_mut(ordinal(round)).thinking = Text::new(text);
        }
        WorkerEvent::AssistantText { turn, round, text } => {
            doc.turn = Some(turn);
            doc.round_mut(ordinal(round)).assistant = Text::new(text);
        }
        // Only authoritative events name the saved turn.
        WorkerEvent::PreviewThinking {
            round,
            text,
            start_byte,
            ..
        } => {
            splice(
                &mut doc.round_mut(ordinal(round)).thinking,
                start_byte,
                &text,
            );
        }
        WorkerEvent::PreviewText {
            round,
            text,
            start_byte,
            ..
        } => {
            splice(
                &mut doc.round_mut(ordinal(round)).assistant,
                start_byte,
                &text,
            );
        }
        WorkerEvent::PreviewReset { round, .. } => {
            let round = doc.round_mut(ordinal(round));
            round.thinking = Text::default();
            round.assistant = Text::default();
        }
        other => apply_tool(doc, other),
    }
    bound(doc, keep_tail);
}

fn apply_tool(doc: &mut TurnDoc, event: WorkerEvent) {
    match event {
        WorkerEvent::ToolCall {
            turn,
            round,
            id,
            name,
            args,
        } => {
            doc.turn = Some(turn);
            let call = doc.round_mut(ordinal(round)).call_mut(&id);
            call.name = Some(name);
            call.args = Text::new(args);
        }
        WorkerEvent::ToolResult {
            round,
            id,
            ok,
            refused,
            result,
            ..
        } => {
            let call = doc.round_mut(ordinal(round)).call_mut(&id);
            call.status = match (refused, ok) {
                (true, _) => CallStatus::Refused,
                (false, true) => CallStatus::Ok,
                (false, false) => CallStatus::Failed,
            };
            call.result = Text::new(result);
        }
        _ => {}
    }
}

/// Wire rounds count from one; stored rounds from zero.
fn ordinal(round: usize) -> usize {
    round.saturating_sub(1)
}

/// Place a preview range at its absolute offset. The worker may repeat
/// a released range, which must not duplicate text.
fn splice(field: &mut Text, start: u64, fragment: &str) {
    let Some(at) = start.checked_sub(field.base).map(|at| at as usize) else {
        return;
    };
    if field
        .text
        .get(at..)
        .is_some_and(|t| t.starts_with(fragment))
    {
        return;
    }
    if at < field.text.len() && field.text.is_char_boundary(at) {
        field.text.truncate(at);
    }
    field.cut |= at > field.text.len();
    field.text.push_str(fragment);
}

fn bound(doc: &mut TurnDoc, keep_tail: bool) {
    let excess = doc.bytes().saturating_sub(LIVE_BUDGET);
    if excess == 0 {
        return;
    }
    let mut remaining = excess;
    let fields = doc.rounds.iter_mut().flat_map(|round| {
        let calls = round
            .calls
            .iter_mut()
            .flat_map(|c| [&mut c.args, &mut c.result]);
        [&mut round.thinking, &mut round.assistant]
            .into_iter()
            .chain(calls)
    });
    let mut fields = std::iter::once(&mut doc.prompt).chain(fields);
    while remaining > 0 {
        let field = if keep_tail {
            fields.next()
        } else {
            fields.next_back()
        };
        let Some(field) = field else { break };
        let len = field.text.len();
        discard(field, remaining.min(len), keep_tail);
        remaining = remaining.saturating_sub(len - field.text.len());
    }
}

fn discard(field: &mut Text, drop: usize, keep_tail: bool) {
    if keep_tail {
        let at = (drop..=field.text.len())
            .find(|i| field.text.is_char_boundary(*i))
            .unwrap_or(field.text.len());
        field.text.drain(..at);
        field.base += at as u64;
    } else {
        let mut at = field.text.len() - drop;
        while !field.text.is_char_boundary(at) {
            at -= 1;
        }
        field.text.truncate(at);
        field.cut = true;
    }
    if field.text.capacity() > field.text.len().saturating_mul(2) {
        field.text.shrink_to_fit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(start: u64, text: &str) -> WorkerEvent {
        WorkerEvent::PreviewText {
            turn: 1,
            round: 1,
            text: text.into(),
            start_byte: start,
            end_byte: start + text.len() as u64,
        }
    }

    #[test]
    fn previews_do_not_name_the_turn() {
        let mut doc = begin("q");
        let event = WorkerEvent::PreviewText {
            turn: 2,
            round: 2,
            text: "x".into(),
            start_byte: 0,
            end_byte: 1,
        };
        apply(&mut doc, event, true);
        assert_eq!(doc.turn, None);
    }

    #[test]
    fn repeated_previews_and_the_final_appear_once() {
        let mut doc = begin("q");
        for event in [preview(0, "ab"), preview(2, "cd"), preview(0, "ab")] {
            apply(&mut doc, event, true);
        }
        assert_eq!(doc.rounds[0].assistant.text, "abcd");
        let done = WorkerEvent::AssistantText {
            turn: 1,
            round: 1,
            text: "abcdef".into(),
        };
        apply(&mut doc, done, true);
        assert_eq!(doc.rounds[0].assistant.text, "abcdef");
    }

    #[test]
    fn live_text_stays_within_budget_and_keeps_absolute_offsets() {
        let mut doc = begin("q");
        let chunk = "\u{6f22}".repeat(20_000);
        let mut start = 0;
        for _ in 0..12 {
            apply(&mut doc, preview(start, &chunk), true);
            start += chunk.len() as u64;
        }
        let field = &doc.rounds[0].assistant;
        assert!(doc.bytes() <= LIVE_BUDGET);
        assert_eq!(field.base + field.text.len() as u64, start);
    }
}
