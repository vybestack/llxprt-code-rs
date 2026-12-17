//! Bind private continuation to the resolved route/model; never replay on a switch.
use crate::adapter::{BackendError, ChatBackend, ModelFuture};
use serdes_ai::core::{ModelRequest, ModelRequestPart};
use serdes_ai::models::history::{RecordFeed, RecordSource, SharedHistory, SourceError};
use sha2::{Digest, Sha256};

pub(super) struct BoundBackend {
    inner: Box<dyn ChatBackend>,
    binding: String,
    contract: crate::telemetry::bounds::RequestContract,
    max_output_tokens: Option<u64>,
}

impl BoundBackend {
    pub(super) fn new(inner: Box<dyn ChatBackend>, profile: &crate::profile::Profile) -> Self {
        let identity = format!(
            "{}\0{:?}\0{}\0{}",
            profile.provider_selection.as_str(),
            profile.api_selection,
            profile.model,
            profile
                .ephemeral
                .base_url
                .as_ref()
                .map_or("default", |u| u.full())
        );
        let contract_identity = format!(
            "{identity}\0{:?}\0{:?}\0{:?}\0{:?}\0{:?}",
            profile.model_params,
            profile.anthropic_settings,
            profile.codex_settings,
            profile.openai_responses_settings,
            profile.ephemeral.max_output_tokens
        );
        let anthropic = profile.provider_selection.as_str() == "anthropic";
        let contract = crate::telemetry::bounds::RequestContract {
            identity: format!("{:x}", Sha256::digest(contract_identity.as_bytes())),
            serializer_version: 1,
            render_version: 1,
            margin_version: crate::telemetry::bounds::MARGIN_VERSION,
            tokenizer: None,
            tokenizer_version: None,
            input_accounting: if anthropic {
                "input_excludes_cache_reads_and_creation"
            } else {
                "input_includes_cache_reads"
            }
            .into(),
        };
        Self {
            inner,
            contract,
            max_output_tokens: profile.ephemeral.max_output_tokens,
            binding: format!("{:x}", Sha256::digest(identity.as_bytes())),
        }
    }
}

fn has_binding(requests: &[ModelRequest]) -> bool {
    requests.iter().flat_map(|r| &r.parts).any(|part| {
        let ModelRequestPart::ModelResponse(response) = part else {
            return false;
        };
        response
            .vendor_details
            .as_ref()
            .is_some_and(|details| details.get("host_reasoning_binding").is_some())
    })
}

const BINDING_MISMATCH: &str = "reasoning continuation route/model mismatch; no request sent";

/// Removes the host-only binding from one record, refusing one bound to another route.
fn strip_binding(request: &mut ModelRequest, binding: &str) -> Result<(), &'static str> {
    for part in request.parts.iter_mut() {
        if let ModelRequestPart::ModelResponse(response) = part {
            if let Some(details) = &mut response.vendor_details {
                if let Some(bound) = details.get("host_reasoning_binding") {
                    if bound.as_str() != Some(binding) {
                        return Err(BINDING_MISMATCH);
                    }
                }
                if let Some(details) = details.as_object_mut() {
                    details.remove("host_reasoning_binding");
                }
            }
        }
    }
    Ok(())
}

/// A feed whose bound records are projected as they are read, exactly as `request` projects a
/// resident history.
struct BoundFeed {
    inner: std::sync::Arc<dyn RecordFeed>,
    binding: String,
}

impl RecordFeed for BoundFeed {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        Ok(Box::new(BoundSource {
            inner: self.inner.open()?,
            binding: self.binding.clone(),
            current: None,
        }))
    }
}

struct BoundSource {
    inner: Box<dyn RecordSource>,
    binding: String,
    current: Option<ModelRequest>,
}

impl RecordSource for BoundSource {
    fn advance(&mut self) -> Result<bool, SourceError> {
        self.current = None;
        if !self.inner.advance()? {
            return Ok(false);
        }
        if has_binding(std::slice::from_ref(self.inner.current())) {
            let mut request = self.inner.current().clone();
            strip_binding(&mut request, &self.binding)
                .map_err(|reason| SourceError(reason.to_string()))?;
            self.current = Some(request);
        }
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        self.current
            .as_ref()
            .unwrap_or_else(|| self.inner.current())
    }
}

/// One pass before any connection: a bound record for another route is refused here, so no
/// body is started for it.
fn check_bindings(feed: &dyn RecordFeed, binding: &str) -> Result<(), BackendError> {
    let mut source = feed
        .open()
        .map_err(|error| BackendError::from(error.to_string()))?;
    while source
        .advance()
        .map_err(|error| BackendError::from(error.to_string()))?
    {
        if has_binding(std::slice::from_ref(source.current())) {
            let mut request = source.current().clone();
            strip_binding(&mut request, binding)?;
        }
    }
    Ok(())
}

impl ChatBackend for BoundBackend {
    fn supports_context_handles(&self) -> bool {
        true
    }
    fn max_output_tokens(&self) -> Option<u64> {
        self.max_output_tokens
    }
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        self.inner.provider_class()
    }

    fn set_context_epoch(&self, epoch: u64) {
        self.inner.set_context_epoch(epoch);
    }
    fn request_contract(&self) -> Option<crate::telemetry::bounds::RequestContract> {
        Some(self.contract.clone())
    }
    fn streams_response(&self) -> bool {
        self.inner.streams_response()
    }
    fn stream_interruption(&self) -> Option<usize> {
        self.inner.stream_interruption()
    }
    fn tool_error_prefix(&self) -> &'static str {
        self.inner.tool_error_prefix()
    }
    fn request_calls(&self) -> usize {
        self.inner.request_calls()
    }
    fn streams_history(&self) -> bool {
        self.inner.streams_history()
    }
    fn request_records<'a>(
        &'a self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            check_bindings(feed.as_ref(), &self.binding)?;
            let feed: std::sync::Arc<dyn RecordFeed> = std::sync::Arc::new(BoundFeed {
                inner: feed,
                binding: self.binding.clone(),
            });
            let mut result = self.inner.request_records(feed, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(&self.binding);
            }
            Ok(result)
        })
    }
    fn request<'a>(
        &'a self,
        requests: &'a [ModelRequest],
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            // Most requests carry no host binding, so pass those through without
            // cloning the complete history. Bound continuations need a private wire
            // projection with the host-only marker removed.
            let mut projected = has_binding(requests).then(|| requests.to_vec());
            if let Some(projected) = &mut projected {
                for part in projected.iter_mut().flat_map(|r| &mut r.parts) {
                    if let ModelRequestPart::ModelResponse(response) = part {
                        if let Some(details) = &mut response.vendor_details {
                            if let Some(binding) = details.get("host_reasoning_binding") {
                                if binding.as_str() != Some(&self.binding) {
                                    return Err(
                                        "reasoning continuation route/model mismatch; no request sent"
                                            .into(),
                                    );
                                }
                            }
                            if let Some(details) = details.as_object_mut() {
                                details.remove("host_reasoning_binding");
                            }
                        }
                    }
                }
            }
            let requests = projected.as_deref().unwrap_or(requests);
            let mut result = self.inner.request(requests, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(&self.binding);
            }
            Ok(result)
        })
    }

    fn request_shared<'a>(
        &'a self,
        history: &'a SharedHistory,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            // A bound continuation needs the private projection of `request`.
            if has_binding(history) {
                return self.request(history, tools).await;
            }
            let mut result = self.inner.request_shared(history, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(&self.binding);
            }
            Ok(result)
        })
    }
}
