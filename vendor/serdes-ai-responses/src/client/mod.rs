//! Client-side `Model` implementation for the OpenAI Responses protocol.
//!
//! [`OpenResponsesModel`] drives a Responses API endpoint (OpenAI, a codex
//! endpoint, or any Open Responses-compatible server) over websockets or
//! plain HTTP, and keeps conversation state in the session so each turn only
//! sends the new input items.

mod assembler;
mod lifecycle;
mod sse;
mod sse_json;

use crate::convert::{history_to_wire, tool_choice_to_wire, tool_to_wire, CodexInputs};
use crate::error::{codes, WsErrorEnvelope};
use crate::types::{
    CreateResponseRequest, ReasoningSettings, ResponseObject, ResponseStatus, StreamEvent,
};
use async_trait::async_trait;
use futures::StreamExt;
use serde::Serialize;
use serdes_ai_core::messages::{ModelRequest, ModelRequestPart, ModelResponseStreamEvent};
use serdes_ai_core::FinishReason;
use serdes_ai_core::{ModelResponse, ModelSettings, RequestUsage};
use serdes_ai_models::model::{Model, ModelRequestParameters, StreamedResponse};
use serdes_ai_models::profile::{openai_gpt4o_profile, ModelProfile};
use serdes_ai_models::ModelError;
use serdes_ai_streaming::websocket::{WebSocketConfig, WebSocketStream, WsStreamMessage};
use serdes_ai_tools::ToolDefinition;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;

/// Dropping a request or its stream must cancel the one owning HTTP task.
struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Transport used to reach the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Transport {
    /// Websocket (`wss://`/`ws://`): session-stateful turns with
    /// `store: false` and delta-only input. This is the transport the codex
    /// CLI and Open Responses servers are designed around.
    #[default]
    WebSocket,
    /// HTTP (`https://`/`http://`): stateful chaining via `store: true` and
    /// `previous_response_id` on each `POST`.
    Http,
}

impl Transport {
    /// Infer the transport from a URL scheme.
    #[must_use]
    pub fn from_url(url: &str) -> Self {
        if url.starts_with("http://") || url.starts_with("https://") {
            Self::Http
        } else {
            Self::WebSocket
        }
    }
}

/// The wire frame that initiates a websocket turn.
///
/// The codex wire form is flat: `type` plus the response parameters at the
/// top level (`{"type":"response.create","model":…,"input":…}`), with no
/// `response` wrapper. The live backend reads `model` from the frame root
/// and reports `None` when it is nested.
#[derive(Serialize)]
struct ResponseCreateFrame<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(flatten)]
    response: &'a CreateResponseRequest,
}

/// How many times a turn may be retried internally (continuation replay
/// after `previous_response_not_found`, reconnect after a connection
/// failure or the server's connection lifetime limit) before the error
/// surfaces.
const MAX_ATTEMPTS: usize = 3;

/// Connection-local session state.
///
/// The websocket variant keeps the socket alive across turns; conversation
/// state (`previous_response_id`, how many requests were already sent) lives
/// here, which is what makes delta-only continuation turns possible. Turns
/// are sequential: the protocol has no way to match interleaved responses.
struct Session {
    socket: Option<WebSocketStream>,
    previous_response_id: Option<String>,
    sent_requests: usize,
}

struct Inner {
    model_name: String,
    endpoint: String,
    transport: Transport,
    codex_http: bool,
    headers: Vec<(String, String)>,
    reasoning: Option<ReasoningSettings>,
    prompt_cache_key: Option<String>,
    http: reqwest::Client,
    profile: ModelProfile,
    session: Mutex<Session>,
}

/// A serdesAI [`Model`] that talks to an OpenAI Responses API endpoint.
///
/// ```no_run
/// # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
/// use serdes_ai_responses::client::OpenResponsesModel;
///
/// // Any Open Responses-compatible websocket endpoint:
/// let model = OpenResponsesModel::new("gpt-5.1-codex-mini", "wss://host/v1/responses")
///     .bearer("sk-…");
///
/// // Or the codex endpoint over HTTP:
/// let model = OpenResponsesModel::new(
///     "gpt-5.1-codex-mini",
///     "https://chatgpt.com/backend-api/codex/responses",
/// )
/// .bearer("oauth-token")
/// .header("chatgpt-account-id", "…");
/// # let _ = (&model, &model);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct OpenResponsesModel {
    inner: Arc<Inner>,
}

/// Where a websocket turn's event stream goes.
///
/// Non-streaming turns collect events for folding; streaming turns forward
/// them through a channel. The sink is async so streaming callers get
/// backpressure instead of dropped events.
#[async_trait]
trait EventSink: Send {
    async fn send(&mut self, event: ModelResponseStreamEvent) -> Result<(), ModelError>;
}

/// Collects events for later folding into a `ModelResponse`.
struct CollectSink(Vec<ModelResponseStreamEvent>);

#[async_trait]
impl EventSink for CollectSink {
    async fn send(&mut self, event: ModelResponseStreamEvent) -> Result<(), ModelError> {
        self.0.push(event);
        Ok(())
    }
}

