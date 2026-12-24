//! OpenAI SSE stream parser.
//!
//! This module provides streaming support for OpenAI chat completions.

use super::types::{reasoning_text, ChatCompletionChunk, ChunkToolCall, Usage};
use crate::error::ModelError;
use bytes::Bytes;
use futures::Stream;
use pin_project_lite::pin_project;
use serdes_ai_core::messages::{
    ModelResponseStreamEvent, PartDeltaEvent, PartEndEvent, PartStartEvent, StreamCompleteEvent,
    TextPart, ThinkingPart, ThinkingPartDelta, ToolCallArgs, ToolCallPart,
};
use serdes_ai_core::FinishReason;
use serdes_ai_core::ModelResponsePart;
use serdes_ai_core::ModelResponsePartDelta;
use std::collections::{BTreeMap, VecDeque};
use std::pin::Pin;
use std::task::{Context, Poll};

pin_project! {
    /// OpenAI SSE stream parser.
    pub struct OpenAIStreamParser<S> {
        #[pin]
        inner: S,
        buffer: String,
        decoder: crate::response::Utf8StreamDecoder,
        assembly: Assembly,
    }
}

/// State for an in-progress tool call.
#[derive(Debug, Clone, Default)]
struct ToolCallState {
    id: String,
    name: String,
    part_index: usize,
    started: bool,
}

/// Parts assembled across chunks and the events still owed to the consumer. One chunk
/// can carry several deltas, so parsing queues all of them.
#[derive(Default)]
struct Assembly {
    tool_calls: BTreeMap<u32, ToolCallState>,
    text_index: Option<usize>,
    thinking_index: Option<usize>,
    next_part_index: usize,
    // Held until the stream ends: the usage chunk follows the finish chunk.
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
    events: VecDeque<Result<ModelResponseStreamEvent, ModelError>>,
    done: bool,
}

impl<S, E> OpenAIStreamParser<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: Into<ModelError>,
{
    /// Create a new stream parser.
    pub fn new(inner: S) -> Self {
        Self {
            inner,
            buffer: String::new(),
            decoder: crate::response::Utf8StreamDecoder::default(),
            assembly: Assembly::default(),
        }
    }
}

impl<S, E> Stream for OpenAIStreamParser<S>
where
    S: Stream<Item = Result<Bytes, E>>,
    E: Into<ModelError>,
{
    type Item = Result<ModelResponseStreamEvent, ModelError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        loop {
            if let Some(event) = this.assembly.events.pop_front() {
                return Poll::Ready(Some(event));
            }
            if this.assembly.done {
                return Poll::Ready(None);
            }
            if let Some(newline_pos) = this.buffer.find('\n') {
                let line = this.buffer.drain(..=newline_pos).collect::<String>();
                this.assembly.line(&line);
                continue;
            }
            // Need more data
            let decoded = match this.inner.as_mut().poll_next(cx) {
                Poll::Ready(Some(Ok(bytes))) => this.decoder.push(&bytes, this.buffer),
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e.into()))),
                Poll::Ready(None) => this.decoder.finish().map(|()| {
                    // Stream ended, process any remaining buffer
                    for line in std::mem::take(this.buffer).lines() {
                        this.assembly.line(line);
                    }
                    this.assembly.finish();
                }),
                Poll::Pending => return Poll::Pending,
            };
            if let Err(error) = decoded {
                this.assembly.done = true;
                return Poll::Ready(Some(Err(error)));
            }
        }
    }
}

impl Assembly {
    /// Parse a single SSE line into queued events.
    fn line(&mut self, line: &str) {
        if self.done {
            return;
        }
        // Blank lines, comments and other SSE fields carry nothing.
        let Some(data) = line.strip_prefix("data:") else {
            return;
        };
        let data = data.trim();
        if data == "[DONE]" {
            self.finish();
            return;
        }
        let result = serde_json::from_str::<ChatCompletionChunk>(data)
            .map_err(|_| ModelError::invalid_response("provider stream contained malformed JSON"))
            .and_then(|chunk| self.chunk(chunk));
        if let Err(error) = result {
            self.done = true;
            self.events.push_back(Err(error));
        }
    }

