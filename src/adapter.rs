//! Model adapter isolating the `serdes-ai` crate behind a local interface.
//!
//! Only `OpenAIChatModel::request` (Chat Completions) is used. The
//! `stream-first-response-timeout-ms` profile value is mapped into the non-streaming
//! model timeout. `maxOutputTokens`, `temperature`, `top_p`, and `seed` are bound onto
//! the SerdesAI settings; untyped `modelParams` keys travel as a flattened extra map on
//! each request body. Tool schemas are built with
//! `serdes_ai_tools::ObjectJsonSchema` and passed as the `tools` array on every request.
//!
//! The agent talks to the model through the [`ChatBackend`] trait so tests can drive the
//! whole turn loop against a mock with no network.

mod stream_fold;

use crate::model::{ModelConfig, SerdeAiParams, SerdeAiSettings};
use crate::session::RoundRecord;
mod error;
pub use error::BackendError;
use serdes_ai::core::{
    messages::ToolCallArgs,
    messages::{FinishReason, ModelResponse, ModelResponsePart},
    ModelRequest,
};
use serdes_ai::models::history::{RecordFeed, SharedHistory};
use serdes_ai::models::openai::OpenAIChatModel;
use serdes_ai::models::Model as _;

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
    /// Shared assistant accounting includes the private transport representation.
    pub fn assistant_bytes(&self) -> usize {
        self.text
            .len()
            .saturating_add(self.thinking.len())
            .saturating_add(self.continuation.as_ref().map_or(0, |s| s.bytes()))
    }

    /// Scrub provider reasoning before its first lossy bound, including cross-part secrets.
    pub fn from_response(resp: &ModelResponse, secrets: &[String]) -> Self {
        let mut text = String::new();
        let mut thinking = String::new();
        let mut calls = Vec::new();
        for part in &resp.parts {
            match part {
                ModelResponsePart::Thinking(t) => thinking.push_str(&t.content),
                ModelResponsePart::Text(t) => text.push_str(&t.content),
                ModelResponsePart::ToolCall(tc) => {
                    let args_json = match &tc.args {
                        ToolCallArgs::Json(v) => v.to_string(),
                        ToolCallArgs::String(s) => s.clone(),
                    };
                    calls.push(ToolCall {
                        id: tc.tool_call_id.clone().unwrap_or_default(),
                        name: tc.tool_name.clone(),
                        args_json,
                    });
                }
                _ => {}
            }
        }
        let thinking = crate::redact::truncate_utf8(
            crate::redact::scrub_secrets(&thinking, secrets),
            crate::limits::MAX_TURN_ASSISTANT_BYTES,
        );
        let finish_reason = resp.finish_reason.clone();
        let usage = resp
            .usage
            .as_ref()
            .map_or(LlmUsage::default(), |u| LlmUsage {
                request_tokens: u.request_tokens,
                response_tokens: u.response_tokens,
                total_tokens: u.total_tokens,
                reasoning_tokens: u
                    .details
                    .as_ref()
                    .and_then(|d| d.get("reasoning_tokens"))
                    .and_then(serde_json::Value::as_u64),
                cache_creation_tokens: u.cache_creation_tokens,
                cache_read_tokens: u.cache_read_tokens,
            });
        LlmResult {
            continuation: crate::reasoning::Continuation::capture(resp),
            thinking,
            text,
            calls,
            finish_reason,
            usage,
        }
    }
}

/// A cooperatively cancellable model request. Dropping it must release the in-flight
/// transport; implementations must not block the executor. Transport tasks must
/// stay on the caller's runtime so turn teardown cancels them as well.
pub type ModelFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<LlmResult, BackendError>> + 'a>>;

/// The model-facing backend: one request, one round.
pub trait ChatBackend {
    /// The gateway uses this identity before sizing, hashing or dispatch.
    fn replay_target(&self) -> Option<crate::request_source::ReplayTarget> {
        None
    }

    /// A server cursor belongs to exactly one pinned conversation scope.
    fn set_continuation_scope(&self, _scope: &str) {}

    fn needs_resident_frame(&self) -> bool {
        false
    }

