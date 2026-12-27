//! Provider-neutral reply data and request projections shared with the log.
use super::RoundRecord;
use serdes_ai::core::{
    messages::ToolCallArgs,
    messages::{FinishReason, ModelResponse, ModelResponsePart},
    ModelRequest,
};
/// A single tool call emitted by the model.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub args_json: String,
}

/// Token accounting carried across the backend boundary, cache counters
/// included, so downstream consumers can act on what the transport already
/// parsed (issue 80). `None` fields mean the provider did not report them.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LlmUsage {
    pub request_tokens: Option<u64>,
    pub response_tokens: Option<u64>,
    pub total_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cache_creation_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

/// The model's reply for one round.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct LlmResult {
    /// Private, ordered provider continuation, distinct from readable thinking.
    pub continuation: Option<crate::reasoning::Continuation>,
    /// Bounded provider-exposed readable reasoning.
    pub thinking: String,
    pub text: String,
    pub calls: Vec<ToolCall>,
    pub finish_reason: Option<FinishReason>,
    pub usage: LlmUsage,
}

impl LlmResult {
    /// A blank completion requests a forced summary. It stays in the send
    /// history for replay but has no round content of its own.
    pub(crate) fn has_round_content(&self) -> bool {
        !self.calls.is_empty()
            || !self.text.trim().is_empty()
            || !self.thinking.is_empty()
            || self.continuation.is_some()
    }

    /// Shared assistant accounting includes the private transport representation.
    pub fn assistant_bytes(&self) -> usize {
        self.text
            .len()
            .saturating_add(self.thinking.len())
            .saturating_add(self.continuation.as_ref().map_or(0, |s| s.bytes()))
    }
}
/// Build the system-prompt request that starts every model call.
pub fn system_request(prompt: &str) -> ModelRequest {
    let mut req = ModelRequest::new();
    req.add_system_prompt(prompt.to_string());
    req
}

/// Build a user-prompt request.
pub fn user_request(prompt: &str) -> ModelRequest {
    let mut req = ModelRequest::new();
    req.add_user_prompt(prompt.to_string());
    req
}

fn replay_arguments(raw: &str) -> ToolCallArgs {
    match serde_json::from_str(raw) {
        Ok(json) => ToolCallArgs::Json(json),
        Err(_) => ToolCallArgs::String(raw.to_owned()),
    }
}

/// Replay one persisted round as an assistant response with its tool calls (raw args and
/// call ids preserved), followed by a matching tool-return request per call.
pub fn persisted_round_requests(round: &RoundRecord) -> Vec<ModelRequest> {
    let mut out = Vec::new();
    let mut resp = ModelResponse::new();
    if let Some(state) = &round.continuation {
        resp = state.response();
    }
    if round.continuation.is_none() && !round.assistant.is_empty() {
        resp.parts
            .push(ModelResponsePart::Text(serdes_ai::core::TextPart::new(
                round.assistant.clone(),
            )));
    }
    for call in round.calls.iter().filter(|_| round.continuation.is_none()) {
        let args = replay_arguments(&call.args);
        resp.parts.push(ModelResponsePart::ToolCall(
            serdes_ai::core::ToolCallPart::new(call.name.clone(), args)
                .with_tool_call_id(call.id.clone()),
        ));
    }
    let mut req = ModelRequest::new();
    req.parts
        .push(serdes_ai::core::ModelRequestPart::ModelResponse(Box::new(
            resp,
        )));
    out.push(req);
    for call in &round.calls {
        out.push(tool_return_request(
            &call.name,
            &call.id,
            call.ok,
            &call.result,
        ));
    }
    out
}

/// Wrap one tool result into a request carrying the matching `tool_call_id`.
pub fn tool_return_request(
    tool_name: &str,
    call_id: &str,
    ok: bool,
    content: &str,
) -> ModelRequest {
    let part = if ok {
        serdes_ai::core::ToolReturnPart::new(tool_name, content.to_string())
            .with_tool_call_id(call_id)
    } else {
        serdes_ai::core::ToolReturnPart::error(tool_name, content).with_tool_call_id(call_id)
    };
    let mut req = ModelRequest::new();
    req.parts
        .push(serdes_ai::core::ModelRequestPart::ToolReturn(part));
    req
}

/// Wrap the assistant's previous [`LlmResult`] back into a request part so the provider
/// re-emits it as a real `assistant` message with preserved call ids before tool returns.
pub fn assistant_request(result: &LlmResult) -> ModelRequest {
    assistant_request_in(ModelResponse::new(), result)
}

/// Fills an empty response, whose timestamp the message keeps. A message built more than
/// once from clones of the same response is identical each time.
pub(crate) fn assistant_request_in(mut resp: ModelResponse, result: &LlmResult) -> ModelRequest {
    if let Some(state) = &result.continuation {
        resp = state.response();
    }
    if result.continuation.is_none() && !result.text.is_empty() {
        resp.parts
            .push(ModelResponsePart::Text(serdes_ai::core::TextPart::new(
                result.text.clone(),
            )));
    }
    for call in result
        .calls
        .iter()
        .filter(|_| result.continuation.is_none())
    {
        let args = replay_arguments(&call.args_json);
        resp.parts.push(ModelResponsePart::ToolCall(
            serdes_ai::core::ToolCallPart::new(call.name.clone(), args)
                .with_tool_call_id(call.id.clone()),
        ));
    }
    let mut req = ModelRequest::new();
    req.parts
        .push(serdes_ai::core::ModelRequestPart::ModelResponse(Box::new(
            resp,
        )));
    req
}
