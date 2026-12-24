use std::sync::atomic::{AtomicUsize, Ordering};

use serdes_ai::core::ModelRequest;
use serdes_ai::models::history::{RecordFeed, SharedHistory};
use serdes_ai::ModelSettings;
use serdes_ai_responses::client::OpenResponsesModel;

use crate::adapter::{schema_for, BackendError, ChatBackend, LlmResult};
use crate::model::SerdeAiParams;

enum Input<'a> {
    Resident(&'a SharedHistory),
    Feed(std::sync::Arc<dyn RecordFeed>),
}

enum ResponsesModel {
    Codex(OpenResponsesModel),
    OpenAi(Box<serdes_ai::models::openai::OpenAIResponsesModel>),
}

pub(crate) struct ResponsesBackend {
    model: ResponsesModel,
    buckets: Option<super::failover::Buckets>,
    model_settings: ModelSettings,
    context_epoch: std::cell::Cell<u64>,
    continuation_scope: std::cell::RefCell<Option<String>>,
    calls: AtomicUsize,
    secrets: Vec<String>,
    interrupted: std::cell::Cell<Option<usize>>,
}

impl ResponsesBackend {
    pub(crate) fn new(model: OpenResponsesModel, model_settings: ModelSettings) -> Self {
        Self::with_model(ResponsesModel::Codex(model), model_settings)
    }

    pub(crate) fn new_openai(
        model: serdes_ai::models::openai::OpenAIResponsesModel,
        model_settings: ModelSettings,
    ) -> Self {
        Self::with_model(ResponsesModel::OpenAi(Box::new(model)), model_settings)
    }

    fn with_model(model: ResponsesModel, model_settings: ModelSettings) -> Self {
        Self {
            model,
            buckets: None,
            model_settings,
            context_epoch: Default::default(),
            continuation_scope: Default::default(),
            calls: AtomicUsize::new(0),
            secrets: Vec::new(),
            interrupted: std::cell::Cell::new(None),
        }
    }

    pub(super) fn with_buckets(mut self, buckets: super::failover::Buckets) -> Self {
        self.buckets = Some(buckets);
        self
    }
    pub(crate) fn with_secrets(mut self, secrets: Vec<String>) -> Self {
        self.secrets = secrets;
        self
    }

    fn websocket(&self) -> bool {
        match &self.model {
            ResponsesModel::Codex(model) => !model.uses_http(),
            ResponsesModel::OpenAi(_) => false,
        }
    }

    fn send<'a>(
        &'a self,
        input: Input<'a>,
        tools: &'a [crate::tools::ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        Box::pin(async move {
            self.interrupted.set(None);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let request = self.request_async(input, tools);
            // HTTP owns its timeout through the diagnostic body. Only WebSocket
            // needs a host deadline, including when writing from a saved feed. A
            // call that starts there keeps it through its HTTP fallback.
            if let Some(limit) = self.model_settings.timeout.filter(|_| self.websocket()) {
                tokio::time::timeout(limit, request)
                    .await
                    .map_err(|_| BackendError::from_model(serdes_ai::models::ModelError::Timeout))?
            } else {
                request.await
            }
        })
    }

    async fn request_async(
        &self,
        input: Input<'_>,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<LlmResult, BackendError> {
        let params = SerdeAiParams {
            tools: std::sync::Arc::new(tools.iter().map(schema_for).collect()),
        };
        let request_parameters = params.to_model_request_parameters();
        let mut settings = self.model_settings.clone();
        settings.extra.get_or_insert_with(|| serde_json::json!({}))["context_epoch"] =
            serde_json::json!(self.context_epoch.get());
        if let Some(scope) = &*self.continuation_scope.borrow() {
            settings.extra.get_or_insert_with(|| serde_json::json!({}))["continuation_scope"] =
                serde_json::json!(scope);
        }
        let attempt;
        let mut secrets = self.secrets.clone();
        let model: &dyn serdes_ai::models::Model = match &self.model {
            ResponsesModel::Codex(model) => {
                if let Some(pool) = &self.buckets {
                    let credential = pool.credential().ok_or("unbound OAuth attempt")?;
                    secrets.extend(credential.secret_values().map(str::to_owned));
                    attempt =
                        model.codex_attempt(credential.access_token(), credential.account_id());
                    &attempt
                } else {
                    model
                }
            }
            ResponsesModel::OpenAi(model) => model.as_ref(),
        };
        let response = match input {
            Input::Resident(history) => {
                model
                    .request_shared(history, &settings, &request_parameters)
                    .await
            }
            Input::Feed(feed) => {
                model
                    .request_records(feed, &settings, &request_parameters)
                    .await
            }
        }
        .map_err(|error| {
            if let serdes_ai::models::ModelError::StreamInterrupted { events } = &error {
                if self.buckets.is_some() && *events > 0 {
                    return BackendError::Message(format!("responses stream interrupted after {events} stream events; request not replayed"));
                }
                self.interrupted.set(Some(*events));
            }
            let mut error = BackendError::from_model(error);
            if self.buckets.is_some() {
                if let BackendError::Transport(failure) = &mut error {
                    failure.body_prefix = None;
                }
            }
            error
        })?;
        let result = LlmResult::from_response(&response, &secrets);
        if self.buckets.is_some() {
            if let Some(state) = &result.continuation {
                state.validate(&secrets)?;
            }
            if result.contains_secret(&secrets) {
                return Err("model response contained a configured secret".into());
            }
        }
        Ok(result)
    }
}