    fn chunk(&mut self, chunk: ChatCompletionChunk) -> Result<(), ModelError> {
        if chunk.usage.is_some() {
            self.usage = chunk.usage;
        }
        for choice in chunk.choices {
            if self.finish_reason.is_some() || choice.index != 0 {
                return Err(ModelError::invalid_response("unexpected streaming choice"));
            }
            let delta = choice.delta;
            if let Some(refusal) = delta.refusal.filter(|r| !r.is_empty()) {
                return Err(ModelError::ContentFiltered(refusal));
            }
            if let Some(reasoning) = reasoning_text(delta.reasoning_content, delta.reasoning) {
                self.thinking(reasoning);
            }
            if let Some(content) = delta.content.filter(|c| !c.is_empty()) {
                self.text(content);
            }
            for call in delta.tool_calls.into_iter().flatten() {
                self.tool_call(call)?;
            }
            if let Some(reason) = choice.finish_reason {
                self.finish_reason = Some(match reason.as_str() {
                    "stop" => FinishReason::Stop,
                    "length" => FinishReason::Length,
                    "content_filter" => FinishReason::ContentFilter,
                    "tool_calls" | "function_call" => FinishReason::ToolCall,
                    other => FinishReason::Other(other.to_string()),
                });
                self.close_parts();
            }
        }
        Ok(())
    }

    fn text(&mut self, content: String) {
        if let Some(index) = self.text_index {
            self.delta(PartDeltaEvent::text(index, content));
            return;
        }
        let index = self.allocate_part();
        self.text_index = Some(index);
        self.start(index, ModelResponsePart::Text(TextPart::new(content)));
    }

    fn thinking(&mut self, reasoning: String) {
        if let Some(index) = self.thinking_index {
            self.delta(PartDeltaEvent {
                index,
                delta: ModelResponsePartDelta::Thinking(ThinkingPartDelta::new(reasoning)),
            });
            return;
        }
        let index = self.allocate_part();
        self.thinking_index = Some(index);
        self.start(
            index,
            ModelResponsePart::Thinking(ThinkingPart::new(reasoning)),
        );
    }

    fn tool_call(&mut self, call: ChunkToolCall) -> Result<(), ModelError> {
        if call
            .tool_type
            .as_deref()
            .is_some_and(|kind| kind != "function")
        {
            return Err(ModelError::invalid_response(
                "unexpected streamed tool type",
            ));
        }
        let next = &mut self.next_part_index;
        let state = self.tool_calls.entry(call.index).or_insert_with(|| {
            let part_index = *next;
            *next += 1;
            ToolCallState {
                part_index,
                ..Default::default()
            }
        });
        if let Some(id) = call.id {
            if id.is_empty() || (!state.id.is_empty() && id != state.id) {
                return Err(ModelError::invalid_response("conflicting streamed tool ID"));
            }
            state.id = id;
        }
        let Some(function) = call.function else {
            return Ok(());
        };
        if let Some(name) = function.name {
            if name.is_empty() || (!state.name.is_empty() && name != state.name) {
                return Err(ModelError::invalid_response(
                    "conflicting streamed tool name",
                ));
            }
            state.name = name;
        }
        let Some(arguments) = function.arguments else {
            return Ok(());
        };
        let index = state.part_index;
        if state.started {
            self.delta(PartDeltaEvent::tool_call_args(index, arguments));
        } else {
            if state.id.is_empty() || state.name.is_empty() {
                return Err(ModelError::invalid_response(
                    "missing streamed tool identity",
                ));
            }
            state.started = true;
            // The fold owns argument bytes once emitted, including the first fragment.
            let part = tool_part(state, arguments);
            self.start(index, part);
        }
        Ok(())
    }

    fn allocate_part(&mut self) -> usize {
        let index = self.next_part_index;
        self.next_part_index += 1;
        index
    }

    fn start(&mut self, index: usize, part: ModelResponsePart) {
        self.events
            .push_back(Ok(ModelResponseStreamEvent::PartStart(
                PartStartEvent::new(index, part),
            )));
    }