/// Forwards events to a streaming caller.
struct ChannelSink<'a>(&'a mpsc::Sender<Result<ModelResponseStreamEvent, ModelError>>);

#[async_trait]
impl EventSink for ChannelSink<'_> {
    async fn send(&mut self, event: ModelResponseStreamEvent) -> Result<(), ModelError> {
        self.0
            .send(Ok(event))
            .await
            .map_err(|_| ModelError::Cancelled)
    }
}

impl OpenResponsesModel {
    /// Create a client for `model_name` at `endpoint` (a full `wss://` or
    /// `https://` responses URL). The transport is inferred from the scheme.
    #[must_use]
    pub fn new(model_name: impl Into<String>, endpoint: impl Into<String>) -> Self {
        let model_name = model_name.into();
        let endpoint = endpoint.into();
        let transport = Transport::from_url(&endpoint);
        Self {
            inner: Arc::new(Inner {
                model_name,
                endpoint,
                transport,
                codex_http: false,
                headers: Vec::new(),
                reasoning: None,
                prompt_cache_key: None,
                http: serdes_ai_models::model_http_client_builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("model HTTP client construction must succeed"),
                profile: openai_gpt4o_profile(),
                session: Mutex::new(Session {
                    socket: None,
                    previous_response_id: None,
                    sent_requests: 0,
                }),
            }),
        }
    }

    /// Whether HTTP owns the complete request timeout (headers and body).
    #[must_use]
    pub fn uses_http(&self) -> bool {
        self.inner.transport == Transport::Http
    }

    /// Override the transport inferred from the URL scheme.
    ///
    /// Builder methods must be called before the model is shared (used to
    /// run turns); they panic otherwise.
    #[must_use]
    pub fn with_transport(mut self, transport: Transport) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .transport = transport;
        self
    }

    /// Switch the HTTP transport to the ChatGPT codex wire contract:
    /// `store: false`, SSE streaming, no `max_output_tokens`, and full
    /// input replay every turn (the backend stores nothing, so turns cannot
    /// chain on `previous_response_id`). No effect on the websocket
    /// transport.
    #[must_use]
    pub fn codex_http(mut self) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .codex_http = true;
        self
    }

    /// Authenticate with a bearer token (HTTP `Authorization` header, or the
    /// same header on the websocket handshake).
    #[must_use]
    pub fn bearer(mut self, token: impl Into<String>) -> Self {
        let value = format!("Bearer {}", token.into());
        let inner =
            Arc::get_mut(&mut self.inner).expect("model already in use; configure before sharing");
        inner.headers.retain(|(name, _)| name != "Authorization");
        inner.headers.push(("Authorization".to_string(), value));
        self
    }

    /// Add an arbitrary header (websocket handshake or HTTP request).
    #[must_use]
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        let inner =
            Arc::get_mut(&mut self.inner).expect("model already in use; configure before sharing");
        inner.headers.push((name.into(), value.into()));
        self
    }

    /// Set session prompt-cache routing independently of response continuation.
    #[must_use]
    pub fn with_prompt_cache_key(mut self, key: Option<String>) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .prompt_cache_key = key;
        self
    }

    /// Configure reasoning (effort/summary) for every turn.
    #[must_use]
    pub fn with_reasoning(mut self, reasoning: ReasoningSettings) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .reasoning = Some(reasoning);
        self
    }

    /// Use a custom HTTP client (HTTP transport only).
    #[must_use]
    pub fn with_http_client(mut self, client: reqwest::Client) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .http = client;
        self
    }
}

/// Outcome of one websocket attempt.
enum AttemptOutcome {
    /// The turn reached a terminal event; carries the final response object.
    Finished(Box<ResponseObject>, FinishReason),
    /// Recoverable before any event escaped; retry with adjusted session.
    Retry(RetryKind),
    /// Terminal failure; carries the error to surface.
    Failed(ModelError),
}

/// Recoverable failure modes.
enum RetryKind {
    /// Stale `previous_response_id`: clear continuation, replay everything.
    StaleContinuation,
    /// Socket is dead or rejected: reconnect and replay.
    Reconnect,
}

/// Advance the continuation skip point past the assistant echo.
///
/// After a completed turn the caller appends the response to its local
/// history; with `previous_response_id` chaining the server already has that
/// output, so trailing model-response requests are not re-sent. Only used on
/// chained turns: a fresh session needs the full replay, old assistant
/// output included.
fn continuation_skip(messages: &[ModelRequest], sent: usize) -> usize {
    let mut skip = sent;
    while skip < messages.len()
        && messages[skip]
            .parts
            .iter()
            .all(|part| matches!(part, ModelRequestPart::ModelResponse(_)))
    {
        skip += 1;
    }
    skip
}

