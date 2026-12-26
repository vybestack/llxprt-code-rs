//! Folds a streamed response into the authoritative one, previewing as it goes.
use crate::preview::{LivePreview, PreviewField, PreviewSink};
use serdes_ai::core::messages::{
    ModelResponse, ModelResponsePart, ModelResponsePartDelta, ModelResponseStreamEvent,
    StreamCompleteEvent,
};
use serdes_ai::core::{FinishReason, RequestUsage};
use serdes_ai::models::{ModelError, StreamLike};
use std::collections::BTreeMap;
use std::pin::Pin;

/// The response being assembled from a stream and where its previews go.
struct Fold<'a> {
    parts: BTreeMap<usize, ModelResponsePart>,
    open: Vec<usize>,
    finish_reason: Option<FinishReason>,
    usage: Option<RequestUsage>,
    sink: Option<&'a std::sync::Mutex<PreviewSink>>,
    live: Option<&'a LivePreview>,
}

impl Fold<'_> {
    /// Fragments go out as they arrive: the sink applies the secret holdback and
    /// byte cap, and waiting longer would hide a held-open first fragment.
    fn preview(&self, field: PreviewField, text: &str) {
        let Some(sink) = self.sink else { return };
        if text.is_empty() {
            return;
        }
        let events = sink
            .lock()
            .expect("preview mutex poisoned")
            .push(field, text);
        if let Some(live) = self.live {
            events.iter().for_each(|event| live(event));
        }
    }

    fn start(&mut self, index: usize, part: ModelResponsePart) -> Result<(), ModelError> {
        // The first chunk's content arrives on the start, not on a delta.
        match &part {
            ModelResponsePart::Text(p) => self.preview(PreviewField::Text, &p.content),
            ModelResponsePart::Thinking(p) => self.preview(PreviewField::Thinking, &p.content),
            _ => {}
        }
        if self.parts.insert(index, part).is_some() {
            return Err(ModelError::invalid_response("duplicate stream part start"));
        }
        self.open.push(index);
        Ok(())
    }

    fn delta(&mut self, index: usize, delta: &ModelResponsePartDelta) -> Result<(), ModelError> {
        let Some(part) = self.parts.get_mut(&index) else {
            return Err(ModelError::invalid_response(
                "stream delta for unknown part",
            ));
        };
        if !delta.apply(part) {
            return Err(ModelError::invalid_response("stream delta type mismatch"));
        }
        let field = match part {
            ModelResponsePart::Thinking(_) => PreviewField::Thinking,
            ModelResponsePart::Text(_) => PreviewField::Text,
            _ => return Ok(()),
        };
        if let Some(text) = delta.content_delta() {
            self.preview(field, text);
        }
        Ok(())
    }

    fn complete(&mut self, complete: StreamCompleteEvent) {
        self.finish_reason = Some(complete.finish_reason);
        if complete.input_tokens.is_some() || complete.output_tokens.is_some() {
            self.usage = Some(RequestUsage {
                request_tokens: complete.input_tokens,
                response_tokens: complete.output_tokens,
                total_tokens: complete
                    .input_tokens
                    .zip(complete.output_tokens)
                    .map(|(a, b)| a.saturating_add(b)),
                cache_creation_tokens: complete.cache_creation_tokens,
                cache_read_tokens: complete.cache_read_tokens,
                ..Default::default()
            });
        }
    }

    fn finish(self) -> Result<ModelResponse, ModelError> {
        if !self.open.is_empty() {
            return Err(ModelError::invalid_response(
                "stream completed with an open part",
            ));
        }
        let mut response = ModelResponse::new();
        response.parts = self.parts.into_values().collect();
        response.finish_reason = self.finish_reason;
        response.usage = self.usage;
        Ok(response)
    }

    /// The body ended or failed. Before a finish reason the whole request may be
    /// reissued; after one the provider finished its answer, so it is not replayed.
    fn cut(&self, events: usize) -> ModelError {
        if self.finish_reason.is_none() {
            ModelError::StreamInterrupted { events }
        } else {
            ModelError::invalid_response("body read failed after terminal event")
        }
    }
}

/// Fold a streamed response into the authoritative `ModelResponse`.
/// Partial parts never become a result: a stream that stops early is
/// `ModelError::StreamInterrupted`, and a refusal or malformed stream keeps its own
/// error. Text and thinking fragments feed the preview sink as they arrive;
/// tool-call arguments never do.
pub async fn fold_stream(
    stream: &mut (dyn StreamLike<Item = Result<ModelResponseStreamEvent, ModelError>> + Unpin),
    sink: Option<&std::sync::Mutex<PreviewSink>>,
    live: Option<&LivePreview>,
) -> Result<ModelResponse, ModelError> {
    let mut fold = Fold {
        parts: BTreeMap::new(),
        open: Vec::new(),
        finish_reason: None,
        usage: None,
        sink,
        live,
    };
    let mut events = 0;
    while let Some(event) = std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx)).await {
        let event = event.map_err(|error| match error {
            ModelError::Transport(_) | ModelError::Timeout => fold.cut(events),
            other => other,
        })?;
        events += 1;
        match event {
            ModelResponseStreamEvent::PartStart(start) => fold.start(start.index, start.part)?,
            ModelResponseStreamEvent::PartDelta(delta) => fold.delta(delta.index, &delta.delta)?,
            ModelResponseStreamEvent::PartEnd(end) => fold.open.retain(|i| *i != end.index),
            ModelResponseStreamEvent::StreamComplete(complete) => fold.complete(complete),
        }
    }
    if fold.finish_reason.is_none() {
        return Err(ModelError::StreamInterrupted { events });
    }
    fold.finish()
}
