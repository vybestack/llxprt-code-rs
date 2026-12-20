//! A fallible, forward-only sequence of neutral requests.
//!
//! The saved prefix cursor and an in-memory slice both implement it, so a pass over a
//! history (legality, quoting, hashing, sizing, provider serialization) is written once
//! and runs record by record. A source lends one request until the next step; callers
//! cannot keep a borrowed record across steps.

use serdes_ai::core::ModelRequest;
use std::convert::Infallible;
use std::marker::PhantomData;

pub trait RequestSource {
    /// Forward the reader's own error until the consumer translates it.
    type Error: std::error::Error;

    /// Move to the next request. `Ok(false)` is a verified end of input. After an error
    /// the source stays failed and never yields another record.
    fn advance(&mut self) -> Result<bool, Self::Error>;

    /// The request the last successful [`advance`](Self::advance) reached.
    ///
    /// # Panics
    /// When no request is current: before the first `advance`, or after the end.
    fn current(&self) -> &ModelRequest;

    /// The next request, `Ok(None)` at a verified end of input.
    fn next_request(&mut self) -> Result<Option<&ModelRequest>, Self::Error> {
        if self.advance()? {
            Ok(Some(self.current()))
        } else {
            Ok(None)
        }
    }
}

/// An in-memory slice as a source.
pub struct SliceSource<'a, E = Infallible> {
    requests: &'a [ModelRequest],
    next: usize,
    error: PhantomData<fn() -> E>,
}

impl<'a> SliceSource<'a> {
    #[must_use]
    pub fn new(requests: &'a [ModelRequest]) -> Self {
        Self::with_error(requests)
    }
}

impl<'a, E> SliceSource<'a, E> {
    /// A slice never fails, but can share the error type of a fallible source.
    #[must_use]
    pub fn with_error(requests: &'a [ModelRequest]) -> Self {
        Self {
            requests,
            next: 0,
            error: PhantomData,
        }
    }
}

impl<E: std::error::Error> RequestSource for SliceSource<'_, E> {
    type Error = E;

    fn advance(&mut self) -> Result<bool, Self::Error> {
        if self.next >= self.requests.len() {
            return Ok(false);
        }
        self.next += 1;
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        &self.requests[self.next - 1]
    }
}

impl<T: RequestSource + ?Sized> RequestSource for Box<T> {
    type Error = T::Error;

    fn advance(&mut self) -> Result<bool, Self::Error> {
        (**self).advance()
    }

    fn current(&self) -> &ModelRequest {
        (**self).current()
    }
}

/// Two sources in order: the saved prefix, then requests that are not saved yet.
pub struct Chain<A, B> {
    first: A,
    second: B,
    in_second: bool,
}

impl<A: RequestSource, B: RequestSource<Error = A::Error>> Chain<A, B> {
    #[must_use]
    pub fn new(first: A, second: B) -> Self {
        Self {
            first,
            second,
            in_second: false,
        }
    }
}

impl<A: RequestSource, B: RequestSource<Error = A::Error>> RequestSource for Chain<A, B> {
    type Error = A::Error;

    fn advance(&mut self) -> Result<bool, Self::Error> {
        if !self.in_second {
            if self.first.advance()? {
                return Ok(true);
            }
            self.in_second = true;
        }
        self.second.advance()
    }

    fn current(&self) -> &ModelRequest {
        if self.in_second {
            self.second.current()
        } else {
            self.first.current()
        }
    }
}

use serde::{Deserialize, Serialize};
use serdes_ai::core::{
    messages::ToolCallArgs, ModelResponse, ModelResponsePart, ToolCallPart, ToolReturnPart,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

/// Authenticated by the journal together with the extent reference. The digest
/// keeps endpoint details out of replay metadata.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplayTarget(String);

impl ReplayTarget {
    #[must_use]
    pub fn new(provider: &str, api: &str, endpoint: &str, model: &str, codec: &str) -> Self {
        Self(digest(&[provider, api, endpoint, model, codec]))
    }

    pub(crate) fn binding(&self) -> &str {
        &self.0
    }
}

fn digest(fields: &[&str]) -> String {
    let mut hash = Sha256::new();
    for field in fields {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field.as_bytes());
    }
    format!("{:x}", hash.finalize())
}

/// Stable origin coordinates, not the turn or branch currently being sent.
#[derive(Clone, Copy)]
pub struct BatchKey<'a> {
    pub journal: &'a str,
    pub branch: &'a str,
    pub turn: u64,
    pub batch: u64,
}

