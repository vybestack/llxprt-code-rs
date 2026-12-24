//! Bind private continuation to the resolved route/model; never replay on a switch.
use crate::adapter::{ChatBackend, ModelFuture};
use serdes_ai::core::ModelRequest;
use serdes_ai::models::history::{RecordFeed, SharedHistory};
use sha2::{Digest, Sha256};

pub(super) struct BoundBackend {
    inner: Box<dyn ChatBackend>,
    target: crate::request_source::ReplayTarget,
    contract: crate::telemetry::bounds::RequestContract,
    max_output_tokens: Option<u64>,
}

impl BoundBackend {
    pub(super) fn new(inner: Box<dyn ChatBackend>, profile: &crate::profile::Profile) -> Self {
        let (target, contract) = route(profile);
        Self {
            inner,
            contract,
            max_output_tokens: profile.ephemeral.max_output_tokens,
            target,
        }
    }
}

/// The replay target and request contract a profile's route sends under.
pub(super) fn route(
    profile: &crate::profile::Profile,
) -> (
    crate::request_source::ReplayTarget,
    crate::telemetry::bounds::RequestContract,
) {
    let target = crate::request_source::ReplayTarget::new(
        profile.provider_selection.as_str(),
        &format!("{:?}", profile.api_selection),
        profile
            .ephemeral
            .base_url
            .as_ref()
            .map_or("default", |u| u.full()),
        &profile.model,
        "serdes-ai-0.2.6/1",
    );
    let identity = target.binding();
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
    (target, contract)
}

impl ChatBackend for BoundBackend {
    fn replay_target(&self) -> Option<crate::request_source::ReplayTarget> {
        Some(self.target.clone())
    }
    fn set_continuation_scope(&self, scope: &str) {
        self.inner.set_continuation_scope(scope);
    }
    fn needs_resident_frame(&self) -> bool {
        self.inner.needs_resident_frame()
    }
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
    fn buckets(&self) -> Option<&dyn crate::adapter::buckets::BucketControl> {
        self.inner.buckets()
    }
    fn stream_interruption(&self) -> Option<usize> {
        self.inner.stream_interruption()
    }
    fn streaming_capability(&self) -> crate::preview::Capability {
        self.inner.streaming_capability()
    }
    fn set_preview_sink(
        &self,
        sink: std::sync::Arc<std::sync::Mutex<crate::preview::PreviewSink>>,
    ) {
        self.inner.set_preview_sink(sink)
    }
    fn set_live_preview(
        &self,
        live: std::sync::Arc<dyn Fn(&crate::preview::PreviewEvent) + Send + Sync>,
    ) {
        self.inner.set_live_preview(live)
    }
    fn tool_error_prefix(&self) -> &'static str {
        self.inner.tool_error_prefix()
    }
    fn request_calls(&self) -> usize {
        self.inner.request_calls()
    }
    fn streams_history(&self) -> bool {
        self.inner.streams_history() || self.needs_resident_frame()
    }
    fn request_records<'a>(
        &'a self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let mut result = self.inner.request_records(feed, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(self.target.binding());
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
            let mut result = self.inner.request(requests, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(self.target.binding());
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
            let mut result = self.inner.request_shared(history, tools).await?;
            if let Some(state) = &mut result.continuation {
                state.bind(self.target.binding());
            }
            Ok(result)
        })
    }
}