/// Run one turn over the websocket transport.
///
/// `sink` receives every model event; events are only emitted once the turn
/// is committed (never across internal retries), so a caller-visible event
/// implies no further replay. Returns the final response object.
async fn run_ws_turn(
    inner: &Inner,
    messages: &[ModelRequest],
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    sink: &mut dyn EventSink,
) -> Result<ResponseObject, ModelError> {
    let mut session = inner.session.lock().await;
    let mut streamed_any = false;
    let mut last_cause: Option<String> = None;

    for _attempt in 0..MAX_ATTEMPTS {
        serdes_ai_models::telemetry::request_sent();
        // Reconnect if needed. A fresh socket means a fresh server-side
        // session, so continuation state from the old socket is void.
        if session.socket.is_none() {
            let mut config = WebSocketConfig::new(inner.endpoint.clone());
            config.headers = inner.headers.clone();
            session.socket = Some(
                WebSocketStream::connect(config)
                    .await
                    .map_err(|e| ModelError::Connection(e.to_string()))?,
            );
            session.previous_response_id = None;
            session.sent_requests = 0;
        }

        let chained = session.previous_response_id.is_some();
        let skip = if chained {
            continuation_skip(messages, session.sent_requests)
        } else {
            0
        };
        let previous = chained.then(|| session.previous_response_id.clone().expect("checked"));
        let request = build_request(inner, messages, settings, params, skip, previous, false)?;
        let frame = ResponseCreateFrame {
            kind: "response.create",
            response: &request,
        };
        tracing::debug!(frame = %serde_json::to_string(&frame).unwrap_or_default(), "sending response.create");

        let socket = session.socket.as_mut().expect("socket ensured above");
        let bytes = serde_json::to_vec(&frame).map_err(ModelError::Serialization)?;
        serdes_ai_models::telemetry::wire_projection(bytes)?;
        let mut outcome = match socket.send_json(&frame).await {
            Ok(()) => None,
            Err(e) => Some(if streamed_any {
                AttemptOutcome::Failed(ModelError::Connection(e.to_string()))
            } else {
                last_cause = Some(e.to_string());
                tracing::warn!(error = %e, "send failed before any event; reconnecting");
                AttemptOutcome::Retry(RetryKind::Reconnect)
            }),
        };
        if outcome.is_none() {
            outcome = Some(read_ws_events(socket, sink, &mut streamed_any).await);
        }

        match outcome.expect("outcome set") {
            AttemptOutcome::Finished(response, _reason) => {
                serdes_ai_models::telemetry::completed_usage(
                    response.usage.as_ref().and_then(|u| u.total_tokens),
                    response
                        .usage
                        .as_ref()
                        .and_then(|u| u.output_tokens_details.as_ref())
                        .and_then(|d| d.reasoning_tokens),
                );
                session.previous_response_id = Some(response.id.clone());
                session.sent_requests = messages.len();
                return Ok(*response);
            }
            AttemptOutcome::Retry(RetryKind::StaleContinuation) => {
                session.previous_response_id = None;
                session.sent_requests = 0;
                continue;
            }
            AttemptOutcome::Retry(RetryKind::Reconnect) => {
                session.socket = None;
                continue;
            }
            AttemptOutcome::Failed(error) => {
                session.socket = None;
                session.previous_response_id = None;
                session.sent_requests = 0;
                return Err(error);
            }
        }
    }

    Err(ModelError::Connection(match last_cause {
        Some(cause) => {
            format!("websocket turn exhausted retries; last cause: {cause}")
        }
        None => "websocket turn exhausted retries".to_string(),
    }))
}

