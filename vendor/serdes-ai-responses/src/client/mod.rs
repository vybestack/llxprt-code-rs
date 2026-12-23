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

use crate::convert::{
    emit_request, tool_choice_to_wire, tool_to_wire, validate_user_part, WireInputs,
};
use crate::error::codes;
use crate::types::{
    CreateResponseRequest, ReasoningSettings, ResponseObject, ResponseStatus, StreamEvent,
};
use async_trait::async_trait;
use futures::{FutureExt, StreamExt};
use serde::ser::SerializeSeq as _;
use serde::{Serialize, Serializer};
use serdes_ai_core::messages::{ModelRequest, ModelRequestPart, ModelResponseStreamEvent};
use serdes_ai_core::FinishReason;
use serdes_ai_core::{ModelResponse, ModelSettings, RequestUsage};
use serdes_ai_models::history::{HistoryLease, RecordFeed, RecordSource, SharedHistory};
use serdes_ai_models::model::{Model, ModelRequestParameters, StreamedResponse};
use serdes_ai_models::profile::{openai_gpt4o_profile, ModelProfile};
use serdes_ai_models::upload::{self, Canceller, Upload};
use serdes_ai_models::ModelError;
use serdes_ai_streaming::websocket::{
    TextFragment, WebSocketConfig, WebSocketStream, WsStreamMessage,
};
use serdes_ai_streaming::StreamError;
use serdes_ai_tools::ToolDefinition;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio_stream::wrappers::ReceiverStream;

/// The request body producer a spawned task is currently feeding. The task owns the
/// upload, but an aborted task is only dropped when its runtime next polls it, so the
/// guard that aborts it also cancels the producer directly.
#[derive(Clone, Default)]
struct CancelSlot(Arc<std::sync::Mutex<Option<Canceller>>>);

impl CancelSlot {
    fn set(&self, canceller: Canceller) {
        *self.0.lock().expect("cancel slot mutex") = Some(canceller);
    }

    fn cancel(&self) {
        if let Some(canceller) = self.0.lock().expect("cancel slot mutex").take() {
            canceller.cancel();
        }
    }
}

/// Dropping a request or its stream must cancel the owning task.
struct AbortOnDrop(tokio::task::AbortHandle, CancelSlot);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
        self.1.cancel();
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
struct ResponseCreateFrame<'a, T> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(flatten)]
    response: &'a T,
}

/// How many times an HTTP turn may be sent before the error surfaces.
const MAX_ATTEMPTS: usize = 3;

/// Connection-local session state.
///
/// The websocket variant keeps the socket alive across turns; conversation
/// state (`previous_response_id`, how many requests were already sent) lives
/// here, which is what makes delta-only continuation turns possible. Turns
/// are sequential: the protocol has no way to match interleaved responses.
#[derive(Default)]
struct Session {
    socket: Option<WebSocketStream>,
    /// The handshake headers of the socket. They carry the credential, so
    /// they must never be printed.
    headers: Vec<(String, String)>,
    previous: Option<PreviousResponse>,
    sent_requests: usize,
    scope: Option<String>,
}

/// The completed response the next turn may chain on.
struct PreviousResponse {
    id: String,
    /// Its tool call ids in output order. A host that does not keep the response id
    /// with its reply still keeps these.
    call_ids: Vec<String>,
}