    /// Delivery posture is explicit. No provider idempotency is inferred from HTTP.
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        crate::context_gateway::ProviderClass::AtMostOneAttempt
    }
    fn supports_context_handles(&self) -> bool {
        false
    }
    fn max_output_tokens(&self) -> Option<u64> {
        None
    }

    /// The durable checkpoint epoch; providers use it for cache routing only.
    fn set_context_epoch(&self, _epoch: u64) {}

    /// Exact route/model/render contract; absent for backends without wire measurement.
    fn request_contract(&self) -> Option<crate::telemetry::bounds::RequestContract> {
        None
    }

    /// Whether response body events arrive during generation (rather than final JSON).
    fn streams_response(&self) -> bool {
        false
    }

    /// Typed preview posture for this route. `Incremental` only when the
    /// route streams and the profile opted in; every other route is
    /// explicitly round-only with a reason, never silently streamed.
    fn streaming_capability(&self) -> crate::preview::Capability {
        crate::preview::Capability::RoundOnly {
            reason: "route is round-only".to_string(),
        }
    }

    /// Install the provisional preview sink for the next round. The
    /// backend emits only public text / readable thinking while it
    /// streams; tool-call arguments are never previewed.
    fn set_preview_sink(
        &self,
        _sink: std::sync::Arc<std::sync::Mutex<crate::preview::PreviewSink>>,
    ) {
        // Default: no preview. Backends that do not stream ignore the sink.
    }

    /// Install a live preview callback for the next round. Fired from
    /// inside the stream fold, so a held-open stream reaches stderr
    /// before the round returns. Default: no live emission.
    fn set_live_preview(
        &self,
        _live: std::sync::Arc<dyn Fn(&crate::preview::PreviewEvent) + Send + Sync>,
    ) {
    }
    /// Typed preterminal SSE interruption from the most recent request only.
    /// Implementations clear this before every call; ordinary errors never set it.
    fn stream_interruption(&self) -> Option<usize> {
        None
    }

    /// Latest successful completion and cumulative provider-reported cache usage.
    /// This does not emit output or infer counters from request flags.
    fn cache_observation(&self) -> Option<crate::cache_output::Snapshot> {
        None
    }

    /// Must match the provider converter for failed tool returns.
    fn tool_error_prefix(&self) -> &'static str {
        "Error: "
    }

    /// Send the accumulated parts and map the reply. A network/transport error becomes
    /// a structured error; the agent applies bounded retry policy.
    fn request<'a>(
        &'a self,
        requests: &'a [ModelRequest],
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a>;

    /// Send history the caller has handed over for the send. Providers that stream their
    /// body write it from a lease on `history` without copying it; the default borrows it.
    fn request_shared<'a>(
        &'a self,
        history: &'a SharedHistory,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        self.request(history, tools)
    }

    /// Whether this route writes its body from a [`RecordFeed`] one request at a time, so
    /// its history can stay on disk while it is sent.
    fn streams_history(&self) -> bool {
        false
    }

    /// Send history read from `feed` while the body is written. Only routes that report
    /// [`Self::streams_history`] accept it.
    fn request_records<'a>(
        &'a self,
        _feed: std::sync::Arc<dyn RecordFeed>,
        _tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async { Err("this route does not read its history from a feed".into()) })
    }

    /// Cumulative number of [`Self::request`] calls. Defaults to `0`; a mock can
    /// override this so replay-vs-network is asserted offline without an HTTP server.
    fn request_calls(&self) -> usize {
        0
    }
}

/// Turn a [`crate::tools::ToolSpec`] into a serdes-ai tool definition.
pub fn schema_for(t: &crate::tools::ToolSpec) -> serdes_ai::tools::ToolDefinition {
    let mut schema = serde_json::json!({ "type": "object" });
    let mut props = serde_json::Map::new();
    let mut required = Vec::new();
    for (name, js, req) in &t.properties {
        props.insert(name.clone(), js.clone());
        if *req {
            required.push(name.clone());
        }
    }
    schema["properties"] = serde_json::Value::Object(props);
    schema["additionalProperties"] = serde_json::Value::Bool(false);
    if !required.is_empty() {
        schema["required"] = serde_json::Value::Array(
            required
                .into_iter()
                .map(serde_json::Value::String)
                .collect(),
        );
    }
    serdes_ai::tools::ToolDefinition {
        name: t.name.clone(),
        description: t.description.clone(),
        parameters_json_schema: schema,
        strict: None,
        outer_typed_dict_key: None,
    }
}

/// Wraps the SerdesAI OpenAI chat model.
pub struct ModelAdapter {
    inner: OpenAIChatModel,
    context_epoch: std::sync::atomic::AtomicU64,
    timeout: std::time::Duration,
    max_output_tokens: Option<u64>,
    model_params: Option<crate::profile::ModelParams>,
    calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    streaming_enabled: bool,
    preview:
        std::sync::Mutex<Option<std::sync::Arc<std::sync::Mutex<crate::preview::PreviewSink>>>>,
    live_preview: std::sync::Mutex<Option<LivePreviewFn>>,
    /// Events received by the last request if its stream stopped early.
    interrupted: std::sync::Mutex<Option<usize>>,
}