/// Read frames for one attempt, translating events into the sink until the
/// turn reaches a terminal event, a recoverable error, or a failure. The
/// caller owns the session and applies the retry adjustment.
async fn read_ws_events(
    socket: &mut WebSocketStream,
    sink: &mut dyn EventSink,
    streamed_any: &mut bool,
) -> AttemptOutcome {
    let mut lifecycle = lifecycle::Lifecycle::default();
    loop {
        let message = match socket.next_message().await {
            Some(Ok(message)) => message,
            Some(Err(e)) => {
                if !*streamed_any {
                    tracing::warn!(error = %e, "socket error before any event; reconnecting");
                }
                return if *streamed_any {
                    AttemptOutcome::Failed(ModelError::Connection(e.to_string()))
                } else {
                    AttemptOutcome::Retry(RetryKind::Reconnect)
                };
            }
            None => {
                if !*streamed_any {
                    tracing::warn!("socket closed by peer before any event; reconnecting");
                }
                return if *streamed_any {
                    AttemptOutcome::Failed(ModelError::Connection(
                        "connection closed mid-turn".to_string(),
                    ))
                } else {
                    AttemptOutcome::Retry(RetryKind::Reconnect)
                };
            }
        };
        let text = match message {
            WsStreamMessage::Text(text) => {
                if !text.is_empty() {
                    serdes_ai_models::telemetry::first_body();
                }
                text
            }
            WsStreamMessage::Close => {
                if !*streamed_any {
                    tracing::warn!("close frame before any event; reconnecting");
                }
                return if *streamed_any {
                    AttemptOutcome::Failed(ModelError::Connection(
                        "connection closed mid-turn".to_string(),
                    ))
                } else {
                    AttemptOutcome::Retry(RetryKind::Reconnect)
                };
            }
            WsStreamMessage::Ping | WsStreamMessage::Pong | WsStreamMessage::Binary(_) => continue,
        };

        let event = match serde_json::from_str::<StreamEvent>(&text) {
            Ok(event) => event,
            Err(event_error) => match serde_json::from_str::<WsErrorEnvelope>(&text) {
                Ok(envelope) => {
                    let code = envelope.error.code.as_str();
                    if code == codes::PREVIOUS_RESPONSE_NOT_FOUND && !*streamed_any {
                        return AttemptOutcome::Retry(RetryKind::StaleContinuation);
                    }
                    if code == codes::WEBSOCKET_CONNECTION_LIMIT_REACHED && !*streamed_any {
                        return AttemptOutcome::Retry(RetryKind::Reconnect);
                    }
                    return AttemptOutcome::Failed(envelope_error(&envelope));
                }
                Err(envelope_error) => {
                    tracing::warn!(frame = %text, event_error = %event_error, envelope_error = %envelope_error, "unparseable websocket frame");
                    continue;
                }
            },
        };

        let adopted = match lifecycle.validate(&event) {
            Ok(adopted) => adopted,
            Err(error) => return AttemptOutcome::Failed(error),
        };

        // Capture the terminal response object before translation consumes
        // the event; the terminal model event must be the last one sent.
        let mut terminal: Option<(ResponseObject, FinishReason)> = None;
        match &event {
            StreamEvent::ResponseCompleted { response, .. } => {
                terminal = Some((response.clone(), FinishReason::Stop));
            }
            StreamEvent::ResponseIncomplete { response, .. } => {
                terminal = Some((response.clone(), FinishReason::Length));
            }
            StreamEvent::ResponseFailed { response, .. } => {
                return AttemptOutcome::Failed(assembler::failure(response));
            }
            _ => {}
        }

        for translated in adopted
            .into_iter()
            .chain(std::iter::once(event))
            .flat_map(assembler::translate)
        {
            match translated {
                Ok(event) => {
                    if sink.send(event).await.is_err() {
                        return AttemptOutcome::Failed(ModelError::Cancelled);
                    }
                    *streamed_any = true;
                }
                Err(error) => return AttemptOutcome::Failed(error),
            }
        }

        if let Some((response, reason)) = terminal {
            return AttemptOutcome::Finished(Box::new(response), reason);
        }
    }
}
/// Build the request body for a turn.
fn build_request(
    inner: &Inner,
    messages: &[ModelRequest],
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    skip: usize,
    previous_response_id: Option<String>,
    store: bool,
) -> Result<CreateResponseRequest, ModelError> {
    // The codex contract replays the full input: nothing is stored, so no
    // turn can be skipped as already-sent.
    let skip = if inner.codex_http { 0 } else { skip };
    let (instructions, items) = history_to_wire(messages, skip).map_err(client_error)?;
    let input = if items.is_empty() && !inner.codex_http {
        crate::types::ResponseInput::Text(String::new())
    } else {
        crate::types::ResponseInput::Items(items)
    };
    Ok(request_fields(
        inner,
        settings,
        params,
        (instructions, input),
        previous_response_id,
        store,
    ))
}