#[derive(Clone)]
struct Inner {
    model_name: String,
    endpoint: String,
    transport: Transport,
    /// The ChatGPT codex wire contract, on either transport.
    codex: bool,
    headers: Vec<(String, String)>,
    reasoning: Option<ReasoningSettings>,
    prompt_cache_key: Option<String>,
    http: reqwest::Client,
    profile: ModelProfile,
    session: Arc<Mutex<Session>>,
    /// Set once the websocket proved unusable. Shared like the session, and
    /// beside it so that `uses_http` can read it without awaiting.
    http_only: Arc<AtomicBool>,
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
                codex: false,
                headers: Vec::new(),
                reasoning: None,
                prompt_cache_key: None,
                http: serdes_ai_models::model_http_client_builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .expect("model HTTP client construction must succeed"),
                profile: openai_gpt4o_profile(),
                session: Arc::default(),
                http_only: Arc::default(),
            }),
        }
    }

    /// Whether HTTP owns the complete request timeout (headers and body).
    #[must_use]
    pub fn uses_http(&self) -> bool {
        self.inner.transport == Transport::Http || self.inner.http_only.load(Ordering::Relaxed)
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

    /// Switch to the ChatGPT codex wire contract: `store: false` and no
    /// `max_output_tokens`. Over HTTP the reply is streamed with SSE and the
    /// full input is replayed every turn, because the backend stores nothing.
    /// Over websockets a turn chains on `previous_response_id` and sends only
    /// the new input, and a failed handshake moves the call to codex HTTP on
    /// the matching URL. Statuses 401, 402 and 403 surface instead, 429 moves
    /// only that call, and any other failure keeps this model and its attempts
    /// on HTTP.
    #[must_use]
    pub fn codex(mut self) -> Self {
        Arc::get_mut(&mut self.inner)
            .expect("model already in use; configure before sharing")
            .codex = true;
        self
    }

    /// [`Self::codex`] under the name HTTP callers use.
    #[must_use]
    pub fn codex_http(self) -> Self {
        self.codex()
    }

    /// Bind one Codex attempt to a credential without mutating shared headers.
    /// Websocket attempts share this model's socket and continuation; HTTP
    /// attempts are stateless.
    #[must_use]
    pub fn codex_attempt(&self, bearer: &str, account: &str) -> Self {
        assert!(self.inner.codex);
        let mut inner = Inner::clone(&self.inner);
        inner.headers.retain(|(name, _)| {
            !name.eq_ignore_ascii_case("authorization")
                && !name.eq_ignore_ascii_case("chatgpt-account-id")
        });
        if inner.transport == Transport::Http {
            inner.session = Arc::default();
        }
        Self {
            inner: Arc::new(inner),
        }
        .bearer(bearer)
        .header("chatgpt-account-id", account)
    }

    /// This websocket model as the codex HTTP endpoint beside its URL, for
    /// calls that cannot use the websocket.
    fn over_http(&self) -> Self {
        let mut inner = Inner::clone(&self.inner);
        if let Some(rest) = inner.endpoint.strip_prefix("ws") {
            inner.endpoint = format!("http{rest}");
        }
        inner.transport = Transport::Http;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// One websocket turn folded into a complete response, or `None` when the
    /// call goes over HTTP instead.
    async fn run_ws_records(
        &self,
        feed: Arc<dyn RecordFeed>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<Option<ModelResponse>, ModelError> {
        let mut sink = CollectSink(Vec::new());
        let response = run_ws_turn(
            &self.inner,
            feed,
            &CancelSlot::default(),
            settings,
            params,
            &mut sink,
        )
        .await?;
        Ok(response
            .map(|response| response_from_events(sink.0, &self.inner.model_name, &response.id)))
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

    /// Use a custom HTTP client (HTTP transport and the codex fallback).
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
    /// The turn reached a terminal event; carries the final response object and the
    /// ids of the tool calls it streamed.
    Finished(Box<ResponseObject>, Vec<String>),
    /// The server refused the request before any output and named a remedy.
    /// The error surfaces if that remedy was already tried.
    Refused(Refusal, ModelError),
    /// Terminal failure; carries the error to surface.
    Failed(ModelError),
}

/// Refusals that are safe to answer by sending the full history.
enum Refusal {
    /// Stale `previous_response_id`: send again on the same socket.
    StaleContinuation,
    /// The socket reached its lifetime limit: send again on a new one.
    ConnectionLimit,
}

/// A failed handshake in the same shape the HTTP transport reports.
fn connect_error(error: StreamError) -> ModelError {
    use serdes_ai_models::error::{cause::TerminalCause, TransportDetail, TransportOrigin};

    ModelError::Transport(match error {
        StreamError::HandshakeRefused {
            status,
            headers,
            body_prefix,
            body_bytes,
        } => TransportDetail::from_refusal(status, &headers, &body_prefix, body_bytes),
        error => TransportDetail {
            origin: match error {
                StreamError::ConnectTimeout(_) => TransportOrigin::Timeout,
                _ => TransportOrigin::Connect,
            },
            url_class: None,
            body_prefix: None,
            body_bytes: 0,
            retry_after: None,
            terminal_cause: TerminalCause::from_error(&error),
        },
    })
}

/// Let codex HTTP carry a call whose handshake failed, or surface the failure.
/// Nothing of the call may have been sent.
fn allow_http_fallback(inner: &Inner, error: StreamError) -> Result<(), ModelError> {
    if !inner.codex {
        return Err(connect_error(error));
    }
    let failure = match &error {
        // The host refreshes or changes the credential on these.
        StreamError::HandshakeRefused {
            status: 401..=403, ..
        } => return Err(connect_error(error)),
        // Tungstenite drops refusal body bytes that arrive after the response
        // head, so only the HTTP reply reliably tells quota from throttling.
        StreamError::HandshakeRefused { status: 429, .. } => return Ok(()),
        StreamError::HandshakeRefused { status, .. } => format!("status {status}"),
        StreamError::ConnectFailed(_) => "connect failure".to_string(),
        StreamError::ConnectTimeout(_) => "connect timeout".to_string(),
        // Not a handshake: the URL or a header cannot form a request.
        _ => return Err(connect_error(error)),
    };
    if !inner.http_only.swap(true, Ordering::Relaxed) {
        tracing::warn!(%failure, "codex websocket unavailable; using HTTP from now on");
    }
    Ok(())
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
    while skip < messages.len() && is_assistant_echo(&messages[skip]) {
        skip += 1;
    }
    skip
}

fn is_assistant_echo(request: &ModelRequest) -> bool {
    request
        .parts
        .iter()
        .all(|part| matches!(part, ModelRequestPart::ModelResponse(_)))
}

/// Whether the record after the sent prefix is the reply the chain continues from. A
/// host that rejects a reply sends again without it, and the server's memory of that
/// reply must then not be reused.
fn reply_in_history(
    feed: &dyn RecordFeed,
    sent: usize,
    previous: &PreviousResponse,
) -> Result<bool, ModelError> {
    let mut source = feed.open().map_err(history_error)?;
    for _ in 0..=sent {
        if !source.advance().map_err(history_error)? {
            return Ok(false);
        }
    }
    let request = source.current();
    Ok(is_assistant_echo(request)
        && request.parts.iter().any(
            |part| matches!(part, ModelRequestPart::ModelResponse(reply) if previous.is(reply)),
        ))
}

impl PreviousResponse {
    /// Another response id never matches. Without one, only the calls can tell, so a
    /// reply that made none is not recognized.
    fn is(&self, reply: &ModelResponse) -> bool {
        match reply.vendor_id.as_deref() {
            Some(id) => id == self.id,
            None => {
                !self.call_ids.is_empty()
                    && reply
                        .tool_call_parts()
                        .map(|call| call.tool_call_id.as_deref())
                        .eq(self.call_ids.iter().map(|id| Some(id.as_str())))
            }
        }
    }
}

/// Whether a socket that sat idle can carry another turn. Servers close idle sockets,
/// and a host that runs tools between turns does not poll this one meanwhile, so a turn
/// sent without looking would be lost.
async fn still_open(socket: &mut WebSocketStream) -> bool {
    // Let the runtime notice what arrived since it last ran.
    tokio::task::yield_now().await;
    while let Some(message) = socket.next_message().now_or_never() {
        match message {
            Some(Ok(WsStreamMessage::Ping | WsStreamMessage::Pong)) => {}
            Some(Ok(WsStreamMessage::Text(text)))
                if matches!(sse::socket_frame(&text), Ok(sse::Frame::Control)) => {}
            _ => return false,
        }
    }
    true
}

/// An empty final continuation commits only a verified end of input. This avoids
/// holding a chunk back or guessing whether a full chunk was the last one.
async fn send_ws_upload(
    socket: &mut WebSocketStream,
    mut upload: Upload,
) -> Result<(), ModelError> {
    const _: () = assert!(upload::CHUNK_BYTES <= 64 * 1024);
    let mut first = true;
    while let Some(chunk) = upload.next_chunk().await? {
        let fragment = if first {
            TextFragment::Start(chunk)
        } else {
            TextFragment::Continue(chunk)
        };
        if socket.send_text_fragment(fragment).await.is_err() {
            upload.abort().await?;
            return Err(ModelError::StreamInterrupted { events: 0 });
        }
        first = false;
    }
    socket
        .send_text_fragment(TextFragment::Finish)
        .await
        .map_err(|_| ModelError::StreamInterrupted { events: 0 })
}

/// Run one turn over the websocket transport.
///
/// `sink` receives every model event. The request is sent once unless the server
/// refuses it before any output; a lost socket surfaces to the caller, which
/// owns retries. Returns the final response object, or `None` when nothing was
/// sent and the call goes over codex HTTP. The session lock is released by then.
async fn run_ws_turn(
    inner: &Arc<Inner>,
    feed: Arc<dyn RecordFeed>,
    cancel: &CancelSlot,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    sink: &mut dyn EventSink,
) -> Result<Option<ResponseObject>, ModelError> {
    let mut session = inner.session.lock().await;
    // Read under the lock: the call ahead of this one may have switched.
    if inner.http_only.load(Ordering::Relaxed) {
        return Ok(None);
    }
    let scope = settings
        .extra
        .as_ref()
        .and_then(|extra| extra.get("continuation_scope"))
        .and_then(serde_json::Value::as_str);
    // A socket stays authenticated as whoever opened it.
    if session.scope.as_deref() != scope || session.headers != inner.headers {
        session.socket = None;
        session.previous = None;
        session.sent_requests = 0;
        session.scope = scope.map(str::to_owned);
    }
    if let Some(mut socket) = session.socket.take() {
        session.socket = still_open(&mut socket).await.then_some(socket);
    }
    let mut resent_stale = false;
    let mut resent_on_new_socket = false;

    loop {
        // Reconnect if needed. A fresh socket means a fresh server-side
        // session, so continuation state from the old socket is void.
        if session.socket.is_none() {
            let mut config = WebSocketConfig::new(inner.endpoint.clone());
            config.headers = inner.headers.clone();
            session.socket = Some(match WebSocketStream::connect(config).await {
                Ok(socket) => socket,
                // A resend on a new socket is no longer an unsent call.
                Err(error) if !resent_on_new_socket => {
                    allow_http_fallback(inner, error)?;
                    return Ok(None);
                }
                Err(error) => return Err(connect_error(error)),
            });
            session.headers = inner.headers.clone();
            session.previous = None;
            session.sent_requests = 0;
        }

        if let Some(previous) = &session.previous {
            if !reply_in_history(feed.as_ref(), session.sent_requests, previous)? {
                session.previous = None;
                session.sent_requests = 0;
            }
        }

        // Own the socket throughout the attempt. Cancellation or a failed producer
        // drops even a partially written message, never returning it to the session.
        let mut socket = session.socket.take().expect("socket ensured above");
        let (count, sent) = tokio::sync::oneshot::channel();
        let turn = RecordTurn::WebSocket {
            previous: session.previous.take().map(|previous| previous.id),
            sent: session.sent_requests,
            count,
        };
        let upload = records_upload(inner, Arc::clone(&feed), settings, params, turn);
        serdes_ai_models::telemetry::request_sent();
        cancel.set(upload.canceller());
        send_ws_upload(&mut socket, upload).await?;

        match read_ws_events(&mut socket, sink).await {
            AttemptOutcome::Finished(response, call_ids) => {
                serdes_ai_models::telemetry::completed_usage(
                    response.usage.as_ref().and_then(|u| u.total_tokens),
                    response
                        .usage
                        .as_ref()
                        .and_then(|u| u.output_tokens_details.as_ref())
                        .and_then(|d| d.reasoning_tokens),
                );
                session.previous = Some(PreviousResponse {
                    id: response.id.clone(),
                    call_ids,
                });
                session.sent_requests = sent.await.map_err(|_| ModelError::Cancelled)?;
                session.socket = Some(socket);
                return Ok(Some(*response));
            }
            AttemptOutcome::Refused(Refusal::StaleContinuation, _) if !resent_stale => {
                resent_stale = true;
                session.socket = Some(socket);
            }
            AttemptOutcome::Refused(Refusal::ConnectionLimit, _) if !resent_on_new_socket => {
                resent_on_new_socket = true;
            }
            AttemptOutcome::Refused(_, error) | AttemptOutcome::Failed(error) => return Err(error),
        }
    }
}

/// The remedy an already classified error frame names, if any.
fn refusal(text: &str) -> Option<Refusal> {
    let frame: serde_json::Value = serde_json::from_str(text).ok()?;
    if frame["type"] != "error" {
        return None;
    }
    let error = frame.get("error").unwrap_or(&frame);
    match error["code"].as_str().or_else(|| error["type"].as_str())? {
        codes::PREVIOUS_RESPONSE_NOT_FOUND => Some(Refusal::StaleContinuation),
        codes::WEBSOCKET_CONNECTION_LIMIT_REACHED => Some(Refusal::ConnectionLimit),
        _ => None,
    }
}

/// Read frames for one attempt, translating events into the sink until the
/// turn reaches a terminal event, a refusal, or a failure. The caller owns
/// the session.
async fn read_ws_events(socket: &mut WebSocketStream, sink: &mut dyn EventSink) -> AttemptOutcome {
    let mut lifecycle = lifecycle::Lifecycle::default();
    // Model events the sink has accepted.
    let mut events = 0;
    loop {
        let message = match socket.next_message().await {
            Some(Ok(message)) if !matches!(message, WsStreamMessage::Close) => message,
            _ => return AttemptOutcome::Failed(ModelError::StreamInterrupted { events }),
        };
        let text = match message {
            WsStreamMessage::Text(text) => {
                if !text.is_empty() {
                    serdes_ai_models::telemetry::first_body();
                }
                text
            }
            _ => continue,
        };

        let event = match sse::socket_frame(&text) {
            Ok(sse::Frame::Event(event)) => *event,
            Ok(_) => continue,
            Err(error) => {
                let error = retain_sse_evidence(error, events);
                let explicit = events == 0 && matches!(error, ModelError::Api { .. });
                return match refusal(&text).filter(|_| explicit) {
                    Some(refusal) => AttemptOutcome::Refused(refusal, error),
                    None => AttemptOutcome::Failed(error),
                };
            }
        };

        let adopted = match lifecycle.validate(&event) {
            Ok(adopted) => adopted,
            Err(error) => return AttemptOutcome::Failed(error),
        };

        // Capture the terminal response object before translation consumes
        // the event; the terminal model event must be the last one sent.
        let mut terminal: Option<ResponseObject> = None;
        match &event {
            StreamEvent::ResponseCompleted { response, .. }
            | StreamEvent::ResponseIncomplete { response, .. } => {
                terminal = Some(response.clone());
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
                    events += 1;
                }
                Err(error) => return AttemptOutcome::Failed(error),
            }
        }

        if let Some(response) = terminal {
            return AttemptOutcome::Finished(Box::new(response), lifecycle.call_ids());
        }
    }
}
impl Inner {
    /// Codex over HTTP has no stored conversation to chain on.
    fn replays_history(&self) -> bool {
        self.codex && self.transport == Transport::Http
    }
}

/// Build the request body for a turn.
#[cfg(test)]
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
    let skip = if inner.replays_history() { 0 } else { skip };
    let (instructions, items) =
        crate::convert::history_to_wire(messages, skip).map_err(client_error)?;
    let input = if items.is_empty() && !inner.codex {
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

fn request_fields<I, P>(
    inner: &Inner,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    (instructions, input): (P, I),
    previous_response_id: Option<String>,
    store: bool,
) -> CreateResponseRequest<I, P> {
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
    // The ChatGPT codex backend stores nothing and rejects the output cap
    // parameter outright.
    let (store, max_output_tokens) = if inner.codex {
        (false, None)
    } else {
        (store, settings.max_tokens)
    };
    let previous_response_id = previous_response_id.filter(|_| !inner.replays_history());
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
    ModelError::api_with_code(error.to_string(), error.code())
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
        self.request_shared(&SharedHistory::copied_from(messages), settings, params)
            .await
    }

    async fn request_shared(
        &self,
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        match self.inner.transport {
            Transport::WebSocket => {
                let feed = Arc::new(history.lease());
                match self.run_ws_records(feed, settings, params).await? {
                    Some(response) => Ok(response),
                    None => {
                        self.over_http()
                            .run_codex_http_turn(history, settings, params)
                            .await
                    }
                }
            }
            Transport::Http if self.inner.codex => {
                self.run_codex_http_turn(history, settings, params).await
            }
            Transport::Http => self.run_http_turn(history, settings, params).await,
        }
    }

    async fn request_records(
        &self,
        feed: Arc<dyn RecordFeed>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        match self.inner.transport {
            Transport::WebSocket => {
                match self
                    .run_ws_records(Arc::clone(&feed), settings, params)
                    .await?
                {
                    Some(response) => Ok(response),
                    None => {
                        self.over_http()
                            .run_codex_http_records(feed, settings, params)
                            .await
                    }
                }
            }
            Transport::Http if self.inner.codex => {
                self.run_codex_http_records(feed, settings, params).await
            }
            _ => Err(ModelError::not_supported("request records")),
        }
    }

    async fn request_stream(
        &self,
        messages: &[ModelRequest],
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<StreamedResponse, ModelError> {
        self.request_stream_shared(&SharedHistory::copied_from(messages), settings, params)
            .await
    }

    async fn request_stream_shared(
        &self,
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<StreamedResponse, ModelError> {
        let (tx, rx) = mpsc::channel::<Result<ModelResponseStreamEvent, ModelError>>(64);
        let model = self.clone();
        let history = history.lease();
        let settings = settings.clone();
        let params = params.clone();
        let upload = CancelSlot::default();
        let task_upload = upload.clone();

        let collector = serdes_ai_models::telemetry::current();
        let run = async move {
            let inner = &model.inner;
            let result = match inner.transport {
                Transport::WebSocket => {
                    let mut sink = ChannelSink(&tx);
                    let turn = run_ws_turn(
                        inner,
                        Arc::new(history.clone()),
                        &task_upload,
                        &settings,
                        &params,
                        &mut sink,
                    )
                    .await;
                    match turn {
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => run_http_stream(
                            &model.over_http().inner,
                            &history,
                            &settings,
                            &params,
                            &tx,
                            &task_upload,
                        )
                        .await
                        .map(|_| ()),
                        Err(error) => Err(error),
                    }
                }
                Transport::Http => {
                    run_http_stream(inner, &history, &settings, &params, &tx, &task_upload)
                        .await
                        .map(|_| ())
                }
            };
            if let Err(error) = result {
                // A failure after events escaped still reaches the caller as
                // an error item; a failure before that is the only item.
                let _ = tx.send(Err(error)).await;
            }
        };
        let task = tokio::spawn(async move {
            match collector {
                Some(collector) => collector.scope(run).await,
                None => run.await,
            }
        });

        let abort = AbortOnDrop(task.abort_handle(), upload);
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

/// What differs between the HTTP bodies this client sends.
struct HttpTurn {
    /// Requests already delivered on the session; ignored by the full-replay codex contract.
    skip: usize,
    previous_response_id: Option<String>,
    stream: bool,
}

/// Request input: the codex contract always sends a list, the chained
/// contract sends an empty string when nothing is new.
enum HttpInput<'a> {
    Empty,
    Items(WireInputs<'a>),
    Records(RecordInputs<'a>),
}

impl Serialize for HttpInput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Empty => serializer.serialize_str(""),
            Self::Items(items) => items.serialize(serializer),
            Self::Records(records) => records.serialize(serializer),
        }
    }
}

/// The input precedes instructions on the wire. Collect only the latter during the
/// single WebSocket pass, including prompts in the skipped prefix.
#[derive(Default)]
struct RecordState {
    instructions: std::cell::RefCell<Option<String>>,
    count: std::cell::Cell<usize>,
    failure: std::cell::RefCell<Option<ModelError>>,
}

impl RecordState {
    fn fail<E: serde::ser::Error>(&self, error: ModelError) -> E {
        let message = E::custom(&error);
        self.failure.replace(Some(error));
        message
    }

    fn add_instructions(&self, request: &ModelRequest) {
        let mut instructions = self.instructions.borrow_mut();
        for prompt in request.system_prompts() {
            if let Some(text) = instructions.as_mut() {
                text.push_str("\n\n");
            }
            instructions
                .get_or_insert_with(String::new)
                .push_str(&prompt.content);
        }
    }
}

struct RecordInputs<'a> {
    source: std::cell::RefCell<Box<dyn RecordSource>>,
    state: &'a RecordState,
    skip: usize,
    collect_instructions: bool,
    empty_string: bool,
}

impl Serialize for RecordInputs<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Delay opening the list until the first emitted item. A chained request
        // with no new items has input:"", even when the feed was nonempty.
        let mut serializer = Some(serializer);
        let mut seq = None;
        let mut source = self.source.borrow_mut();
        let mut count = 0;
        while source
            .advance()
            .map_err(|e| self.state.fail::<S::Error>(e.into()))?
        {
            let request = source.current();
            count += 1;
            if self.collect_instructions {
                self.state.add_instructions(request);
            }
            if count <= self.skip {
                continue;
            }
            emit_request(
                request,
                &|error| self.state.fail::<S::Error>(client_error(error)),
                &mut |item| {
                    if let Some(start) = serializer.take() {
                        seq = Some(start.serialize_seq(None)?);
                    }
                    seq.as_mut().expect("started list").serialize_element(&item)
                },
            )?;
        }
        self.state.count.set(count);
        if let Some(seq) = seq {
            return seq.end();
        }
        let serializer = serializer.expect("no item emitted");
        if self.empty_string {
            serializer.serialize_str("")
        } else {
            serializer.serialize_seq(Some(0))?.end()
        }
    }
}

fn history_error(error: impl std::fmt::Display) -> ModelError {
    ModelError::History(error.to_string())
}

/// One pass over the records before any connection: the instructions the request carries and
/// the input checks `WireInputs::new` makes for a slice.
fn records_preflight(feed: &dyn RecordFeed) -> Result<Option<String>, ModelError> {
    let mut source = feed.open().map_err(history_error)?;
    let mut system = Vec::new();
    while source.advance().map_err(history_error)? {
        let request = source.current();
        system.extend(request.system_prompts().map(|part| part.content.clone()));
        for prompt in request.user_prompts() {
            if let serdes_ai_core::messages::UserContent::Parts(parts) = &prompt.content {
                for part in parts {
                    validate_user_part(part).map_err(client_error)?;
                }
            }
        }
    }
    Ok((!system.is_empty()).then(|| system.join("\n\n")))
}

/// Validate `messages` and select the request for one HTTP attempt. Conversion happens
/// while the body is written, one item at a time.
fn http_request<'a>(
    inner: &Inner,
    messages: &'a [ModelRequest],
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    turn: &HttpTurn,
) -> Result<CreateResponseRequest<HttpInput<'a>>, ModelError> {
    // The codex contract replays the full input: nothing is stored, so no turn can be
    // skipped as already-sent.
    let skip = if inner.replays_history() {
        0
    } else {
        turn.skip
    };
    let (instructions, inputs) = WireInputs::new(messages, skip).map_err(client_error)?;
    let input = if inputs.is_empty() && !inner.codex {
        HttpInput::Empty
    } else {
        HttpInput::Items(inputs)
    };
    let mut request = request_fields(
        inner,
        settings,
        params,
        (instructions, input),
        turn.previous_response_id.clone(),
        true,
    );
    request.stream = Some(turn.stream);
    Ok(request)
}