pub(crate) type LivePreviewFn = std::sync::Arc<dyn Fn(&crate::preview::PreviewEvent) + Send + Sync>;

/// Adapter error that maps onto the CLI error surface.
pub struct ModelErrorAdapter {
    pub key: &'static str,
    pub message: String,
    pub code: crate::envelope::Code,
}

impl std::fmt::Display for ModelErrorAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rendered = format!("{}: {}", self.key, self.message);
        f.write_str(&crate::redact::scrub_and_bound_diagnostic(&rendered))
    }
}

impl std::fmt::Debug for ModelErrorAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for ModelErrorAdapter {}
fn wire_effort(
    effort: crate::profile::DsflashEffort,
) -> serdes_ai::models::openai::ChatTemplateReasoningEffort {
    use crate::profile::DsflashEffort as Profile;
    use serdes_ai::models::openai::ChatTemplateReasoningEffort as Wire;
    match effort {
        Profile::Minimal => Wire::Minimal,
        Profile::Low => Wire::Low,
        Profile::Medium => Wire::Medium,
        Profile::High => Wire::High,
        Profile::Xhigh => Wire::Xhigh,
        Profile::Max => Wire::Max,
    }
}

/// Build the adapter from a resolved config; the key is read here and stays on the adapter.
pub fn make_adapter(config: &ModelConfig) -> Result<ModelAdapter, ModelErrorAdapter> {
    let base_url = config.base_url.full().to_string();
    if base_url.trim().is_empty() || base_url == "<redacted>" {
        return Err(ModelErrorAdapter {
            key: "base-url",
            message: "base-url must not be empty".into(),
            code: crate::envelope::Code::Config,
        });
    }
    // The base URL and the resolved key both carry fixed caps, enforced before the
    // adapter is constructed. [`ModelConfig::from_profile`] rejects 4097 bytes with a
    // fixed path-free message; the inline auth-key scrub depends on the 4096 cap, so a
    // longer value can never leak into the transport. The key stays a
    // [`ModelConfig::secret_values`] member by construction.
    if base_url.len() > crate::redact::MAX_ENDPOINT_BYTES {
        return Err(ModelErrorAdapter {
            key: "base-url",
            message: crate::redact::ENDPOINT_CAP_MESSAGE.to_string(),
            code: crate::envelope::Code::Config,
        });
    }
    if config.api_key.len() > crate::redact::MAX_KEY_BYTES {
        return Err(ModelErrorAdapter {
            key: "auth-key",
            message: crate::redact::KEY_CAP_MESSAGE.to_string(),
            code: crate::envelope::Code::Config,
        });
    }
    let timeout = config
        .timeout
        .unwrap_or(std::time::Duration::from_millis(900_000));
    // The structural dsflash discriminator travels as per-model request settings;
    // Standard Chat keeps the default (the wire key stays absent).
    // Unrecognized `modelParams` keys travel as a flattened extra map on the
    // request body (issue 64). The structural dsflash discriminator is a separate
    // typed channel that stays absent for Standard Chat.
    let forwarded = config
        .model_params
        .as_ref()
        .map(|params| params.forwarded.clone())
        .unwrap_or_default();
    let mut request_settings = serdes_ai::models::openai::OpenAIChatModelRequestSettings {
        chat_template_kwargs: None,
        extra: forwarded,
    };
    let mut model = openai_chat_model(&config.model, &config.api_key, &base_url, timeout);
    if let Some(spec) = config
        .model_params
        .as_ref()
        .and_then(|params| params.chat_template_kwargs.as_ref())
    {
        let wire_effort = spec.reasoning_effort.map(wire_effort);
        request_settings.chat_template_kwargs =
            Some(serdes_ai::models::openai::ChatTemplateKwargs {
                enable_thinking: spec.enable_thinking,
                reasoning_effort: wire_effort,
            });
    }
    model = model.with_request_settings(request_settings);
    Ok(ModelAdapter {
        inner: model,
        context_epoch: Default::default(),
        timeout,
        max_output_tokens: config.max_output_tokens,
        model_params: config.model_params.clone(),
        calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        streaming_enabled: config.streaming_enabled,
        preview: std::sync::Mutex::new(None),
        live_preview: std::sync::Mutex::new(None),
        interrupted: std::sync::Mutex::new(None),
    })
}

