//! Decoding of the worker event stream.

use super::WorkerEvent;
use serde_json::Value;

fn string(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn number(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or_default()
}

fn boolean(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn preview(value: &Value, turn: u32, round: usize, thinking: bool) -> WorkerEvent {
    let text = string(value, "text");
    let start_byte = number(value, "start_byte");
    let end_byte = number(value, "end_byte");
    if thinking {
        WorkerEvent::PreviewThinking {
            turn,
            round,
            text,
            start_byte,
            end_byte,
        }
    } else {
        WorkerEvent::PreviewText {
            turn,
            round,
            text,
            start_byte,
            end_byte,
        }
    }
}

pub fn parse_event(line: &str) -> WorkerEvent {
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return WorkerEvent::Warning(format!(
            "unparseable stderr line: {}",
            super::truncate(line, 120)
        ));
    };
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let turn = number(&value, "turn") as u32;
    let round = number(&value, "round") as usize;
    match kind {
        "thinking" => WorkerEvent::Thinking {
            turn,
            round,
            text: string(&value, "text"),
        },
        "assistant_text" => WorkerEvent::AssistantText {
            turn,
            round,
            text: string(&value, "text"),
        },
        "tool_call" => WorkerEvent::ToolCall {
            turn,
            round,
            id: string(&value, "id"),
            name: string(&value, "name"),
            args: string(&value, "args"),
        },
        "tool_result" => WorkerEvent::ToolResult {
            turn,
            round,
            id: string(&value, "id"),
            ok: boolean(&value, "ok"),
            refused: boolean(&value, "refused"),
            result: string(&value, "result"),
        },
        "model_retry" => WorkerEvent::ModelRetry {
            turn,
            round,
            retry: number(&value, "retry") as u32,
            delay_ms: number(&value, "delay_ms"),
            events: number(&value, "events") as usize,
        },
        "preview_text" => preview(&value, turn, round, false),
        "preview_thinking" => preview(&value, turn, round, true),
        "preview_reset" => WorkerEvent::PreviewReset { turn, round },
        "preview_commit" => WorkerEvent::PreviewCommit { turn, round },
        "" => WorkerEvent::Warning(format!(
            "stderr line without type: {}",
            super::truncate(line, 120)
        )),
        other => WorkerEvent::Warning(format!("unknown stderr event type {other}")),
    }
}