enum RecordTurn {
    CodexHttp {
        instructions: Option<String>,
    },
    WebSocket {
        previous: Option<String>,
        sent: usize,
        count: tokio::sync::oneshot::Sender<usize>,
    },
}

/// Every transport attempt opens its own pass over the pinned view. HTTP has
/// preflighted instructions; WebSocket discovers them while writing input.
fn records_upload(
    inner: &Arc<Inner>,
    feed: Arc<dyn RecordFeed>,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    turn: RecordTurn,
) -> Upload {
    let inner = Arc::clone(inner);
    let settings = settings.clone();
    let params = params.clone();
    Upload::start(move |writer| {
        let source = writer.records(feed).open()?;
        let state = RecordState::default();
        let (previous, skip, count) = match turn {
            RecordTurn::CodexHttp { instructions } => {
                state.instructions.replace(instructions);
                (None, 0, None)
            }
            RecordTurn::WebSocket {
                previous,
                sent,
                count,
            } => {
                // A chain also leaves out the reply that follows the sent prefix.
                let skip = if previous.is_some() { sent + 1 } else { 0 };
                (previous, skip, Some(count))
            }
        };
        let inputs = HttpInput::Records(RecordInputs {
            source: std::cell::RefCell::new(source),
            state: &state,
            skip,
            collect_instructions: count.is_some(),
            empty_string: !inner.codex,
        });
        let mut request = request_fields(
            &inner,
            &settings,
            &params,
            (&state.instructions, inputs),
            previous,
            false,
        );
        writer.ready();
        let result = if count.is_some() {
            writer.json(&ResponseCreateFrame {
                kind: "response.create",
                response: &request,
            })
        } else {
            request.stream = Some(true);
            writer.json(&request)
        };
        result.map_err(|error| state.failure.take().unwrap_or(error))?;
        if let Some(count) = count {
            let _ = count.send(state.count.get());
        }
        Ok(())
    })
}