/// The chat-completions route for a profile base URL: an already-ending `/chat/completions`
/// stays untouched (never doubled), a bare origin keeps the documented `/v1` route, and
/// every declared path prefix (`/v1`, `/api/paas/v4`, `/serverless/v1`, ...) appends the
/// single `/chat/completions` suffix to that prefix.
/// [`crate::model::validate_base_url`] rejected a path that already carries the API
/// suffix, so it never reaches here to be doubled.
pub fn chat_route(base: &str) -> String {
    let t = base.trim_end_matches('/');
    if t.ends_with("/chat/completions") {
        return t.to_string();
    }
    let authority_start = t.find("://").map(|i| i + 3).unwrap_or(0);
    if !t[authority_start..].contains('/') {
        return format!("{t}/v1/chat/completions");
    }
    format!("{t}/chat/completions")
}

/// The fixed cap (bytes) for a base URL. [`crate::model::parse_base_url`] applies
/// the same cap before the adapter is built, so a longer endpoint never reaches
/// [`make_adapter`].
pub fn max_endpoint_bytes() -> usize {
    crate::redact::MAX_ENDPOINT_BYTES
}

/// Construct the SerdesAI OpenAI chat model. The base URL ends in `/v1` and the
/// route joins `/chat/completions`; the stored redacted
/// `scheme://host:port` rendering is never sent as the request URL.
pub fn openai_chat_model(
    model: &str,
    api_key: &str,
    base_url: &str,
    timeout: std::time::Duration,
) -> OpenAIChatModel {
    let normalized = if base_url.ends_with('/') {
        base_url.to_string()
    } else {
        format!("{base_url}/")
    };
    let mut m = OpenAIChatModel::new(model, api_key).with_timeout(timeout);
    let route = chat_route(&normalized);
    m = m.with_base_url(route);
    m
}

impl ModelAdapter {
    /// Send a request and retain structured transport errors for host retry policy.
    fn call_inputs(
        &self,
        tools: &[crate::tools::ToolSpec],
    ) -> (
        serdes_ai::core::ModelSettings,
        serdes_ai::models::ModelRequestParameters,
    ) {
        let tool_defs = tools.iter().map(schema_for).collect::<Vec<_>>();
        let params = SerdeAiParams {
            tools: std::sync::Arc::new(tool_defs),
        };
        let mut settings = SerdeAiSettings {
            timeout: Some(self.timeout),
            max_tokens: self.max_output_tokens,
            model_params: self.model_params.as_ref(),
        }
        .into_model_settings();
        settings.extra.get_or_insert_with(|| serde_json::json!({}))["context_epoch"] =
            serde_json::json!(self
                .context_epoch
                .load(std::sync::atomic::Ordering::Relaxed));
        (settings, params.to_model_request_parameters())
    }

