//! The messages that continue a compressed session, read from the history one at a time.
use super::super::over_limit::{is_prompt, stored_calls, use_stored_results};
use super::super::*;
use crate::session::log_file::{self, SeedMessages, Store};
use crate::session::StoreError;
use serdes_ai::core::ModelRequestPart;
use std::borrow::Cow;

enum Item {
    /// The history message at this position, without its private reply parts.
    Kept(usize),
    /// A message that is not in the history in this form.
    Own(ModelRequest),
}

pub(in crate::agent) struct Seed<'h> {
    history: &'h History,
    items: Vec<Item>,
    /// Estimated bytes of each message as it is sent.
    sizes: Vec<usize>,
    /// Where the messages after this turn's prompt start.
    current: usize,
}

fn sent_bytes(request: &ModelRequest) -> usize {
    request_budget::estimate_one_request(&send_projection::request_for_sizing(request))
}

fn public(mut request: Cow<'_, ModelRequest>) -> Result<Cow<'_, ModelRequest>, StoreError> {
    let is_reply = |part: &ModelRequestPart| matches!(part, ModelRequestPart::ModelResponse(_));
    if request.parts.iter().any(is_reply) {
        for part in &mut request.to_mut().parts {
            if let ModelRequestPart::ModelResponse(response) = part {
                send_projection::public_only(response)?;
            }
        }
    }
    Ok(request)
}

impl<'h> Seed<'h> {
    pub(super) fn new(
        history: &'h History,
        kept: &[usize],
        prompt: &str,
    ) -> Result<Self, StoreError> {
        let mut seed = Self {
            history,
            items: Vec::with_capacity(kept.len() + 1),
            sizes: Vec::with_capacity(kept.len() + 1),
            current: 0,
        };
        for &at in kept {
            let request = public(history.record(at)?)?;
            seed.items.push(Item::Kept(at));
            seed.sizes.push(sent_bytes(&request));
            if is_prompt(&request, prompt) {
                seed.current = seed.items.len();
            }
        }
        Ok(seed)
    }

    /// The complete outgoing estimate, tool schemas included.
    pub(in crate::agent) fn total_bytes(&self, tools: &[crate::tools::ToolSpec]) -> usize {
        self.sizes
            .iter()
            .fold(REQUEST_FIXED_OVERHEAD_BYTES, |bytes, size| {
                bytes.saturating_add(*size)
            })
            .saturating_add(crate::adapter::estimate_tool_schema_bytes(tools))
    }

    /// Replaces this turn's results with their stored projections where those are shorter.
    pub(in crate::agent) fn use_stored_results(
        &mut self,
        rounds: &[RoundRecord],
    ) -> Result<bool, StoreError> {
        let calls = stored_calls(rounds);
        let mut changed = false;
        for at in self.current..self.items.len() {
            let Item::Kept(from) = self.items[at] else {
                continue;
            };
            let mut request = public(self.history.record(from)?)?.into_owned();
            if use_stored_results(&mut request, &calls) {
                self.sizes[at] = sent_bytes(&request);
                self.items[at] = Item::Own(request);
                changed = true;
            }
        }
        Ok(changed)
    }

    pub(super) fn insert(&mut self, at: usize, request: ModelRequest) {
        self.sizes.insert(at, sent_bytes(&request));
        self.items.insert(at, Item::Own(request));
    }
}

impl SeedMessages for Seed<'_> {
    fn count(&self) -> usize {
        self.items.len()
    }

    fn message(
        &self,
        store: &Store,
        at: usize,
    ) -> Result<Cow<'_, ModelRequest>, log_file::StoreError> {
        match &self.items[at] {
            Item::Own(request) => Ok(Cow::Borrowed(request)),
            // `new` has already accepted the parts of every kept message.
            Item::Kept(from) => public(self.history.record_in(store, *from)?)
                .map_err(|_| log_file::StoreError::Corrupt),
        }
    }
}
