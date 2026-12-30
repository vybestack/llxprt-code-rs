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

use crate::request_source::{BatchKey, Projection, ReplayTarget};
use crate::session::StoreError;
use serdes_ai::core::{ModelResponse, ModelResponsePart};
use std::sync::Arc;

const CONTRACT: &str = "host_render_contract";

/// The final answer can delimit continuity but cannot authorize private replay.
/// Record its contract when the answer is admitted, before the next turn pins it.
pub(super) fn tag_parent(request: &mut ModelRequest, contract: &str) {
    let Some(ModelRequestPart::ModelResponse(response)) = request.parts.first_mut() else {
        return;
    };
    if response.vendor_details.is_none()
        && response
            .parts
            .iter()
            .all(|p| matches!(p, ModelResponsePart::Text(_)))
    {
        response.vendor_details = Some(serde_json::json!({(CONTRACT):contract}));
    }
}

const BINDING: &str = "host_reasoning_binding";

fn bound(response: &ModelResponse) -> Option<&str> {
    response.vendor_details.as_ref()?.get(BINDING)?.as_str()
}

/// The host tags of one recorded reply that decide whether its private parts may replay.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct ReplyTag {
    binding: Option<String>,
    contract: Option<String>,
}

impl ReplyTag {
    pub(super) fn of(response: &ModelResponse) -> Self {
        let contract = response
            .vendor_details
            .as_ref()
            .and_then(|details| details.get(CONTRACT))
            .and_then(Value::as_str);
        Self {
            binding: bound(response).map(str::to_owned),
            contract: contract.map(str::to_owned),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Origin {
    target: ReplayTarget,
    branch: String,
    turn: u32,
}

const COORDINATES: &str = "host_batch";

impl Origin {
    pub(super) fn new(target: ReplayTarget, reserved: &crate::session::ReservedRequest) -> Self {
        Self {
            target,
            branch: reserved.branch_id.clone(),
            turn: reserved.turn,
        }
    }

    /// A tool-only reply need not have a reasoning continuation. Keep its
    /// origin with the sealed batch, never in a provider-visible field.
    pub(super) fn tag_batch(&self, request: &mut ModelRequest, ordinal: usize) {
        for part in &mut request.parts {
            if let ModelRequestPart::ModelResponse(response) = part {
                if response.vendor_details.is_none()
                    && response.parts.iter().all(|part| match part {
                        ModelResponsePart::Text(text) => text.provider_details.is_none(),
                        ModelResponsePart::ToolCall(call) => call.provider_details.is_none(),
                        _ => false,
                    })
                {
                    response.vendor_details =
                        Some(serde_json::json!({(BINDING):self.target.binding()}));
                }
                if let Some(Value::Object(details)) = &mut response.vendor_details {
                    let raw: Vec<_> = response
                        .parts
                        .iter()
                        .enumerate()
                        .filter_map(|(index, part)| match part {
                            ModelResponsePart::ToolCall(call)
                                if matches!(
                                    call.args,
                                    serdes_ai::core::messages::ToolCallArgs::String(_)
                                ) =>
                            {
                                Some(index)
                            }
                            _ => None,
                        })
                        .collect();
                    details.insert(
                        COORDINATES.into(),
                        serde_json::json!([self.branch, self.turn, ordinal, raw]),
                    );
                }
            }
        }
    }
}

/// Untagged serdes tool arguments decode both string variants as JSON. Only
/// authenticated raw slots may be converted back to raw text.
fn coordinates(response: &mut ModelResponse) -> Result<Option<(String, u64, u64)>, StoreError> {
    use serdes_ai::core::messages::ToolCallArgs;
    let Some(value) = response
        .vendor_details
        .as_mut()
        .and_then(Value::as_object_mut)
        .and_then(|d| d.remove(COORDINATES))
    else {
        return Ok(None);
    };
    let invalid = || StoreError::Corrupt("invalid tool batch metadata".into());
    let (branch, turn, batch, raw): (String, u64, u64, Vec<usize>) =
        serde_json::from_value(value).map_err(|_| invalid())?;
    for index in raw {
        let Some(ModelResponsePart::ToolCall(call)) = response.parts.get_mut(index) else {
            return Err(invalid());
        };
        match &mut call.args {
            ToolCallArgs::Json(Value::String(text)) => {
                call.args = ToolCallArgs::String(mem::take(text))
            }
            ToolCallArgs::String(_) => {}
            _ => return Err(invalid()),
        }
    }
    Ok(Some((branch, turn, batch)))
}

/// The saved prefix stores whole records. Determine the uninterrupted suffix
/// once, so returning to a previous model cannot revive an older continuation.
#[derive(PartialEq, Eq)]
pub(super) struct Plan {
    target: ReplayTarget,
    journal: String,
    first: u64,
}

impl Plan {
    pub(super) fn new<'a>(
        replies: impl Iterator<Item = &'a ReplyTag>,
        target: ReplayTarget,
        journal: &str,
        contract: &str,
    ) -> Arc<Self> {
        let mut first = 0;
        for (index, tag) in replies.enumerate() {
            if tag.binding.as_deref() != Some(target.binding())
                && tag.contract.as_deref() != Some(contract)
            {
                first = index as u64 + 1;
            }
        }
        Arc::new(Self {
            target,
            journal: journal.to_owned(),
            first,
        })
    }

    pub(super) fn pass(self: &Arc<Self>) -> Pass {
        Pass {
            plan: Arc::clone(self),
            ids: Projection::new(self.target.clone()),
            batch: 0,
            turn: 0,
        }
    }
}

#[derive(Clone)]
pub(super) struct Pass {
    plan: Arc<Plan>,
    ids: Projection,
    batch: u64,
    turn: u64,
}

impl Pass {
    pub(super) fn follows(&self, plan: &Plan) -> bool {
        *self.plan == *plan
    }

    pub(super) fn apply(&mut self, request: &mut ModelRequest) -> Result<(), StoreError> {
        for part in &mut request.parts {
            match part {
                ModelRequestPart::ModelResponse(response) => {
                    let origin = coordinates(response)?;
                    let compatible = self.batch >= self.plan.first
                        && bound(response) == Some(self.plan.target.binding());
                    if compatible {
                        if let Some(Value::Object(details)) = &mut response.vendor_details {
                            details.remove(BINDING);
                        }
                    } else {
                        public_only(response)?;
                    }
                    // Public-only records without origin tags (including a seed)
                    // use their pinned stream position and never authorize replay.
                    let (branch, turn, batch) = origin.as_ref().map_or(
                        ("prefix", self.turn, self.batch),
                        |(branch, turn, batch)| (branch.as_str(), *turn, *batch),
                    );
                    let key = BatchKey {
                        journal: &self.plan.journal,
                        branch,
                        turn,
                        batch,
                    };
                    self.ids.calls(key, response, compatible)?;
                    self.batch += 1;
                }
                ModelRequestPart::ToolReturn(result) => self.ids.returned(result)?,
                ModelRequestPart::UserPrompt(_) => {
                    self.finish()?;
                    if request.kind != crate::session::log_file::nudge::MARKER {
                        self.turn += 1;
                    }
                }
                _ => self.finish()?,
            }
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<(), StoreError> {
        Ok(self.ids.finish()?)
    }
}

pub(super) fn public_only(response: &mut ModelResponse) -> Result<(), StoreError> {
    response.vendor_details = None;
    response.vendor_id = None;
    response.model_name = None;
    response.usage = None;
    response
        .parts
        .retain(|part| !matches!(part, ModelResponsePart::Thinking(_)));
    for part in &mut response.parts {
        match part {
            ModelResponsePart::Text(text) => {
                text.id = None;
                text.provider_details = None;
            }
            ModelResponsePart::ToolCall(call) => {
                call.id = None;
                call.provider_details = None;
            }
            _ => {
                return Err(StoreError::Corrupt(
                    "unsupported portable assistant part".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