/// Start writing the body for one HTTP attempt. Each attempt regenerates it from the history.
fn http_upload(
    inner: &Arc<Inner>,
    history: HistoryLease,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    turn: HttpTurn,
) -> Upload {
    let inner = Arc::clone(inner);
    let settings = settings.clone();
    let params = params.clone();
    Upload::start(move |writer| {
        let request = http_request(&inner, &history, &settings, &params, &turn)?;
        writer.ready();
        writer.json(&request)
    })
}

impl OpenResponsesModel {
    /// One codex HTTP turn: the request is sent from a streamed body, then the SSE reader
    /// runs on a task, its events are drained and folded into a complete response.
    async fn run_codex_http_turn(
        &self,
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let _session = self.inner.session.lock().await;
        let upload = http_upload(
            &self.inner,
            history.lease(),
            settings,
            params,
            HttpTurn {
                skip: 0,
                previous_response_id: None,
                stream: true,
            },
        );
        self.finish_codex_http(upload, settings).await
    }

    /// The codex HTTP turn written from `feed`. The instructions and input checks are one pass
    /// before any connection; the body then reads the records as it is written.
    async fn run_codex_http_records(
        &self,
        feed: Arc<dyn RecordFeed>,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let _session = self.inner.session.lock().await;
        let instructions = records_preflight(feed.as_ref())?;
        let upload = records_upload(
            &self.inner,
            feed,
            settings,
            params,
            RecordTurn::CodexHttp { instructions },
        );
        self.finish_codex_http(upload, settings).await
    }