    fn delta(&mut self, delta: PartDeltaEvent) {
        self.events
            .push_back(Ok(ModelResponseStreamEvent::PartDelta(delta)));
    }

    fn end(&mut self, index: usize) {
        self.events
            .push_back(Ok(ModelResponseStreamEvent::PartEnd(PartEndEvent {
                index,
            })));
    }

    fn close_parts(&mut self) {
        let open = [self.text_index.take(), self.thinking_index.take()];
        for index in open.into_iter().flatten() {
            self.end(index);
        }
        for state in std::mem::take(&mut self.tool_calls).into_values() {
            // A call that never sent arguments is still a call.
            if !state.started {
                self.start(state.part_index, tool_part(&state, String::new()));
            }
            self.end(state.part_index);
        }
    }

    /// End of the provider's stream: terminal metadata follows every closed part.
    /// Without a finish reason nothing is emitted, so no fold accepts the response.
    fn finish(&mut self) {
        if self.done {
            return;
        }
        self.done = true;
        let Some(reason) = self.finish_reason.take() else {
            return;
        };
        let mut complete = StreamCompleteEvent::new(reason);
        if let Some(usage) = self.usage.take() {
            complete.input_tokens = Some(usage.prompt_tokens);
            complete.output_tokens = Some(usage.completion_tokens);
            complete.cache_read_tokens = usage.prompt_tokens_details.and_then(|d| d.cached_tokens);
            // The stream's terminal event has no room for these two counts.
            crate::telemetry::completed_usage(
                Some(usage.total_tokens),
                usage
                    .completion_tokens_details
                    .and_then(|d| d.reasoning_tokens),
            );
        }
        self.events
            .push_back(Ok(ModelResponseStreamEvent::StreamComplete(complete)));
    }
}