    pub async fn request_async(
        &self,
        history: &SharedHistory,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<LlmResult, BackendError> {
        let (settings, params) = self.call_inputs(tools);
        let resp = self
            .inner
            .request_shared(history, &settings, &params)
            .await
            .map_err(BackendError::from_model)?;
        Ok(LlmResult::from_response(&resp, &[]))
    }

    /// [`Self::request_async`] with the history read from `feed` as the body is written.
    pub async fn request_records_async(
        &self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<LlmResult, BackendError> {
        if self.streaming_enabled {
            return self.request_stream_records_async(feed, tools).await;
        }
        let (settings, params) = self.call_inputs(tools);
        let resp = self
            .inner
            .request_records(feed, &settings, &params)
            .await
            .map_err(BackendError::from_model)?;
        Ok(LlmResult::from_response(&resp, &[]))
    }

    async fn request_stream_records_async(
        &self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<LlmResult, BackendError> {
        let (settings, params) = self.call_inputs(tools);
        let mut stream = self
            .inner
            .request_stream_records(feed, &settings, &params)
            .await
            .map_err(BackendError::from_model)?;
        let sink_arc = self.preview.lock().expect("preview mutex poisoned").clone();
        let sink_ref: Option<&std::sync::Mutex<crate::preview::PreviewSink>> = sink_arc.as_deref();
        let live_arc = self
            .live_preview
            .lock()
            .expect("preview mutex poisoned")
            .clone();
        let live_ref: Option<&crate::preview::LivePreview> = live_arc.as_ref();
        match stream_fold::fold_stream(&mut stream, sink_ref, live_ref).await {
            Ok(resp) => Ok(LlmResult::from_response(&resp, &[])),
            Err(error) => {
                if let serdes_ai::models::ModelError::StreamInterrupted { events } = &error {
                    *self
                        .interrupted
                        .lock()
                        .expect("interruption mutex poisoned") = Some(*events);
                }
                Err(BackendError::from_model(error))
            }
        }
    }
}

impl ChatBackend for ModelAdapter {
    fn supports_context_handles(&self) -> bool {
        true
    }
    fn max_output_tokens(&self) -> Option<u64> {
        self.max_output_tokens
    }
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        use crate::context_gateway::ProviderClass;
        // Loose Chat settings can ask a compatible endpoint to retain or continue state.
        if self.model_params.as_ref().is_some_and(|params| {
            let extra = &params.forwarded;
            extra
                .get("store")
                .is_some_and(|v| v.as_bool() != Some(false) && !v.is_null())
                || ["conversation", "previous_response_id"]
                    .iter()
                    .any(|key| extra.get(*key).is_some_and(|v| !v.is_null()))
        }) {
            ProviderClass::AtMostOneAttempt
        } else {
            ProviderClass::StatelessAttested
        }
    }

    fn set_context_epoch(&self, epoch: u64) {
        self.context_epoch
            .store(epoch, std::sync::atomic::Ordering::Relaxed);
    }
    fn request<'a>(
        &'a self,
        requests: &'a [ModelRequest],
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.request_shared(&SharedHistory::copied_from(requests), tools)
                .await
        })
    }

    fn request_shared<'a>(
        &'a self,
        history: &'a SharedHistory,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.request_async(history, tools).await
        })
    }

    fn streams_history(&self) -> bool {
        true
    }

    fn streaming_capability(&self) -> crate::preview::Capability {
        if self.streaming_enabled {
            crate::preview::Capability::Incremental
        } else {
            crate::preview::Capability::RoundOnly {
                reason: "streaming disabled in profile".to_string(),
            }
        }
    }

    fn set_preview_sink(
        &self,
        sink: std::sync::Arc<std::sync::Mutex<crate::preview::PreviewSink>>,
    ) {
        *self.preview.lock().expect("preview mutex poisoned") = Some(sink);
    }

    fn set_live_preview(&self, live: LivePreviewFn) {
        *self.live_preview.lock().expect("preview mutex poisoned") = Some(live);
    }

    fn stream_interruption(&self) -> Option<usize> {
        self.interrupted
            .lock()
            .expect("interruption mutex poisoned")
            .take()
    }

    fn request_records<'a>(
        &'a self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.request_records_async(feed, tools).await
        })
    }

    fn request_calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// A conservative byte estimate of the serialized tool schemas carried on every request
/// (name + description + the parameters JSON schema plus per-tool JSON framing), folded
/// into the complete-request preflight. The estimate is a serialization over-count
/// with saturated arithmetic, so an oversized schema total can never wrap.
pub fn estimate_tool_schema_bytes(tools: &[crate::tools::ToolSpec]) -> usize {
    tools.iter().fold(0usize, |n, t| {
        let params = serde_json::to_vec(&t.properties)
            .map(|v| v.len())
            .unwrap_or(0);
        n.saturating_add(
            t.name
                .len()
                .saturating_add(t.description.len())
                .saturating_add(params)
                .saturating_add(64),
        )
    })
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
    let mut resp = ModelResponse::new();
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

#[cfg(test)]
mod tests {
    #[test]
    fn public_openai_model_debug_redacts_credentials_and_endpoint_values() {
        let marker = "adapter-debug-secret-marker";
        let model = super::openai_chat_model(
            "model",
            marker,
            &format!("http://127.0.0.1:9/v1?credential={marker}"),
            std::time::Duration::from_secs(1),
        );
        let rendered = format!("{model:?}");
        assert!(!rendered.contains(marker));
        assert!(rendered.contains("[redacted]"));
    }

    #[test]
    fn llm_result_carries_cache_counters_from_response_usage() {
        let mut resp = serdes_ai::core::ModelResponse::new();
        resp.usage = Some(serdes_ai::core::RequestUsage {
            request_tokens: Some(100),
            response_tokens: Some(20),
            total_tokens: Some(120),
            cache_creation_tokens: Some(5),
            cache_read_tokens: Some(80),
            details: None,
        });
        let result = super::LlmResult::from_response(&resp, &[]);
        assert_eq!(result.usage.request_tokens, Some(100));
        assert_eq!(result.usage.response_tokens, Some(20));
        assert_eq!(result.usage.total_tokens, Some(120));
        assert_eq!(result.usage.cache_creation_tokens, Some(5));
        assert_eq!(result.usage.cache_read_tokens, Some(80));

        let none_resp = serdes_ai::core::ModelResponse::new();
        let result = super::LlmResult::from_response(&none_resp, &[]);
        assert_eq!(result.usage, super::LlmUsage::default());
    }
}