    /// Sends one codex HTTP body and folds its SSE reply into a complete response.
    async fn finish_codex_http(
        &self,
        upload: Upload,
        settings: &ModelSettings,
    ) -> Result<ModelResponse, ModelError> {
        let inner = &self.inner;
        let response = send_http_stream(inner, upload, settings.timeout).await?;
        if !response.status().is_success() {
            let detail = serdes_ai_models::error::TransportDetail::from_response(response).await?;
            return Err(ModelError::Transport(detail));
        }
        let (tx, mut rx) = mpsc::channel::<Result<ModelResponseStreamEvent, ModelError>>(64);
        let collector = serdes_ai_models::telemetry::current();
        let task = tokio::spawn(async move {
            match collector {
                Some(collector) => collector.scope(read_http_stream(response, &tx)).await,
                None => read_http_stream(response, &tx).await,
            }
        });
        let _abort = AbortOnDrop(task.abort_handle(), CancelSlot::default());
        let mut events = Vec::new();
        while let Some(item) = rx.recv().await {
            match item {
                Ok(event) => events.push(event),
                Err(error) => return Err(retain_sse_evidence(error, events.len())),
            }
        }
        // `read_http_stream` fails the stream on any wire error; the join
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
        history: &SharedHistory,
        settings: &ModelSettings,
        params: &ModelRequestParameters,
    ) -> Result<ModelResponse, ModelError> {
        let inner = &self.inner;
        let messages: &[ModelRequest] = history;
        let mut session = inner.session.lock().await;

        for _attempt in 0..MAX_ATTEMPTS {
            let chained = session.previous.is_some();
            let skip = if chained {
                continuation_skip(messages, session.sent_requests)
            } else {
                0
            };
            let previous = session
                .previous
                .as_ref()
                .map(|previous| previous.id.clone());
            let upload = http_upload(
                inner,
                history.lease(),
                settings,
                params,
                HttpTurn {
                    skip,
                    previous_response_id: previous,
                    stream: false,
                },
            );

            let mut http = inner
                .http
                .post(&inner.endpoint)
                .header("Content-Type", "application/json");
            for (name, value) in &inner.headers {
                http = http.header(name, value);
            }
            if let Some(timeout) = settings.timeout {
                http = http.timeout(timeout);
            }
            let response = upload::post(http, upload).await?;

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
                    session.previous = None;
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
            session.previous = Some(PreviousResponse {
                id: object.id.clone(),
                call_ids: Vec::new(),
            });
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

/// The streaming API preserves already delivered events verbatim, over SSE and websocket. The folded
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
            // Folded HTTP and websocket attempts know whether any output preceded the error.
            code: match code.as_deref() {
                Some("sse_provider_quota") if events == 0 => Some("sse_provider_quota_before_output".into()),
                Some("sse_provider_quota") => Some("sse_provider_rate_limit_exceeded".into()),
                _ => code,
            },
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
    inner: &Arc<Inner>,
    history: &HistoryLease,
    settings: &ModelSettings,
    params: &ModelRequestParameters,
    tx: &mpsc::Sender<Result<ModelResponseStreamEvent, ModelError>>,
    upload_slot: &CancelSlot,
) -> Result<Option<String>, ModelError> {
    let messages: &[ModelRequest] = history;
    let mut session = inner.session.lock().await;

    let response = loop {
        let chained = session.previous.is_some();
        let skip = if chained {
            continuation_skip(messages, session.sent_requests)
        } else {
            0
        };
        let previous = session
            .previous
            .as_ref()
            .map(|previous| previous.id.clone());
        let upload = http_upload(
            inner,
            history.clone(),
            settings,
            params,
            HttpTurn {
                skip,
                previous_response_id: previous,
                stream: true,
            },
        );
        upload_slot.set(upload.canceller());
        let response = send_http_stream(inner, upload, settings.timeout).await?;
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
            session.previous = None;
            session.sent_requests = 0;
            continue;
        }
        return Err(ModelError::Transport(detail));
    };

    let terminal_id = read_http_stream(response, tx).await?;
    if let Some(id) = &terminal_id {
        if !inner.codex {
            session.previous = Some(PreviousResponse {
                id: id.clone(),
                call_ids: Vec::new(),
            });
            session.sent_requests = messages.len();
        }
    }
    Ok(terminal_id)
}

async fn send_http_stream(
    inner: &Inner,
    upload: Upload,
    timeout: Option<std::time::Duration>,
) -> Result<reqwest::Response, ModelError> {
    let mut http = inner
        .http
        .post(&inner.endpoint)
        .header("Content-Type", "application/json");
    for (name, value) in &inner.headers {
        http = http.header(name, value);
    }
    if let Some(timeout) = timeout {
        http = http.timeout(timeout);
    }
    let response = upload::post(http, upload).await?;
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
    fn sample_history() -> Vec<serdes_ai_core::messages::ModelRequest> {
        use serdes_ai_core::messages::ModelRequest;
        use serdes_ai_core::messages::{
            BinaryImage, ImageContent, ImageMediaType, ModelRequestPart, ModelResponse,
            ModelResponsePart, ThinkingPart, ToolCallPart, ToolReturnPart, UserContent,
            UserContentPart,
        };
        let mut first = ModelRequest::new();
        first.add_system_prompt("be exact \u{1F980}");
        first.add_user_prompt("hello \"quoted\" \u{e9}\n<tag>");
        let mut parts = ModelRequest::new();
        parts.add_user_prompt(UserContent::Parts(vec![
            UserContentPart::Text {
                text: "look".into(),
            },
            UserContentPart::Image {
                image: ImageContent::Binary(BinaryImage::new(
                    vec![0, 1, 2, 250],
                    ImageMediaType::Png,
                )),
            },
        ]));
        let reply = ModelResponse::with_parts(vec![
            ModelResponsePart::Thinking(
                ThinkingPart::new("plan")
                    .with_id("rs_1")
                    .with_provider_details(
                        serde_json::json!({"encrypted_content":"abc","summary":[{"type":"summary_text","text":"s"}]})
                            .as_object()
                            .unwrap()
                            .clone(),
                    ),
            ),
            ModelResponsePart::text("answer"),
            ModelResponsePart::ToolCall(
                ToolCallPart::new("read_file", "{\"path\": \"a b\" }").with_tool_call_id("call_1"),
            ),
        ]);
        let mut replay = ModelRequest::new();
        replay.add_part(ModelRequestPart::ModelResponse(Box::new(reply)));
        let mut results = ModelRequest::new();
        results.add_part(ModelRequestPart::ToolReturn(
            ToolReturnPart::success("read_file", "contents \u{0}\u{1f}")
                .with_tool_call_id("call_1"),
        ));
        vec![first, parts, replay, results]
    }

    #[tokio::test]
    async fn reassembled_ws_bytes_match_buffered_first_delta_and_empty_input() {
        use super::*;
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::{accept_async, tungstenite::Message};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model = OpenResponsesModel::new(
            "fixture",
            format!("ws://{}", listener.local_addr().unwrap()),
        );
        let settings = ModelSettings {
            max_tokens: Some(512),
            ..Default::default()
        };
        let params = ModelRequestParameters::default();
        let server = tokio::spawn(async move {
            let mut ws = accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            let mut frames = Vec::new();
            for id in ["one", "two", "three"] {
                let msg = ws.next().await.unwrap().unwrap();
                let bytes = msg.into_text().unwrap();
                let request: CreateResponseRequest = serde_json::from_str(&bytes).unwrap();
                frames.push(bytes);
                let mut response =
                    ResponseObject::in_progress(id, 0, request.model.clone(), &request);
                response.status = ResponseStatus::Completed;
                let event = StreamEvent::ResponseCompleted {
                    sequence_number: 1,
                    response,
                };
                ws.send(Message::Text(serde_json::to_string(&event).unwrap().into()))
                    .await
                    .unwrap();
            }
            frames
        });
        let mut history = sample_history();
        history[1].add_user_prompt("🦀abc".repeat(24000));
        history[3].add_system_prompt("late instructions");
        let ModelRequestPart::ModelResponse(reply) = &mut history[2].parts[0] else {
            panic!("sample reply")
        };
        reply.vendor_id = Some("one".into());
        let mut reply = ModelResponse::with_parts(Vec::new());
        reply.vendor_id = Some("two".into());
        let mut echo = ModelRequest::new();
        echo.add_part(ModelRequestPart::ModelResponse(Box::new(reply)));
        history.push(echo);
        let mut expected = Vec::new();
        for (len, skip, previous) in [(2, 0, None), (4, 3, Some("one")), (5, 5, Some("two"))] {
            let messages = &history[..len];
            let request = build_request(
                &model.inner,
                messages,
                &settings,
                &params,
                skip,
                previous.map(str::to_owned),
                false,
            )
            .unwrap();
            expected.push(
                serde_json::to_string(&ResponseCreateFrame {
                    kind: "response.create",
                    response: &request,
                })
                .unwrap(),
            );
            let feed = Arc::new(SharedHistory::copied_from(messages).lease());
            model
                .request_records(feed, &settings, &params)
                .await
                .unwrap();
        }
        for (actual, expected) in server.await.unwrap().iter().zip(expected) {
            assert_eq!(actual.as_str(), expected);
        }
    }

    #[test]
    fn streamed_http_requests_serialize_exactly_as_the_buffered_requests() {
        use super::*;
        let history = sample_history();
        let settings = ModelSettings {
            temperature: Some(0.25),
            max_tokens: Some(512),
            extra: Some(serde_json::json!({"context_epoch": 3})),
            ..Default::default()
        };
        let params = ModelRequestParameters::default();
        for codex in [false, true] {
            let model = OpenResponsesModel::new("fixture", "http://localhost")
                .with_prompt_cache_key(Some("session".into()))
                .with_reasoning(ReasoningSettings {
                    effort: Some("high".into()),
                    summary: Some(serde_json::json!("auto")),
                });
            let model = if codex { model.codex_http() } else { model };
            let inner = &model.inner;
            // Every skip: full replay, a chained suffix, and nothing new.
            for (skip, previous) in [
                (0, None),
                (2, Some("resp_1".to_string())),
                (history.len(), Some("resp_2".into())),
            ] {
                for stream in [false, true] {
                    let turn = HttpTurn {
                        skip,
                        previous_response_id: previous.clone(),
                        stream,
                    };
                    let streamed = serde_json::to_vec(
                        &http_request(inner, &history, &settings, &params, &turn).unwrap(),
                    )
                    .unwrap();
                    let mut buffered = build_request(
                        inner,
                        &history,
                        &settings,
                        &params,
                        skip,
                        previous.clone(),
                        true,
                    )
                    .unwrap();
                    buffered.stream = Some(stream);
                    assert_eq!(
                        String::from_utf8(streamed).unwrap(),
                        serde_json::to_string(&buffered).unwrap(),
                        "codex={codex} skip={skip} stream={stream}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_http_form_keeps_the_url_and_swaps_the_scheme() {
        use super::*;
        for (socket, http) in [
            ("wss://host/responses?a=ws", "https://host/responses?a=ws"),
            ("ws://host/responses", "http://host/responses"),
        ] {
            let model = OpenResponsesModel::new("fixture", socket).codex();
            assert_eq!(model.over_http().inner.endpoint, http);
        }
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