/// ToolCallArgs is untagged on the wire. Persist the discriminant explicitly,
/// including for raw strings that happen to be valid JSON.
#[derive(Serialize, Deserialize)]
enum Arguments {
    Raw(String),
    Json(serde_json::Value),
}

#[derive(Serialize, Deserialize)]
enum PortablePart {
    Text {
        content: String,
        metadata: bool,
    },
    Call {
        name: String,
        wire: String,
        arguments: Arguments,
        metadata: bool,
    },
    Thinking,
}

/// Public part sequence for a single assistant batch. Private slots address
/// independent records by batch and part ordinal, never by a provider ID.
#[derive(Serialize, Deserialize)]
pub struct PortableBatch {
    // The neutral request hash includes the original timestamp, even on routes
    // that omit it from the wire. Replaying must not sample a new timestamp.
    timestamp: String,
    parts: Vec<PortablePart>,
}

/// Portable history that breaks its recorded shape or tool-pairing rules. Storage
/// maps it into its own error; this module stays independent of the session store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidPortableHistory;

impl std::fmt::Display for InvalidPortableHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid portable history")
    }
}

impl std::error::Error for InvalidPortableHistory {}

fn invalid() -> InvalidPortableHistory {
    InvalidPortableHistory
}

impl PortableBatch {
    /// Stage private parts separately. Text and call slots carry only their
    /// provider metadata in the private record, not a second copy of public data.
    pub fn capture<E: From<InvalidPortableHistory>>(
        response: &ModelResponse,
        mut stage: impl FnMut(usize, ModelResponsePart) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut parts = Vec::new();
        for (index, part) in response.parts.iter().enumerate() {
            parts.push(match part {
                ModelResponsePart::Thinking(_) => {
                    stage(index, part.clone())?;
                    PortablePart::Thinking
                }
                ModelResponsePart::Text(text) => {
                    let metadata = text.provider_details.is_some() || text.id.is_some();
                    if metadata {
                        let mut slot = serdes_ai::core::TextPart::new("");
                        slot.id.clone_from(&text.id);
                        slot.provider_details.clone_from(&text.provider_details);
                        stage(index, ModelResponsePart::Text(slot))?;
                    }
                    PortablePart::Text {
                        content: text.content.clone(),
                        metadata,
                    }
                }
                ModelResponsePart::ToolCall(call) => {
                    let metadata = call.provider_details.is_some() || call.id.is_some();
                    if metadata {
                        let mut slot =
                            ToolCallPart::new("", ToolCallArgs::Json(serde_json::Value::Null));
                        slot.id.clone_from(&call.id);
                        slot.provider_details.clone_from(&call.provider_details);
                        stage(index, ModelResponsePart::ToolCall(slot))?;
                    }
                    PortablePart::Call {
                        name: call.tool_name.clone(),
                        wire: call.tool_call_id.clone().ok_or_else(invalid)?,
                        metadata,
                        arguments: match &call.args {
                            ToolCallArgs::String(raw) => Arguments::Raw(raw.clone()),
                            ToolCallArgs::Json(json) => Arguments::Json(json.clone()),
                        },
                    }
                }
                _ => return Err(invalid().into()),
            });
        }
        Ok(Self {
            timestamp: response.timestamp.to_rfc3339(),
            parts,
        })
    }
}

/// One pass over a pinned view. Drop the pass on any error. Only the current
/// parallel batch and bounded collision fingerprints survive between records.
pub struct Projection {
    target: ReplayTarget,
    pending: BTreeMap<String, (String, String)>,
    seen: BTreeSet<[u8; 32]>,
}

impl Projection {
    #[must_use]
    pub fn new(target: ReplayTarget) -> Self {
        Self {
            target,
            pending: BTreeMap::new(),
            seen: BTreeSet::new(),
        }
    }