impl ChatBackend for ResponsesBackend {
    fn buckets(&self) -> Option<&dyn crate::adapter::buckets::BucketControl> {
        self.buckets.as_ref().map(|pool| pool as _)
    }
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        // A chained turn continues only from a reply in the supplied history.
        crate::context_gateway::ProviderClass::StatelessAttested
    }

    fn set_context_epoch(&self, epoch: u64) {
        self.context_epoch.set(epoch);
    }
    fn set_continuation_scope(&self, scope: &str) {
        self.continuation_scope.replace(Some(scope.to_owned()));
    }
    fn streams_history(&self) -> bool {
        true
    }
    fn request_records<'a>(
        &'a self,
        feed: std::sync::Arc<dyn RecordFeed>,
        tools: &'a [crate::tools::ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        self.send(Input::Feed(feed), tools)
    }
    fn streaming_capability(&self) -> crate::preview::Capability {
        // Responses and Codex complete whole rounds in this delivery:
        // the Codex HTTP fold is internal and not a preview source.
        crate::preview::Capability::RoundOnly {
            reason: "responses route is round-only".to_string(),
        }
    }

    fn streams_response(&self) -> bool {
        matches!(self.model, ResponsesModel::Codex(_))
    }
    fn stream_interruption(&self) -> Option<usize> {
        self.interrupted.get()
    }

    fn tool_error_prefix(&self) -> &'static str {
        match &self.model {
            ResponsesModel::Codex(_) => "tool error: ",
            ResponsesModel::OpenAi(_) => "Error: ",
        }
    }

    fn request<'a>(
        &'a self,
        requests: &'a [ModelRequest],
        tools: &'a [crate::tools::ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        Box::pin(async move {
            self.request_shared(&SharedHistory::copied_from(requests), tools)
                .await
        })
    }

    fn request_shared<'a>(
        &'a self,
        history: &'a SharedHistory,
        tools: &'a [crate::tools::ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        self.send(Input::Resident(history), tools)
    }

    fn request_calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod cache_tests;