fn request_fields<I>(
    inner: &Inner,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    (instructions, input): (Option<String>, I),
    previous_response_id: Option<String>,
    store: bool,
) -> CreateResponseRequest<I> {
    let tools: Option<Vec<_>> = if params.tools.is_empty() {
        None
    } else {
        Some(
            params
                .tools
                .iter()
                .map(|tool: &ToolDefinition| tool_to_wire(tool))
                .collect(),
        )
    };
    let (store, previous_response_id, max_output_tokens) = if inner.codex_http {
        // The ChatGPT codex backend stores nothing and rejects the output
        // cap parameter outright.
        (false, None, None)
    } else {
        (store, previous_response_id, settings.max_tokens)
    };
    CreateResponseRequest {
        model: inner.model_name.clone(),
        prompt_cache_key: inner.prompt_cache_key.as_ref().map(|key| {
            let epoch = settings
                .extra
                .as_ref()
                .and_then(|e| e.get("context_epoch"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            if epoch == 0 {
                key.clone()
            } else {
                format!("{key}:epoch:{epoch}")
            }
        }),
        input,
        instructions,
        tools,
        tool_choice: tool_choice_to_wire(params.tool_choice.as_ref()),
        temperature: settings.temperature,
        top_p: settings.top_p,
        max_output_tokens,
        stream: None,
        background: None,
        store: Some(store),
        previous_response_id,
        reasoning: inner.reasoning.clone(),
        parallel_tool_calls: settings.parallel_tool_calls,
        metadata: None,
        user: None,
        truncation: None,
        include: Some(vec!["reasoning.encrypted_content".into()]),
        text: None,
        service_tier: None,
    }
}

/// Map a protocol error onto the retained Serdes model-error surface.
fn client_error(error: crate::error::ResponsesError) -> ModelError {
    response_error(error.code(), error.to_string())
}

/// Map an error envelope onto the retained Serdes model-error surface.
fn envelope_error(envelope: &WsErrorEnvelope) -> ModelError {
    response_error(&envelope.error.code, envelope.error.message.clone())
}

pub(super) fn response_error(code: &str, message: String) -> ModelError {
    match code {
        codes::WEBSOCKET_CONNECTION_LIMIT_REACHED => ModelError::rate_limited(None),
        codes::NOT_FOUND_ERROR | codes::PREVIOUS_RESPONSE_NOT_FOUND => {
            ModelError::NotFound(message)
        }
        _ => ModelError::api_with_code(message, code),
    }
}

#[async_trait]
impl Model for OpenResponsesModel {
    fn name(&self) -> &str {
        &self.inner.model_name
    }

    fn system(&self) -> &str {
        "open-responses"
    }

    async fn request(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        match self.inner.transport {
            Transport::WebSocket => {
                let mut sink = CollectSink(Vec::new());
                let response =
                    run_ws_turn(&self.inner, messages, settings, params, &mut sink).await?;
                Ok(response_from_events(
                    sink.0,
                    &self.inner.model_name,
                    &response.id,
                ))
            }
            Transport::Http if self.inner.codex_http => {
                self.run_codex_http_turn(messages, settings, params).await
            }
            Transport::Http => self.run_http_turn(messages, settings, params).await,
        }
    }

    async fn request_stream(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<StreamedResponse, ModelError> {
        let (tx, rx) = mpsc::channel::<Result<ModelResponseStreamEvent, ModelError>>(64);
        let inner = Arc::clone(&self.inner);
        let messages: Vec<ModelRequest> = messages.to_vec();
        let settings = settings.clone();
        let params = params.clone();

        let task = tokio::spawn(async move {
            let result = match inner.transport {
                Transport::WebSocket => {
                    let mut sink = ChannelSink(&tx);
                    run_ws_turn(&inner, &messages, &settings, &params, &mut sink)
                        .await
                        .map(|_| ())
                }
                Transport::Http => run_http_stream(&inner, &messages, &settings, &params, &tx)
                    .await
                    .map(|_| ()),
            };
            if let Err(error) = result {
                // A failure after events escaped still reaches the caller as
                // an error item; a failure before that is the only item.
                let _ = tx.send(Err(error)).await;
            }
        });

        let abort = AbortOnDrop(task.abort_handle());
        Ok(Box::pin(ReceiverStream::new(rx).map(move |item| {
            let _ = &abort;
            item
        })))
    }

    fn profile(&self) -> &ModelProfile {
        &self.inner.profile
    }
}

/// Fold collected stream events into a complete response.
fn response_from_events(
    events: Vec<ModelResponseStreamEvent>,
    model_name: &str,
    response_id: &str,
) -> ModelResponse {
    use serdes_ai_core::messages::{ModelResponsePart, ModelResponsePartDelta};

    let mut parts: Vec<serdes_ai_core::messages::ModelResponsePart> = Vec::new();
    let mut finish_reason = None;
    let mut usage = None;

    for event in events {
        match event {
            ModelResponseStreamEvent::PartStart(start) => {
                if start.index < parts.len() {
                    parts[start.index] = start.part;
                } else {
                    parts.push(start.part);
                }
            }
            ModelResponseStreamEvent::PartDelta(delta) => {
                if let Some(part) = parts.get_mut(delta.index) {
                    match delta.delta {
                        ModelResponsePartDelta::Text(_)
                        | ModelResponsePartDelta::ToolCall(_)
                        | ModelResponsePartDelta::Thinking(_)
                        | ModelResponsePartDelta::BuiltinToolCall(_) => {
                            let _ = delta.delta.apply(part);
                        }
                    }
                }
            }
            ModelResponseStreamEvent::PartEnd(_) => {}
            ModelResponseStreamEvent::StreamComplete(complete) => {
                finish_reason = Some(complete.finish_reason);
                usage = Some(RequestUsage {
                    request_tokens: complete.input_tokens,
                    response_tokens: complete.output_tokens,
                    total_tokens: match (complete.input_tokens, complete.output_tokens) {
                        (Some(input), Some(output)) => input.checked_add(output),
                        _ => None,
                    },
                    cache_creation_tokens: complete.cache_creation_tokens,
                    cache_read_tokens: complete.cache_read_tokens,
                    details: None,
                });
            }
        }
    }

    // Completed summary arrays are the readable source when supplied. Their
    // private original representation stays in details even when empty; an
    // empty array does not erase readable deltas or encrypted continuation.
    for part in &mut parts {
        if let ModelResponsePart::Thinking(thinking) = part {
            if let Some(summary) = thinking
                .provider_details
                .as_ref()
                .and_then(|d| d.get("summary"))
                .and_then(|v| v.as_array())
            {
                if !summary.is_empty() {
                    thinking.content = summary
                        .iter()
                        .filter_map(|v| v.get("text").and_then(|v| v.as_str()))
                        .collect::<Vec<_>>()
                        .join("\n");
                }
            }
        }
    }

    // The responses wire has no tool-call finish reason: a completed
    // response whose output contains calls is a tool-call turn, so the
    // folded parts decide (mirrors the sibling openai client).
    let finish_reason = if parts
        .iter()
        .any(|part| matches!(part, ModelResponsePart::ToolCall(_)))
    {
        Some(FinishReason::ToolCall)
    } else {
        finish_reason
    };

    ModelResponse {
        parts,
        model_name: Some(model_name.to_string()),
        timestamp: chrono::Utc::now(),
        finish_reason,
        usage,
        vendor_id: Some(response_id.to_string()),
        vendor_details: None,
        kind: "response".to_string(),
    }
}

impl OpenResponsesModel {
    /// One codex HTTP turn: the SSE request runs on a task, its events are
    /// drained and folded into a complete response.
    async fn run_codex_http_turn(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let inputs = CodexInputs::new(messages).map_err(client_error)?;
        let mut request = request_fields(&self.inner, settings, params, inputs, None, false);
        request.stream = Some(true);
        let bytes = serde_json::to_vec(&request).map_err(ModelError::Serialization)?;
        let bytes = serdes_ai_models::telemetry::wire_projection(bytes)?;
        let timeout = settings.timeout;
        let (tx, mut rx) = mpsc::channel::<Result<ModelResponseStreamEvent, ModelError>>(64);
        let inner = Arc::clone(&self.inner);
        let collector = serdes_ai_models::telemetry::current();
        let task = tokio::spawn(async move {
            let future = async {
                let _session = inner.session.lock().await;
                let response = send_http_stream(&inner, bytes.into(), timeout).await?;
                if !response.status().is_success() {
                    let detail =
                        serdes_ai_models::error::TransportDetail::from_response(response).await?;
                    return Err(ModelError::Transport(detail));
                }
                read_http_stream(response, &tx).await
            };
            match collector {
                Some(collector) => collector.scope(future).await,
                None => future.await,
            }
        });
        let _abort = AbortOnDrop(task.abort_handle());
        let mut events = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                Ok(event) => events.push(event),
                Err(error) => return Err(retain_sse_evidence(error, events.len())),
            }
        }
        // `run_http_stream` fails the stream on any wire error; the join
        // result must propagate that error, not just the JoinError.
        let terminal_id = task
            .await
            .map_err(|e| ModelError::Connection(e.to_string()))?
            .map_err(|error| retain_sse_evidence(error, events.len()))?;
        Ok(response_from_events(
            events,
            &self.inner.model_name,
            terminal_id.as_deref().unwrap_or(""),
        ))
    }

    /// Non-streaming HTTP turn with `store: true` chaining (default HTTP
    /// mode; the codex contract uses [`Self::run_codex_http_turn`]).
    async fn run_http_turn(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let inner = &self.inner;
        let mut session = inner.session.lock().await;

        for _attempt in 0..MAX_ATTEMPTS {
            let chained = session.previous_response_id.is_some();
            let skip = if chained {
                continuation_skip(messages, session.sent_requests)
            } else {
                0
            };
            let previous = chained.then(|| session.previous_response_id.clone().expect("checked"));
            let mut request =
                build_request(inner, messages, settings, params, skip, previous, true)?;
            request.stream = Some(false);

            let bytes = serde_json::to_vec(&request).map_err(ModelError::Serialization)?;
            let bytes = serdes_ai_models::telemetry::wire_projection(bytes)?;
            let mut http = inner
                .http
                .post(&inner.endpoint)
                .header("Content-Type", "application/json")
                .body(bytes);
            for (name, value) in &inner.headers {
                http = http.header(name, value);
            }
            if let Some(timeout) = settings.timeout {
                http = http.timeout(timeout);
            }
            serdes_ai_models::telemetry::request_sent();
            let response = http.send().await.map_err(ModelError::from)?;

            if !response.status().is_success() {
                serdes_ai_models::telemetry::headers();
                let detail =
                    serdes_ai_models::error::TransportDetail::from_response(response).await?;
                let body = detail.body_prefix.as_deref().unwrap_or("");
                let code = serde_json::from_str::<crate::error::HttpErrorEnvelope>(body)
                    .ok()
                    .map(|envelope| envelope.error.code)
                    .unwrap_or_default();
                if code == codes::PREVIOUS_RESPONSE_NOT_FOUND && chained {
                    session.previous_response_id = None;
                    session.sent_requests = 0;
                    continue;
                }
                return Err(ModelError::Transport(detail));
            }

            let object: ResponseObject = response.json().await.map_err(|error| {
                if error.is_timeout() || error.is_body() {
                    ModelError::from(error)
                } else {
                    ModelError::InvalidResponse("responses HTTP: invalid response JSON".into())
                }
            })?;
            session.previous_response_id = Some(object.id.clone());
            session.sent_requests = messages.len();
            return Ok(ModelResponse {
                parts: crate::convert::parts_from_output(&object.output),
                model_name: Some(inner.model_name.clone()),
                timestamp: chrono::Utc::now(),
                finish_reason: Some(match object.status {
                    ResponseStatus::Incomplete => FinishReason::Length,
                    ResponseStatus::Failed => FinishReason::Error,
                    _ => FinishReason::Stop,
                }),
                usage: object.usage.map(|usage| RequestUsage {
                    request_tokens: usage.input_tokens,
                    response_tokens: usage.output_tokens,
                    total_tokens: usage.total_tokens,
                    cache_creation_tokens: None,
                    cache_read_tokens: usage
                        .input_tokens_details
                        .and_then(|details| details.cached_tokens),
                    details: None,
                }),
                vendor_id: Some(object.id),
                vendor_details: None,
                kind: "response".to_string(),
            });
        }

        Err(ModelError::Connection(
            "http turn exhausted retries".to_string(),
        ))
    }
}

/// The streaming API preserves already delivered events verbatim. The folded
/// request API cannot return a successful partial response on failure; preserve
/// its progress count in the terminal diagnostic instead of erasing that evidence.
fn retain_sse_evidence(error: ModelError, events: usize) -> ModelError {
    match error {
        ModelError::StreamInterrupted { .. } => ModelError::StreamInterrupted { events },
        ModelError::ProtocolUnsupported(detail) => ModelError::ProtocolUnsupported(format!(
            "{detail}; accumulated {events} stream events (partial response is not completion)"
        )),
        ModelError::InvalidResponse(detail) => ModelError::InvalidResponse(format!(
            "{detail}; accumulated {events} stream events (partial response is not completion)"
        )),
        ModelError::Api { message, code } => ModelError::Api {
            message: format!("{message}; accumulated {events} stream events (partial response is not completion)"),
            code,
        },
        other => other,
    }
}

/// Streaming HTTP turn (SSE). Returns the terminal response id when the
/// stream completed.
///
/// The request is established before any event escapes, so a
/// `previous_response_not_found` on the status line clears the stale chain
/// and replays the full input once, mirroring the non-streaming path. Once
/// the SSE body is being read this transport never replays: public stream
/// events may already have escaped. A typed preterminal transport interruption
/// lets the host reissue only the folded request, whose partial reply never escaped.
async fn run_http_stream(
    inner: &Inner,
    messages: &[ModelRequest],
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    tx: &mpsc::Sender<Result<ModelResponseStreamEvent, ModelError>>,
) -> Result<Option<String>, ModelError> {
    let mut session = inner.session.lock().await;

    let response = loop {
        let chained = session.previous_response_id.is_some();
        let skip = if chained {
            continuation_skip(messages, session.sent_requests)
        } else {
            0
        };
        let previous = chained.then(|| session.previous_response_id.clone().expect("checked"));
        let mut request = build_request(inner, messages, settings, params, skip, previous, true)?;
        request.stream = Some(true);

        let bytes = serde_json::to_vec(&request).map_err(ModelError::Serialization)?;
        let bytes = serdes_ai_models::telemetry::wire_projection(bytes)?;
        let response = send_http_stream(inner, bytes.into(), settings.timeout).await?;
        if response.status().is_success() {
            break response;
        }
        let detail = serdes_ai_models::error::TransportDetail::from_response(response).await?;
        let body = detail.body_prefix.as_deref().unwrap_or("");
        let code = serde_json::from_str::<crate::error::HttpErrorEnvelope>(body)
            .ok()
            .map(|envelope| envelope.error.code)
            .unwrap_or_default();
        if code == codes::PREVIOUS_RESPONSE_NOT_FOUND && chained {
            session.previous_response_id = None;
            session.sent_requests = 0;
            continue;
        }
        return Err(ModelError::Transport(detail));
    };

    let terminal_id = read_http_stream(response, tx).await?;
    if let Some(id) = &terminal_id {
        if !inner.codex_http {
            session.previous_response_id = Some(id.clone());
            session.sent_requests = messages.len();
        }
    }
    Ok(terminal_id)
}

async fn send_http_stream(
    inner: &Inner,
    body: reqwest::Body,
    timeout: Option<std::time::Duration>,
) -> Result<reqwest::Response, ModelError> {
    let mut http = inner
        .http
        .post(&inner.endpoint)
        .header("Content-Type", "application/json")
        .body(body);
    for (name, value) in &inner.headers {
        http = http.header(name, value);
    }
    if let Some(timeout) = timeout {
        http = http.timeout(timeout);
    }
    serdes_ai_models::telemetry::request_sent();
    let response = http.send().await.map_err(ModelError::from)?;
    serdes_ai_models::telemetry::headers();
    Ok(response)
}

async fn read_http_stream(
    response: reqwest::Response,
    tx: &mpsc::Sender<Result<ModelResponseStreamEvent, ModelError>>,
) -> Result<Option<String>, ModelError> {
    let mut byte_stream = response.bytes_stream();
    let mut decoder = sse::Decoder::default();
    let mut lifecycle = lifecycle::Lifecycle::default();
    let mut terminal_id = None;
    let mut pending_terminal = None;
    let mut done = false;
    while let Some(chunk) = byte_stream.next().await {
        let chunk = chunk.map_err(|_| {
            if terminal_id.is_none() {
                ModelError::StreamInterrupted { events: 0 }
            } else {
                ModelError::InvalidResponse(
                    "responses SSE: body read failed after terminal event; request not replayed"
                        .to_string(),
                )
            }
        })?;
        if !chunk.is_empty() {
            serdes_ai_models::telemetry::first_body();
        }
        for byte in chunk {
            let Some(frame) = decoder.byte(byte)? else {
                continue;
            };
            if done {
                return Err(ModelError::InvalidResponse(
                    "responses SSE: frame after DONE".to_string(),
                ));
            }
            let event = match frame {
                sse::Frame::Control => continue,
                sse::Frame::Done if terminal_id.is_some() => {
                    done = true;
                    continue;
                }
                sse::Frame::Done => {
                    return Err(ModelError::InvalidResponse(
                        "responses SSE: DONE before terminal event".to_string(),
                    ))
                }
                sse::Frame::Event(event) => *event,
            };
            if terminal_id.is_some() {
                return Err(ModelError::InvalidResponse(
                    "responses SSE: semantic event after terminal event".to_string(),
                ));
            }
            let adopted = lifecycle.validate(&event)?;
            if let StreamEvent::ResponseCompleted { response, .. }
            | StreamEvent::ResponseIncomplete { response, .. } = &event
            {
                terminal_id = Some(response.id.clone());
                // Completion is a verdict, not progress. Keep it private until
                // the remaining body, DONE ordering and EOF all validate.
                serdes_ai_models::telemetry::completed_usage(
                    response.usage.as_ref().and_then(|u| u.total_tokens),
                    response
                        .usage
                        .as_ref()
                        .and_then(|u| u.output_tokens_details.as_ref())
                        .and_then(|d| d.reasoning_tokens),
                );
                pending_terminal = Some(event);
                continue;
            }
            for translated in adopted
                .into_iter()
                .chain(std::iter::once(event))
                .flat_map(assembler::translate)
            {
                match translated {
                    Ok(event) => {
                        tx.send(Ok(event))
                            .await
                            .map_err(|_| ModelError::Cancelled)?;
                    }
                    Err(error) => {
                        // Error delivered as a stream item; returning Ok
                        // avoids the task re-sending it.
                        let _ = tx.send(Err(error)).await;
                        return Ok(None);
                    }
                }
            }
        }
    }

    decoder.finish()?;

    // The codex backend closes the stream after the terminal response
    // event without a `[DONE]` marker, so a clean EOF after one counts.
    if terminal_id.is_some() {
        for translated in assembler::translate(pending_terminal.expect("terminal retained")) {
            tx.send(translated)
                .await
                .map_err(|_| ModelError::Cancelled)?;
        }
        Ok(terminal_id)
    } else {
        Err(ModelError::StreamInterrupted { events: 0 })
    }
}

#[cfg(test)]
mod tests {
    use super::sse::{Decoder, Frame};

    #[test]
    fn sse_controls_and_annotations_are_transport_only_and_semantic_types_remain_closed() {
        for payload in [
            r#"{"type":"keepalive"}"#,
            r#"{"type":"keepalive","payload":{"tick":1}}"#,
            r#"{"type":"response.not_a_real_event","payload":{"tick":1}}"#,
        ] {
            let mut decoder = Decoder::default();
            let mut controls = 0;
            for byte in format!("data: {payload}\n\n").bytes() {
                if let Some(frame) = decoder.byte(byte).expect("supported keepalive") {
                    assert!(matches!(frame, Frame::Control));
                    controls += 1;
                }
            }
            assert_eq!(controls, 1);
            decoder.finish().unwrap();
        }
        let mut decoder = Decoder::default();
        assert!("data: {\"type\":\"response.output_not_a_real_event\"}\n\n"
            .bytes()
            .try_for_each(|byte| decoder.byte(byte).map(|_| ()))
            .is_err());
    }
    #[test]
    fn epoch_cache_key_changes_only_at_checkpoint_and_disabled_stays_absent() {
        use super::*;
        for enabled in [true, false] {
            let model = OpenResponsesModel::new("fixture", "http://localhost")
                .with_prompt_cache_key(enabled.then(|| "session".to_owned()));
            for epoch in [0, 1, 1, 2] {
                let settings = ModelSettings {
                    extra: Some(serde_json::json!({"context_epoch":epoch})),
                    ..Default::default()
                };
                let request = build_request(
                    &model.inner,
                    &[],
                    &settings,
                    &Default::default(),
                    0,
                    None,
                    false,
                )
                .unwrap();
                let wire = serde_json::to_value(request).unwrap();
                if enabled {
                    let expected = if epoch == 0 {
                        "session".to_owned()
                    } else {
                        format!("session:epoch:{epoch}")
                    };
                    assert_eq!(wire["prompt_cache_key"], expected);
                } else {
                    assert!(wire.get("prompt_cache_key").is_none());
                }
                assert!(wire.get("context_epoch").is_none());
            }
        }
    }
}