    /// Supply an origin only for authenticated tags in the active continuation
    /// scope. Incompatible slots never invoke the payload reader.
    pub fn assistant<E: From<InvalidPortableHistory>>(
        &mut self,
        key: BatchKey<'_>,
        origin: Option<&ReplayTarget>,
        batch: PortableBatch,
        mut read: impl FnMut(usize) -> Result<ModelResponsePart, E>,
    ) -> Result<ModelResponse, E> {
        let compatible = origin == Some(&self.target);
        let mut response = ModelResponse::new();
        response.timestamp = batch.timestamp.parse().map_err(|_| invalid())?;
        for (index, part) in batch.parts.into_iter().enumerate() {
            response.parts.push(match part {
                PortablePart::Thinking if !compatible => continue,
                PortablePart::Thinking => {
                    let part @ ModelResponsePart::Thinking(_) = read(index)? else {
                        return Err(invalid().into());
                    };
                    part
                }
                PortablePart::Text { content, metadata } => {
                    let mut text = serdes_ai::core::TextPart::new(content);
                    if compatible && metadata {
                        let ModelResponsePart::Text(slot) = read(index)? else {
                            return Err(invalid().into());
                        };
                        text.id = slot.id;
                        text.provider_details = slot.provider_details;
                    }
                    ModelResponsePart::Text(text)
                }
                PortablePart::Call {
                    name,
                    wire,
                    arguments,
                    metadata,
                } => {
                    let args = match arguments {
                        Arguments::Raw(raw) => ToolCallArgs::String(raw),
                        Arguments::Json(json) => ToolCallArgs::Json(json),
                    };
                    let mut call = ToolCallPart::new(name, args).with_tool_call_id(wire);
                    if compatible && metadata {
                        let ModelResponsePart::ToolCall(slot) = read(index)? else {
                            return Err(invalid().into());
                        };
                        call.id = slot.id;
                        call.provider_details = slot.provider_details;
                    }
                    ModelResponsePart::ToolCall(call)
                }
            });
        }
        self.calls(key, &mut response, compatible)?;
        Ok(response)
    }

    pub(crate) fn calls(
        &mut self,
        key: BatchKey<'_>,
        response: &mut ModelResponse,
        compatible: bool,
    ) -> Result<(), InvalidPortableHistory> {
        self.finish()?;
        for part in &mut response.parts {
            let ModelResponsePart::ToolCall(call) = part else {
                continue;
            };
            let id = call.tool_call_id.as_mut().ok_or_else(invalid)?;
            if id.is_empty()
                || id.len() > crate::limits::MAX_TOOL_CALL_ID_BYTES
                || call.tool_name.len() > crate::limits::MAX_TOOL_NAME_BYTES
                || !crate::limits::is_safe_tool_name(&call.tool_name)
                || self.seen.len() >= crate::limits::LEGAL_IDS_MAX
            {
                return Err(invalid());
            }
            let wire = if compatible {
                id.clone()
            } else {
                let hash = digest(&[
                    "call-v1",
                    key.journal,
                    key.branch,
                    &key.turn.to_string(),
                    &key.batch.to_string(),
                    &self.pending.len().to_string(),
                    self.target.binding(),
                ]);
                format!("call_{}", &hash[..32])
            };
            if !self.seen.insert(Sha256::digest(wire.as_bytes()).into())
                || self
                    .pending
                    .insert(id.clone(), (call.tool_name.clone(), wire.clone()))
                    .is_some()
            {
                return Err(invalid());
            }
            *id = wire;
        }
        Ok(())
    }

    /// Preserve recorded return order, including results that arrived out of order.
    pub fn returned(&mut self, result: &mut ToolReturnPart) -> Result<(), InvalidPortableHistory> {
        let id = result.tool_call_id.as_mut().ok_or_else(invalid)?;
        let (name, target) = self.pending.remove(id).ok_or_else(invalid)?;
        if name != result.tool_name {
            return Err(invalid());
        }
        *id = target;
        Ok(())
    }

    /// Required before crossing a group boundary or accepting end of input.
    pub fn finish(&self) -> Result<(), InvalidPortableHistory> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(invalid())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Error, ErrorKind};

    struct Truncated;

    impl RequestSource for Truncated {
        type Error = Error;

        fn advance(&mut self) -> Result<bool, Self::Error> {
            Err(ErrorKind::UnexpectedEof.into())
        }

        fn current(&self) -> &ModelRequest {
            panic!("a failed source has no current request")
        }
    }

    #[test]
    fn a_boxed_chain_preserves_the_source_error_and_never_reads_past_it() {
        let tail = [ModelRequest::new()];
        let mut source: Box<dyn RequestSource<Error = Error>> =
            Box::new(Chain::new(Truncated, SliceSource::with_error(&tail)));
        for _ in 0..2 {
            let error = source.next_request().unwrap_err();
            assert_eq!(error.kind(), ErrorKind::UnexpectedEof);
        }
    }
}
