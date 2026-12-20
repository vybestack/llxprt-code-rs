use crate::context_kernel::security::EnvironmentEnvelope;
use serde_json::Value;
use serdes_ai::core::{messages::ToolReturnContent, ModelRequest, ModelRequestPart};
use serdes_ai::models::history::SharedHistory;
use std::{borrow::Cow, mem};

/// Quotes tool results for one send and owns the history while providers read it.
///
/// The host's vector moves into a [`SharedHistory`] so a streamed body can read it from a
/// worker without a copy. Dropping the projection waits for every producer to release its
/// lease, restores the quoted results and gives the vector back, so the history is never
/// touched while a body is still being written.
pub(super) struct SendProjection<'a> {
    target: &'a mut Vec<ModelRequest>,
    history: Option<SharedHistory>,
    quoted: usize,
    originals: Vec<(usize, ToolReturnContent)>,
}

impl<'a> SendProjection<'a> {
    pub(super) fn new(requests: &'a mut Vec<ModelRequest>) -> Self {
        let mut guard = Self {
            target: requests,
            history: None,
            quoted: 0,
            originals: Vec::new(),
        };
        for content in results(guard.target) {
            // Only completed swaps are counted, including if serialization unwinds.
            if let ToolReturnContent::Text { content: text } = content {
                *content = quote_text(text);
            } else {
                let projected = quote_typed(content);
                guard.originals.reserve(1);
                guard
                    .originals
                    .push((guard.quoted, mem::replace(content, projected)));
            }
            guard.quoted += 1;
        }
        guard.history = Some(SharedHistory::new(mem::take(guard.target)));
        guard
    }

    pub(super) fn history(&self) -> &SharedHistory {
        self.history.as_ref().expect("history is shared until drop")
    }
}

impl Drop for SendProjection<'_> {
    fn drop(&mut self) {
        let mut requests = match self.history.take() {
            Some(history) => history.into_vec(),
            None => mem::take(self.target),
        };
        let mut originals = self.originals.drain(..).peekable();
        for (index, content) in results(&mut requests).take(self.quoted).enumerate() {
            *content = if originals.peek().is_some_and(|(saved, _)| *saved == index) {
                originals.next().unwrap().1
            } else {
                let ToolReturnContent::Json { content: envelope } = content else {
                    unreachable!("text projection must be a JSON envelope");
                };
                let Value::String(text) = &mut envelope["quoted_data"] else {
                    unreachable!("text projection must contain its original string");
                };
                ToolReturnContent::text(mem::take(text))
            };
        }
        drop(originals);
        *self.target = requests;
    }
}

fn results(requests: &mut [ModelRequest]) -> impl Iterator<Item = &mut ToolReturnContent> {
    requests
        .iter_mut()
        .flat_map(|r| &mut r.parts)
        .filter_map(|part| {
            if let ModelRequestPart::ToolReturn(result) = part {
                Some(&mut result.content)
            } else {
                None
            }
        })
}

fn quote_text(text: &mut String) -> ToolReturnContent {
    let mut envelope = envelope_value(String::new());
    let slot = envelope
        .get_mut("quoted_data")
        .expect("typed envelope field");
    *slot = Value::String(mem::take(text));
    ToolReturnContent::json(envelope)
}

fn envelope_value(data: String) -> Value {
    let mut envelope = EnvironmentEnvelope::new("");
    envelope.quoted_data = data;
    serde_json::to_value(envelope).expect("typed envelope")
}

fn quote_typed(content: &ToolReturnContent) -> ToolReturnContent {
    if let ToolReturnContent::Error { error } = content {
        ToolReturnContent::error(EnvironmentEnvelope::new(&error.message).render())
    } else {
        let data = serde_json::to_string(content).expect("typed tool content");
        ToolReturnContent::json(envelope_value(data))
    }
}

/// Quotes one request's tool results in place, as [`SendProjection`] does for a history.
pub(super) fn quote_in_place(request: &mut ModelRequest) {
    for content in results(std::slice::from_mut(request)) {
        *content = match &mut *content {
            ToolReturnContent::Text { content: text } => quote_text(text),
            other => quote_typed(other),
        };
    }
}

pub(super) fn request_for_sizing(request: &ModelRequest) -> Cow<'_, ModelRequest> {
    if !request
        .parts
        .iter()
        .any(|part| matches!(part, ModelRequestPart::ToolReturn(_)))
    {
        return Cow::Borrowed(request);
    }
    let mut projected = request.clone();
    for content in results(std::slice::from_mut(&mut projected)) {
        *content = match &mut *content {
            ToolReturnContent::Text { content: text } => quote_text(text),
            other => quote_typed(other),
        };
    }
    Cow::Owned(projected)
}

#[cfg(test)]
mod tests;