#[cfg(test)]
mod stream_retry_tests;
#[cfg(test)]
mod telemetry_tests;
#[cfg(test)]
mod transport_tests;
#[cfg(test)]
mod websocket_tests;

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serdes_ai::models::model_http_client_builder;

    /// One current-thread executor per test, mirroring the single runtime a
    /// `Turn` owns in production (src/agent/deadline.rs).
    pub(crate) fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn failed_requests_are_counted_without_exposing_transport_details() {
        let backend = ResponsesBackend::new(
            OpenResponsesModel::new("test-model", "not-a-url"),
            ModelSettings::default(),
        );
        let error = test_runtime()
            .block_on(backend.request(&[ModelRequest::default()], &[]))
            .expect_err("invalid test endpoint must fail");

        assert_eq!(backend.request_calls(), 1);
        assert!(!error.to_string().contains("Bearer"));
        assert!(!error.to_string().contains("chatgpt-account-id"));
    }

    #[test]
    fn codex_turn_is_bounded_by_the_configured_timeout() {
        use std::io::Read as _;

        // Accept the WebSocket TCP connection but never complete the handshake: the
        // client would wait forever, so only the backend bound can end the turn.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        });

        let model = OpenResponsesModel::new("test-model", format!("ws://127.0.0.1:{port}"));
        let backend = ResponsesBackend::new(
            model,
            ModelSettings {
                timeout: Some(std::time::Duration::from_secs(1)),
                ..Default::default()
            },
        );

        assert!(backend.streams_history());
        assert!(!backend.needs_resident_frame());
        assert_eq!(
            backend.provider_class(),
            crate::context_gateway::ProviderClass::StatelessAttested
        );
        let feed = std::sync::Arc::new(SharedHistory::new(vec![ModelRequest::default()]).lease());
        let started = std::time::Instant::now();
        let error = test_runtime()
            .block_on(backend.request_records(feed, &[]))
            .expect_err("silent server must trip the backend timeout");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "turn must end via the bound, not the socket"
        );
        let BackendError::Transport(failure) = error else {
            panic!("expected typed timeout: {error}");
        };
        assert_eq!(failure.kind, crate::transport::TransportKind::Connectivity);
        assert_eq!(failure.origin, "timeout");
        assert_eq!(backend.request_calls(), 1);
    }

    /// Offset just past the CRLF CRLF header/body separator.
    pub(super) fn find_body_start(request: &[u8]) -> Option<usize> {
        request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .map(|offset| offset + 4)
    }

    /// The codex HTTP wire contract, pinned offline: `store: false`,
    /// `stream: true`, no `max_output_tokens` (even when the settings carry
    /// one), no `previous_response_id`, and full input replay on every turn.
    #[test]
    fn codex_http_wire_contract_streams_without_store_or_cap_and_replays_input() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let (bodies_tx, bodies_rx) = std::sync::mpsc::channel::<serde_json::Value>();
        let server = crate::test_loopback::spawn(listener, move |listener| {
            use std::io::Write as _;
            for round in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept codex turn");
                let request = read_codex_request(&mut stream);
                let body_start = find_body_start(&request).expect("separator");
                let body: serde_json::Value = serde_json::from_slice(&request[body_start..])
                    .expect("codex body must be JSON");
                bodies_tx.send(body).expect("send captured body");
                let payload = codex_turn_sse_payload(round);
                stream
                    .write_all(payload.as_bytes())
                    .expect("write SSE response");
            }
        });

        let model = codex_wire_fixture_model(port);
        let backend = ResponsesBackend::new(
            model,
            ModelSettings {
                // The cap is present in the settings; the codex mode must
                // still keep it off the wire.
                max_tokens: Some(40_000),
                timeout: Some(std::time::Duration::from_secs(10)),
                ..Default::default()
            },
        );

        let backend = crate::model_api::cache_observation::ObservedBackend::new(
            Box::new(backend),
            crate::model_api::cache_observation::InputAccounting::Inclusive,
        );

        let turn = |text: &str| {
            ModelRequest::with_parts(vec![
                serdes_ai::core::messages::ModelRequestPart::UserPrompt(
                    serdes_ai::core::messages::UserPromptPart::new(text),
                ),
            ])
        };
        let first_history = vec![turn("first codex turn")];
        let mut second_history = vec![turn("first codex turn"), turn("second codex turn")];
        second_history.push(crate::adapter::tool_return_request(
            "read_file",
            "failed",
            false,
            "fixture failure",
        ));
        // Both rounds share one executor, mirroring the single per-turn
        // runtime in src/agent/deadline.rs.
        let rt = test_runtime();
        let first = rt
            .block_on(backend.request(&first_history, &[]))
            .expect("first codex turn");
        let second = rt
            .block_on(backend.request(&second_history, &[]))
            .expect("second codex turn");
        server.join().expect("server thread");

        let bodies: Vec<serde_json::Value> = bodies_rx.iter().collect();
        assert_codex_wire_contract(&bodies);
        assert_codex_transcript_contract(&bodies, &backend, &first, &second);
        assert_eq!(first.usage.cache_read_tokens, Some(6));
        assert_eq!(second.usage.cache_read_tokens, Some(6));
        assert!(
            first.text.contains("codex turn one"),
            "folded output missing: {first:?}"
        );
        assert!(
            second.text.contains("codex turn two"),
            "folded output missing: {second:?}"
        );
        assert_eq!(backend.request_calls(), 2);
    }

    fn codex_wire_fixture_model(port: u16) -> OpenResponsesModel {
        let value = serde_json::from_str(include_str!(
            "../../tests/fixtures/task-profile/astramedium.json"
        ))
        .unwrap();
        let profile = crate::profile::parse_profile_value(&value, "astramedium").unwrap();
        let resolved = crate::model_api::interpret::ResolvedProfile::interpret(&profile).unwrap();
        let draft = resolved.codex.unwrap();
        OpenResponsesModel::new(draft.model(), format!("http://127.0.0.1:{port}/responses"))
            .with_reasoning(draft.responses_reasoning().unwrap())
            .codex_http()
            .with_http_client(model_http_client_builder().no_proxy().build().unwrap())
            .with_prompt_cache_key(Some("loopback-session".to_string()))
            .bearer("loopback-codex-key")
    }

    fn assert_codex_transcript_contract(
        bodies: &[serde_json::Value],
        backend: &dyn ChatBackend,
        first: &LlmResult,
        second: &LlmResult,
    ) {
        let wire_result = bodies[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output")
            .unwrap();
        assert_eq!(
            wire_result["output"],
            format!("{}fixture failure", backend.tool_error_prefix())
        );
        assert_eq!(first.thinking, "codex reasoning one");
        assert_eq!(second.thinking, "codex reasoning two");
    }

    /// Reads one full HTTP request (headers plus a fixed-length or chunked
    /// body) off the accepted codex connection. Chunked framing is collected
    /// only through the zero-size chunk terminator, so the returned request
    /// always carries the complete raw payload; a malformed chunk size or a
    /// truncated chunk fails the read instead of ending it early.
    pub(crate) fn read_codex_request(stream: &mut crate::test_loopback::Connection) -> Vec<u8> {
        use std::io::Read as _;

        let mut request = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).expect("read codex request");
            assert!(n > 0, "codex connection closed before the body arrived");
            request.extend_from_slice(&buf[..n]);
            let Some(body_start) = find_body_start(&request) else {
                continue;
            };
            let headers = String::from_utf8_lossy(&request[..body_start]).to_lowercase();
            if is_chunked_request(&request, body_start) {
                if complete_chunked_body(&request, body_start) {
                    // Replace the chunk framing with the raw payload so callers
                    // parse provider JSON bytes, not chunk markers.
                    let payload = crate::test_loopback::dechunk_body(&mut std::io::BufReader::new(
                        &request[body_start..],
                    ))
                    .expect("chunked body just verified complete");
                    request.truncate(body_start);
                    request.extend_from_slice(&payload);
                    break;
                }
            } else {
                let length = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length:"))
                    .and_then(|value| value.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                if request.len() >= body_start + length {
                    break;
                }
            }
        }
        request
    }

    fn is_chunked_request(request: &[u8], body_start: usize) -> bool {
        String::from_utf8_lossy(&request[..body_start])
            .to_lowercase()
            .lines()
            .any(|line| line.starts_with("transfer-encoding:") && line.contains("chunked"))
    }

    /// True once the chunked body in `request` decodes through its zero-size
    /// chunk. An incomplete buffer is `false` (more bytes may still arrive);
    /// any other framing failure panics, because a codex request never
    /// legitimately breaks chunked framing.
    fn complete_chunked_body(request: &[u8], body_start: usize) -> bool {
        let mut reader = std::io::BufReader::new(&request[body_start..]);
        match crate::test_loopback::dechunk_body(&mut reader) {
            Ok(_) => true,
            Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => false,
            Err(error) => panic!("codex chunked request: {error}"),
        }
    }

    /// Provider-reported usage shared by each synthetic completed turn.
    fn codex_fixture_usage() -> serdes_ai_responses::types::ResponseUsage {
        serdes_ai_responses::types::ResponseUsage {
            output_tokens_details: None,
            input_tokens: Some(11),
            input_tokens_details: Some(serdes_ai_responses::types::InputTokensDetails {
                cached_tokens: Some(6),
            }),
            output_tokens: Some(7),
            total_tokens: Some(18),
        }
    }

    /// Builds the SSE response for one codex turn. Round 0 ends like the
    /// real codex backend: the terminal response event, then EOF, no
    /// `[DONE]` marker. Round 1 keeps the marker so both terminations stay
    /// covered.
    pub(crate) fn codex_turn_sse_payload(round: usize) -> String {
        let turn = if round == 0 { "one" } else { "two" };
        let response_id = format!("resp_loopback_{round}");
        let mut object = serdes_ai_responses::types::ResponseObject::in_progress(
            response_id.clone(),
            1,
            "loopback-codex",
            &serde_json::from_value(serde_json::json!({"model": "loopback-codex", "input": []}))
                .unwrap(),
        );
        object.usage = Some(codex_fixture_usage());
        let created = serdes_ai_responses::types::StreamEvent::ResponseCreated {
            sequence_number: 0,
            response: object.clone(),
        };
        let message = serdes_ai_responses::types::OutputItem::Message {
            phase: None,
            id: format!("msg_{round}"),
            role: "assistant".to_string(),
            status: serdes_ai_responses::types::OutputItemStatus::Completed,
            content: vec![serdes_ai_responses::types::OutputContent::OutputText {
                text: format!("codex turn {turn}"),
                annotations: Vec::new(),
            }],
        };
        let item_added = serdes_ai_responses::types::StreamEvent::OutputItemAdded {
            sequence_number: 1,
            output_index: 0,
            item: message,
        };
        let text_delta = serdes_ai_responses::types::StreamEvent::OutputTextDelta {
            sequence_number: 2,
            item_id: format!("msg_{round}"),
            output_index: 0,
            content_index: 0,
            delta: format!("codex turn {turn}"),
        };
        let item_done = serdes_ai_responses::types::StreamEvent::OutputItemDone {
            sequence_number: 3,
            output_index: 0,
            item: serdes_ai_responses::types::OutputItem::Message {
                phase: None,
                id: format!("msg_{round}"),
                role: "assistant".to_string(),
                status: serdes_ai_responses::types::OutputItemStatus::Completed,
                content: Vec::new(),
            },
        };
        // The created object is nonterminal; only the final object is completed.
        object.status = serdes_ai_responses::types::ResponseStatus::Completed;
        let completed = serdes_ai_responses::types::StreamEvent::ResponseCompleted {
            sequence_number: 7,
            response: object,
        };
        let sse = |event: &serdes_ai_responses::types::StreamEvent| {
            format!("data: {}\n\n", serde_json::to_string(event).unwrap())
        };
        // Codex emits transport keepalives as ordinary SSE JSON events. They
        // can arrive before, between, or after response events and may carry
        // an otherwise irrelevant payload.
        let keepalive =
            |payload: &str| format!("data: {{\"type\":\"keepalive\",\"payload\":{payload}}}\n\n");
        let done = if round == 0 {
            String::new()
        } else {
            "data: [DONE]\n\n".to_string()
        };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{}{}{}{}{}{}{}{}{}",
            keepalive("{\"position\":\"before\"}"),
            sse(&created),
            sse(&item_added),
            keepalive("[1,2,3]"),
            sse(&text_delta),
            format_args!("{}{}", sse(&item_done), codex_reasoning_sse(turn)),
            sse(&completed),
            keepalive("\"after\""),
            done,
        )
    }

    fn codex_reasoning_sse(turn: &str) -> String {
        [
            serde_json::json!({"type":"response.output_item.added","sequence_number":4,"output_index":1,
                "item":{"type":"reasoning","id":"reason","summary":[]}}),
            serde_json::json!({"type":"response.reasoning_summary_text.delta","sequence_number":5,
                "item_id":"reason","output_index":1,"summary_index":0,"delta":format!("codex reasoning {turn}")}),
            serde_json::json!({"type":"response.output_item.done","sequence_number":6,"output_index":1,
                "item":{"type":"reasoning","id":"reason","summary":[]}}),
        ].iter().map(|event| format!("data: {event}\n\n")).collect()
    }

    /// Pins the codex wire shape every turn must keep: `store: false`,
    /// `stream: true`, no cap, no stored-state chaining, list input, and
    /// full input replay on turn two.
    fn assert_codex_wire_contract(bodies: &[serde_json::Value]) {
        assert_eq!(bodies.len(), 2);
        for body in bodies {
            assert_eq!(body["model"], "gpt-6-astra");
            assert_eq!(
                body["reasoning"],
                serde_json::json!({"effort": "medium", "summary": "auto"})
            );
            assert_eq!(body["store"], false, "codex must never store");
            assert_eq!(body["prompt_cache_key"], "loopback-session");
            assert_eq!(body["stream"], true, "codex must stream over SSE");
            assert!(
                body.get("max_output_tokens").is_none(),
                "codex rejects max_output_tokens: {body}"
            );
            assert!(
                body.get("previous_response_id").is_none(),
                "nothing is stored, so nothing can chain"
            );
            assert!(body["input"].is_array(), "codex requires list input");
        }
        let replayed = serde_json::to_string(&bodies[1]["input"]).unwrap();
        let replayed_both_turns =
            replayed.contains("first codex turn") && replayed.contains("second codex turn");
        assert!(
            replayed_both_turns,
            "turn two must replay the full input, got: {replayed}"
        );
    }

    /// A 200 whose body is JSON, not an SSE stream, must surface as an
    /// error rather than an empty turn: nothing was folded.
    #[test]
    fn codex_http_rejects_non_sse_success_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let server = crate::test_loopback::spawn(listener, move |listener| {
            use std::io::{Read as _, Write as _};
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0u8; 4096];
            let mut request = Vec::new();
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                assert!(n > 0, "connection closed before the body arrived");
                request.extend_from_slice(&buf[..n]);
                if let Some(body_start) = find_body_start(&request) {
                    let headers = String::from_utf8_lossy(&request[..body_start]).to_lowercase();
                    let length = headers
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if request.len() >= body_start + length {
                        break;
                    }
                }
            }
            let body = br#"{"id":"r","object":"response","created_at":1,"status":"completed","model":"m","output":[]}"#;
            let payload = format!(
                "HTTP/1.1 200 OK
Content-Type: application/json
Content-Length: {}
Connection: close

",
                body.len()
            );
            stream.write_all(payload.as_bytes()).unwrap();
            stream.write_all(body).unwrap();
        });
        let model = OpenResponsesModel::new(
            "loopback-codex",
            format!("http://127.0.0.1:{port}/responses"),
        )
        .with_http_client(model_http_client_builder().no_proxy().build().unwrap())
        .codex_http();
        let backend = ResponsesBackend::new(model, ModelSettings::default());
        let error = test_runtime()
            .block_on(backend.request(&[ModelRequest::default()], &[]))
            .expect_err("JSON body cannot fold into a codex turn");
        assert!(
            error.to_string().contains("responses SSE"),
            "unexpected error: {error}"
        );
        server.join().expect("server");
    }

    mod wire_identity_tests;
}

#[cfg(test)]
mod bucket_tests;