fn tool_part(state: &ToolCallState, arguments: String) -> ModelResponsePart {
    ModelResponsePart::ToolCall(
        ToolCallPart::new(&state.name, ToolCallArgs::String(arguments))
            .with_tool_call_id(&state.id),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::stream;
    use futures::StreamExt;
    use serdes_ai_core::ModelResponsePartDelta;

    fn make_chunk_bytes(data: &str) -> Bytes {
        Bytes::from(format!("data: {data}\n\n"))
    }

    #[tokio::test]
    async fn test_parse_text_chunk() {
        // Test multi-chunk text streaming
        let chunk1 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"role":"assistant"}}]}"#;
        let chunk2 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#;
        let chunk3 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":" World"}}]}"#;
        let bytes = vec![
            Ok::<_, ModelError>(make_chunk_bytes(chunk1)),
            Ok::<_, ModelError>(make_chunk_bytes(chunk2)),
            Ok::<_, ModelError>(make_chunk_bytes(chunk3)),
        ];
        let stream = stream::iter(bytes);
        let mut parser = OpenAIStreamParser::new(stream);

        // Collect all events
        let mut events = Vec::new();
        while let Some(result) = parser.next().await {
            events.push(result.unwrap());
        }

        // Should have: PartStart(Hello), PartDelta( World)
        assert!(
            events.len() >= 2,
            "Expected at least 2 events, got {}: {:?}",
            events.len(),
            events
        );

        // First should be PartStart with "Hello" content
        if let ModelResponseStreamEvent::PartStart(start) = &events[0] {
            if let ModelResponsePart::Text(text) = &start.part {
                assert_eq!(text.content, "Hello", "PartStart should contain 'Hello'");
            } else {
                panic!("Expected Text part in PartStart, got {:?}", start.part);
            }
        } else {
            panic!("First event should be PartStart, got {:?}", events[0]);
        }

        // Second should be PartDelta with " World"
        if let ModelResponseStreamEvent::PartDelta(delta) = &events[1] {
            if let ModelResponsePartDelta::Text(text) = &delta.delta {
                assert_eq!(
                    text.content_delta, " World",
                    "Delta should contain ' World'"
                );
            } else {
                panic!("Expected Text delta, got {:?}", delta.delta);
            }
        } else {
            panic!("Second event should be PartDelta, got {:?}", events[1]);
        }
    }

    #[tokio::test]
    async fn finish_reason_with_usage_and_thinking_emits_stream_complete() {
        let bytes = vec![
            Ok::<_, ModelError>(make_chunk_bytes(
                r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"think"}}]}"#,
            )),
            Ok::<_, ModelError>(make_chunk_bytes(
                r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"Hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":1}}}"#,
            )),
            Ok::<_, ModelError>(make_chunk_bytes(
                r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5,"prompt_tokens_details":{"cached_tokens":1}}}"#,
            )),
            Ok::<_, ModelError>(Bytes::from(
                "data: [DONE]

",
            )),
        ];
        let mut parser = OpenAIStreamParser::new(stream::iter(bytes));
        let mut events = Vec::new();
        while let Some(result) = parser.next().await {
            events.push(result.unwrap());
        }
        let complete = events
            .iter()
            .find_map(|e| match e {
                ModelResponseStreamEvent::StreamComplete(c) => Some(c),
                _ => None,
            })
            .expect("StreamComplete emitted");
        assert!(matches!(complete.finish_reason, FinishReason::Stop));
        assert_eq!(complete.input_tokens, Some(3));
        assert_eq!(complete.output_tokens, Some(2));
        assert_eq!(complete.cache_read_tokens, Some(1));
        let ends: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, ModelResponseStreamEvent::PartEnd(_)))
            .collect();
        assert_eq!(ends.len(), 2, "text and thinking both closed");
    }

    async fn events_of(chunks: &[&str]) -> Vec<ModelResponseStreamEvent> {
        let bytes: Vec<_> = chunks
            .iter()
            .map(|chunk| Ok::<_, ModelError>(make_chunk_bytes(chunk)))
            .collect();
        OpenAIStreamParser::new(stream::iter(bytes))
            .map(Result::unwrap)
            .collect()
            .await
    }

    /// Fold the tool parts the way a consumer does: id, name and raw arguments.
    fn calls_of(events: &[ModelResponseStreamEvent]) -> Vec<(String, String, String)> {
        let mut parts = std::collections::BTreeMap::new();
        for event in events {
            match event {
                ModelResponseStreamEvent::PartStart(start) => {
                    parts.insert(start.index, start.part.clone());
                }
                ModelResponseStreamEvent::PartDelta(delta) => {
                    assert!(delta.delta.apply(parts.get_mut(&delta.index).unwrap()));
                }
                _ => {}
            }
        }
        parts
            .into_values()
            .filter_map(|part| match part {
                ModelResponsePart::ToolCall(call) => Some((
                    call.tool_call_id.unwrap(),
                    call.tool_name,
                    match call.args {
                        ToolCallArgs::String(raw) => raw,
                        ToolCallArgs::Json(value) => value.to_string(),
                    },
                )),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn parallel_call_fragments_sharing_a_chunk_are_all_kept() {
        let events = events_of(&[
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"one","arguments":"{\"x\":"}},{"index":1,"id":"b","type":"function","function":{"name":"two","arguments":"{\"y\":"}}]}}]}"#,
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"1}"}},{"index":1,"function":{"arguments":"2}"}}]},"finish_reason":"tool_calls"}]}"#,
        ])
        .await;
        assert_eq!(
            calls_of(&events),
            [
                ("a".into(), "one".into(), r#"{"x":1}"#.into()),
                ("b".into(), "two".into(), r#"{"y":2}"#.into()),
            ]
        );
        assert!(matches!(
            events.last(),
            Some(ModelResponseStreamEvent::StreamComplete(_))
        ));
    }

    #[tokio::test]
    async fn conflicting_parallel_call_never_completes() {
        let start = make_chunk_bytes(
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"one","arguments":"{}"}},{"index":1,"id":"b","function":{"name":"two","arguments":"{"}}]}}]}"#,
        );
        let conflict = make_chunk_bytes(
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"c","function":{"arguments":"}"}}]},"finish_reason":"tool_calls"}]}"#,
        );
        let bytes = [start, conflict, make_chunk_bytes("[DONE]")];
        let mut parser =
            OpenAIStreamParser::new(stream::iter(bytes.into_iter().map(Ok::<_, ModelError>)));
        for _ in 0..2 {
            assert!(matches!(
                parser.next().await,
                Some(Ok(ModelResponseStreamEvent::PartStart(_)))
            ));
        }
        assert!(matches!(
            parser.next().await,
            Some(Err(ModelError::InvalidResponse(_)))
        ));
        assert!(parser.next().await.is_none());
    }

    #[tokio::test]
    async fn call_without_arguments_is_not_dropped() {
        let events = events_of(&[
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"one"}}]},"finish_reason":"tool_calls"}]}"#,
        ])
        .await;
        assert_eq!(
            calls_of(&events),
            [("a".into(), "one".into(), String::new())]
        );
    }

    #[tokio::test]
    async fn reasoning_and_content_sharing_a_chunk_are_both_kept() {
        let events = events_of(&[
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"reasoning_content":"why","content":"what"}}]}"#,
        ])
        .await;
        let parts: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ModelResponseStreamEvent::PartStart(start) => Some(&start.part),
                _ => None,
            })
            .collect();
        assert!(matches!(parts[0], ModelResponsePart::Thinking(t) if t.content == "why"));
        assert!(matches!(parts[1], ModelResponsePart::Text(t) if t.content == "what"));
    }

    #[tokio::test]
    async fn usage_after_the_finish_chunk_reaches_the_terminal_event() {
        let events = events_of(&[
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"content":"Hi"}}]}"#,
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
            "[DONE]",
        ])
        .await;
        assert!(matches!(
            events.last(),
            Some(ModelResponseStreamEvent::StreamComplete(c))
                if c.input_tokens == Some(3) && c.output_tokens == Some(2)
        ));
    }

    #[tokio::test]
    async fn refusal_delta_is_typed_error_not_text() {
        let bytes = vec![Ok::<_, ModelError>(make_chunk_bytes(
            r#"{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{"index":0,"delta":{"refusal":"blocked"}}]}"#,
        ))];
        let mut parser = OpenAIStreamParser::new(stream::iter(bytes));
        let err = parser.next().await.unwrap().unwrap_err();
        assert!(matches!(err, ModelError::ContentFiltered(_)), "{err:?}");
    }
    #[tokio::test]
    async fn test_parse_reasoning_field_names() {
        let deltas = [
            r#"{"reasoning":"one"}"#,
            r#"{"reasoning_content":"","reasoning":" two"}"#,
            r#"{"reasoning_content":" three","reasoning":" three"}"#,
            r#"{"reasoning":{"opaque":true}}"#,
            r#"{"reasoning":null}"#,
        ];
        let bytes = deltas.map(|delta| {
            Ok::<_, ModelError>(make_chunk_bytes(&format!(
                r#"{{"id":"1","object":"chat.completion.chunk","created":1,"model":"m","choices":[{{"index":0,"delta":{delta}}}]}}"#
            )))
        });
        let mut parser = OpenAIStreamParser::new(stream::iter(bytes));
        let mut text = String::new();
        while let Some(event) = parser.next().await {
            match event.unwrap() {
                ModelResponseStreamEvent::PartStart(start) => match start.part {
                    ModelResponsePart::Thinking(part) => text.push_str(&part.content),
                    other => panic!("expected thinking, got {other:?}"),
                },
                ModelResponseStreamEvent::PartDelta(delta) => match delta.delta {
                    ModelResponsePartDelta::Thinking(part) => text.push_str(&part.content_delta),
                    other => panic!("expected thinking, got {other:?}"),
                },
                _ => {}
            }
        }
        assert_eq!(text, "one two three");
    }

    #[tokio::test]
    async fn test_parse_done() {
        let bytes = vec![Ok::<_, ModelError>(Bytes::from("data: [DONE]\n\n"))];
        let stream = stream::iter(bytes);
        let mut parser = OpenAIStreamParser::new(stream);

        // Should return None (stream ended)
        let event = parser.next().await;
        assert!(event.is_none());
    }

    #[tokio::test]
    async fn test_parse_finish_reason() {
        let chunk = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let bytes = vec![Ok::<_, ModelError>(make_chunk_bytes(chunk))];
        let stream = stream::iter(bytes);
        let mut parser = OpenAIStreamParser::new(stream);

        // No parts are open, so only the terminal event remains.
        let event = parser.next().await.unwrap().unwrap();
        assert!(matches!(event, ModelResponseStreamEvent::StreamComplete(_)));
        assert!(parser.next().await.is_none());
    }

    #[tokio::test]
    async fn test_parse_tool_call() {
        let chunk1 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":""}}]}}]}"#;
        let chunk2 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"q\":"}}]}}]}"#;
        let chunk3 = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"test\"}"}}]}}]}"#;

        let bytes = vec![
            Ok::<_, ModelError>(make_chunk_bytes(chunk1)),
            Ok::<_, ModelError>(make_chunk_bytes(chunk2)),
            Ok::<_, ModelError>(make_chunk_bytes(chunk3)),
        ];
        let stream = stream::iter(bytes);
        let mut parser = OpenAIStreamParser::new(stream);

        // First event should be PartStart for tool call
        let event = parser.next().await.unwrap().unwrap();
        assert!(matches!(event, ModelResponseStreamEvent::PartStart(_)));

        // Subsequent events should be deltas
        let event = parser.next().await.unwrap().unwrap();
        assert!(matches!(event, ModelResponseStreamEvent::PartDelta(_)));
    }

    /// Regression test: when finish_reason is received with multiple open parts
    /// (text + tool calls), ALL PartEnd events must be emitted, not just the first.
    #[tokio::test]
    async fn test_multiple_part_ends_on_finish() {
        // Scenario: text part starts, then 2 tool calls start, then finish_reason
        // We should get 3 PartEnd events (one for text, two for tool calls)
        let text_chunk = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"Hello"}}]}"#;
        let tool1_chunk = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{\"q\":\"test\"}"}}]}}]}"#;
        let tool2_chunk = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{"tool_calls":[{"index":1,"id":"call_2","type":"function","function":{"name":"lookup","arguments":"{\"id\":1}"}}]}}]}"#;
        let finish_chunk = r#"{"id":"123","object":"chat.completion.chunk","created":1234567890,"model":"gpt-4o","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#;

        let bytes = vec![
            Ok::<_, ModelError>(make_chunk_bytes(text_chunk)),
            Ok::<_, ModelError>(make_chunk_bytes(tool1_chunk)),
            Ok::<_, ModelError>(make_chunk_bytes(tool2_chunk)),
            Ok::<_, ModelError>(make_chunk_bytes(finish_chunk)),
        ];
        let stream = stream::iter(bytes);
        let mut parser = OpenAIStreamParser::new(stream);

        // Collect all events
        let mut events = Vec::new();
        while let Some(result) = parser.next().await {
            events.push(result.unwrap());
        }

        // Should have:
        // - 1 PartStart for text (index 0)
        // - 1 PartStart for tool call 1 (index 1)
        // - 1 PartStart for tool call 2 (index 2)
        // - 3 PartEnd events (for indices 0, 1, 2)
        let part_starts: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, ModelResponseStreamEvent::PartStart(_)))
            .collect();
        let part_ends: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, ModelResponseStreamEvent::PartEnd(_)))
            .collect();

        assert_eq!(
            part_starts.len(),
            3,
            "Expected 3 PartStart events, got {}: {:?}",
            part_starts.len(),
            part_starts
        );
        assert_eq!(
            part_ends.len(),
            3,
            "Expected 3 PartEnd events (regression: bug caused only 1 to be emitted), got {}: {:?}",
            part_ends.len(),
            part_ends
        );

        // Verify all part indices are closed
        let mut closed_indices: Vec<usize> = part_ends
            .iter()
            .filter_map(|e| {
                if let ModelResponseStreamEvent::PartEnd(end) = e {
                    Some(end.index)
                } else {
                    None
                }
            })
            .collect();
        closed_indices.sort();
        assert_eq!(
            closed_indices,
            vec![0, 1, 2],
            "All part indices should be closed"
        );
    }
}
