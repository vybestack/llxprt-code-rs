//! Scripted WebSocket tests retained from the live-tested Responses client.

use futures::{SinkExt, StreamExt};
use serdes_ai_core::messages::{ModelRequest, ModelRequestPart, SystemPromptPart, UserPromptPart};
use serdes_ai_models::model::{Model, ModelRequestParameters};
use serdes_ai_responses::client::OpenResponsesModel;
use serdes_ai_responses::types::{
    CreateResponseRequest, OutputContent, OutputItem, ResponseObject, ResponseStatus,
    ResponseUsage, StreamEvent,
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{accept_async, WebSocketStream};

/// A user turn with a plain text prompt.
fn user_turn(text: &str) -> ModelRequest {
    ModelRequest::with_parts(vec![ModelRequestPart::UserPrompt(UserPromptPart::new(
        text,
    ))])
}

/// A system turn.
fn system_turn(text: &str) -> ModelRequest {
    ModelRequest::with_parts(vec![ModelRequestPart::SystemPrompt(SystemPromptPart::new(
        text,
    ))])
}

fn params() -> ModelRequestParameters {
    ModelRequestParameters::new()
}

fn settings() -> serdes_ai_core::ModelSettings {
    serdes_ai_core::ModelSettings::default()
}

/// Concatenated text parts of a response.
fn text_of(response: &serdes_ai_core::ModelResponse) -> String {
    response
        .text_parts()
        .map(|part| part.content.as_str())
        .collect()
}
type FakeWs = WebSocketStream<tokio::net::TcpStream>;

/// Accept one websocket connection.
async fn accept_ws(listener: &TcpListener) -> FakeWs {
    let (stream, _) = listener.accept().await.unwrap();
    accept_async(stream).await.unwrap()
}

/// Read one `response.create` frame from the client.
async fn read_turn(ws: &mut FakeWs) -> CreateResponseRequest {
    loop {
        let message = ws.next().await.expect("frame").expect("ws ok");
        match message {
            Message::Text(text) => {
                let mut value: serde_json::Value = serde_json::from_str(&text).unwrap();
                assert_eq!(value["type"], "response.create", "unexpected frame: {text}");
                // Codex frames are flat; everything except `type` is the
                // response payload.
                value.as_object_mut().expect("frame object").remove("type");
                return serde_json::from_value(value).unwrap();
            }
            Message::Close(_) => panic!("client closed before sending a turn"),
            _ => continue,
        }
    }
}

async fn send_completed_turn(ws: &mut FakeWs, id: &str, request: &CreateResponseRequest) {
    for event in &completed_turn(id, request) {
        send_event(ws, event).await;
    }
}

/// A minimal-but-realistic turn: item added, text delta, item done,
/// completed. The client assembles parts from the streamed item events, so
/// a bare `response.completed` would leave the folded response empty.
fn completed_turn(id: &str, request: &CreateResponseRequest) -> Vec<StreamEvent> {
    let mut response = ResponseObject::in_progress(id, 0, request.model.clone(), request);
    response.status = ResponseStatus::Completed;
    response.output = vec![OutputItem::Message {
        phase: None,
        id: format!("msg_{id}"),
        role: "assistant".to_string(),
        status: serdes_ai_responses::types::OutputItemStatus::Completed,
        content: vec![OutputContent::OutputText {
            text: "ok".to_string(),
            annotations: Vec::new(),
        }],
    }];
    response.usage = Some(ResponseUsage {
        output_tokens_details: None,
        input_tokens: Some(1),
        input_tokens_details: None,
        output_tokens: Some(1),
        total_tokens: Some(2),
    });

    vec![
        StreamEvent::OutputItemAdded {
            sequence_number: 1,
            output_index: 0,
            item: OutputItem::Message {
                phase: None,
                id: format!("msg_{id}"),
                role: "assistant".to_string(),
                status: serdes_ai_responses::types::OutputItemStatus::InProgress,
                content: Vec::new(),
            },
        },
        StreamEvent::OutputTextDelta {
            sequence_number: 2,
            item_id: format!("msg_{id}"),
            output_index: 0,
            content_index: 0,
            delta: "ok".to_string(),
        },
        StreamEvent::OutputItemDone {
            sequence_number: 3,
            output_index: 0,
            item: response.output[0].clone(),
        },
        StreamEvent::ResponseCompleted {
            sequence_number: 4,
            response,
        },
    ]
}

async fn send_event(ws: &mut FakeWs, event: &StreamEvent) {
    ws.send(Message::Text(serde_json::to_string(event).unwrap().into()))
        .await
        .unwrap();
}

#[tokio::test]
async fn stale_continuation_clears_chain_and_replays_full_input() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;

        // Turn 1: full input, no continuation.
        let request = read_turn(&mut ws).await;
        assert!(request.previous_response_id.is_none());
        send_completed_turn(&mut ws, "resp_1", &request).await;

        // Turn 2: client chains onto resp_1 and sends only the new item.
        let request = read_turn(&mut ws).await;
        assert_eq!(request.previous_response_id.as_deref(), Some("resp_1"));
        let items = match &request.input {
            serdes_ai_responses::types::ResponseInput::Items(items) => items.len(),
            other => panic!("expected items, got {other:?}"),
        };
        assert_eq!(items, 1, "chained turn sends only new input");

        // The chain is stale from the server's point of view.
        let envelope = serde_json::json!({
            "type": "error",
            "status_code": 404,
            "error": {
                "code": "previous_response_not_found",
                "message": "previous response not found: resp_1",
            }
        });
        ws.send(Message::Text(envelope.to_string().into()))
            .await
            .unwrap();

        // Retry: no continuation id, full input replayed.
        let replay = read_turn(&mut ws).await;
        assert!(replay.previous_response_id.is_none());
        let items = match &replay.input {
            serdes_ai_responses::types::ResponseInput::Items(items) => items.len(),
            other => panic!("expected items, got {other:?}"),
        };
        assert!(
            items >= 2,
            "replay carries the full input, got {items} items"
        );
        send_completed_turn(&mut ws, "resp_2", &replay).await;
    });

    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let mut history = vec![system_turn("sys"), user_turn("first")];
    let first = client
        .request(&history, &settings(), &params())
        .await
        .expect("first turn");
    history.push(ModelRequest::with_parts(vec![
        ModelRequestPart::ModelResponse(Box::new(first)),
    ]));
    history.push(user_turn("second"));

    let second = client
        .request(&history, &settings(), &params())
        .await
        .expect("second turn after stale-continuation recovery");
    assert_eq!(text_of(&second), "ok");
    server.await.unwrap();
}

/// Read one `response.create` frame and return its raw text next to the decoded request.
async fn read_raw_turn(ws: &mut FakeWs) -> (String, CreateResponseRequest) {
    loop {
        let message = ws.next().await.expect("frame").expect("ws ok");
        match message {
            Message::Text(text) => {
                let raw = text.to_string();
                let mut value: serde_json::Value = serde_json::from_str(&raw).unwrap();
                assert_eq!(value["type"], "response.create", "unexpected frame: {raw}");
                value.as_object_mut().expect("frame object").remove("type");
                return (raw, serde_json::from_value(value).unwrap());
            }
            Message::Close(_) => panic!("client closed before sending a turn"),
            _ => continue,
        }
    }
}

#[tokio::test]
async fn each_frame_is_serialized_once_and_the_digest_covers_the_sent_text() {
    use serdes_ai_models::telemetry::{Collector, RequestDigest};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let (fresh, request) = read_raw_turn(&mut ws).await;
        send_completed_turn(&mut ws, "resp_1", &request).await;

        // Chained turn: only the new item, with the continuation id.
        let (chained, request) = read_raw_turn(&mut ws).await;
        assert_eq!(request.previous_response_id.as_deref(), Some("resp_1"));
        let envelope = serde_json::json!({
            "type": "error",
            "status_code": 404,
            "error": {"code": "previous_response_not_found", "message": "gone"}
        });
        ws.send(Message::Text(envelope.to_string().into()))
            .await
            .unwrap();

        // Stale continuation: the client replays the full input as a new frame.
        let (replay, request) = read_raw_turn(&mut ws).await;
        assert!(request.previous_response_id.is_none());
        send_completed_turn(&mut ws, "resp_2", &request).await;
        (fresh, chained, replay)
    });

    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let mut history = vec![system_turn("sys"), user_turn("first \u{e9}\u{1f980}")];
    let first_collector = Collector::default();
    let first = first_collector
        .scope(client.request(&history, &settings(), &params()))
        .await
        .expect("first turn");
    history.push(ModelRequest::with_parts(vec![
        ModelRequestPart::ModelResponse(Box::new(first)),
    ]));
    history.push(user_turn("second"));
    let second_collector = Collector::default();
    second_collector
        .scope(client.request(&history, &settings(), &params()))
        .await
        .expect("second turn after stale-continuation recovery");
    let (fresh, chained, replay) = server.await.unwrap();

    assert_eq!(
        first_collector.snapshot().request,
        Some(RequestDigest::of(fresh.as_bytes()))
    );
    // The collector keeps the last frame of the call: the replay after the stale chain.
    assert_eq!(
        second_collector.snapshot().request,
        Some(RequestDigest::of(replay.as_bytes()))
    );
    assert_ne!(chained, replay);
    assert!(chained.contains("\"previous_response_id\":\"resp_1\""));
    assert!(!replay.contains("previous_response_id"));
}

#[tokio::test]
async fn reconnect_resends_the_same_frame_text_and_the_digest_covers_it() {
    use serdes_ai_models::telemetry::{Collector, RequestDigest};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let (first, _) = read_raw_turn(&mut ws).await;
        let envelope = serde_json::json!({
            "type": "error",
            "status_code": 429,
            "error": {"code": "websocket_connection_limit_reached", "message": "limit"}
        });
        ws.send(Message::Text(envelope.to_string().into()))
            .await
            .unwrap();
        ws.send(Message::Close(None)).await.unwrap();
        drop(ws);

        let mut ws = accept_ws(&listener).await;
        let (second, request) = read_raw_turn(&mut ws).await;
        send_completed_turn(&mut ws, "resp_1", &request).await;
        (first, second)
    });

    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let collector = Collector::default();
    collector
        .scope(client.request(&[user_turn("hello \u{e9}")], &settings(), &params()))
        .await
        .expect("turn succeeds after reconnect");
    let (first, second) = server.await.unwrap();
    assert_eq!(first, second, "a fresh socket carries the same full frame");
    assert_eq!(
        collector.snapshot().request,
        Some(RequestDigest::of(second.as_bytes()))
    );
}

#[tokio::test]
async fn connection_limit_error_reconnects_on_a_fresh_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        // First connection: refuse the very first turn with the limit error
        // and drop the socket.
        let mut ws = accept_ws(&listener).await;
        let _request = read_turn(&mut ws).await;
        let envelope = serde_json::json!({
            "type": "error",
            "status_code": 429,
            "error": {
                "code": "websocket_connection_limit_reached",
                "message": "websocket connection lifetime limit reached",
            }
        });
        ws.send(Message::Text(envelope.to_string().into()))
            .await
            .unwrap();
        ws.send(Message::Close(None)).await.unwrap();
        drop(ws);

        // Second connection: fresh session, full input, no continuation.
        let mut ws = accept_ws(&listener).await;
        let request = read_turn(&mut ws).await;
        assert!(request.previous_response_id.is_none());
        send_completed_turn(&mut ws, "resp_1", &request).await;
    });

    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let response = client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .expect("turn succeeds after reconnect");
    assert_eq!(text_of(&response), "ok");
    server.await.unwrap();
}

mod tool_lifecycle;

async fn tool_server(
    events: Vec<StreamEvent>,
) -> (OpenResponsesModel, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let _ = read_turn(&mut ws).await;
        // Queue the complete semantic witness in one checked flush; rejection
        // must not race the producer's later success evidence.
        for event in events {
            ws.feed(Message::Text(serde_json::to_string(&event).unwrap().into()))
                .await
                .unwrap();
        }
        ws.flush().await.unwrap();
        let deadline = tokio::time::sleep(std::time::Duration::from_millis(150));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                connection = listener.accept() => panic!("request replay on new connection: {connection:?}"),
                frame = ws.next() => match frame {
                    Some(Ok(Message::Text(_))) => panic!("request replay on accepted socket"),
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {},
                    _ => { tokio::select! {
                        _ = &mut deadline => break,
                        connection = listener.accept() => panic!("request replay after close: {connection:?}"),
                    } }
                }
            }
        }
    });
    (
        OpenResponsesModel::new("fixture", format!("ws://{addr}/responses")),
        server,
    )
}

#[tokio::test]
async fn tool_lifecycle_contradictions_fail_folded_and_public_ws_without_replay() {
    for case in ["item", "done", "terminal"] {
        for streaming in [false, true] {
            let (model, server) = tool_server(tool_lifecycle::events(Some(case))).await;
            if streaming {
                let mut stream = model
                    .request_stream(&[user_turn("tool")], &settings(), &params())
                    .await
                    .unwrap();
                let mut errors = 0;
                while let Some(event) = stream.next().await {
                    match event {
                        Ok(event) => assert!(!matches!(
                            event,
                            serdes_ai_core::messages::ModelResponseStreamEvent::StreamComplete(_)
                        )),
                        Err(error) => {
                            errors += 1;
                            assert!(matches!(
                                error,
                                serdes_ai_models::ModelError::InvalidResponse(_)
                            ));
                            assert!(!error.is_retryable());
                            assert!(!error.to_string().contains("SECRET"));
                        }
                    }
                }
                assert_eq!(errors, 1);
            } else {
                let error = model
                    .request(&[user_turn("tool")], &settings(), &params())
                    .await
                    .unwrap_err();
                assert!(matches!(
                    error,
                    serdes_ai_models::ModelError::InvalidResponse(_)
                ));
                assert!(!error.is_retryable());
            }
            server.await.unwrap();
        }
    }
}

#[tokio::test]
async fn consistent_tool_ws_preserves_raw_argument_bytes() {
    let (model, server) = tool_server(tool_lifecycle::events(None)).await;
    let response = model
        .request(&[user_turn("tool")], &settings(), &params())
        .await
        .unwrap();
    assert_eq!(
        response
            .tool_call_parts()
            .next()
            .unwrap()
            .args
            .to_json_string()
            .unwrap(),
        "{} \n"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn live_codex_wire_shapes_complete_over_ws() {
    for done_only in [false, true] {
        let expected = tool_lifecycle::live_arguments(done_only);
        let (model, server) = tool_server(tool_lifecycle::live_events(done_only, None)).await;
        let response = model
            .request(&[user_turn("tool")], &settings(), &params())
            .await
            .unwrap();
        let folded: Vec<String> = response
            .tool_call_parts()
            .map(|part| part.args.to_json_string().unwrap())
            .collect();
        assert_eq!(folded, expected);
        server.await.unwrap();
    }
}

#[tokio::test]
async fn live_codex_wire_contradictions_still_fail_over_ws_without_replay() {
    for (done_only, case) in [
        (false, "done"),
        (false, "item"),
        (true, "done"),
        (true, "item"),
        (true, "terminal"),
    ] {
        let (model, server) = tool_server(tool_lifecycle::live_events(done_only, Some(case))).await;
        let error = model
            .request(&[user_turn("tool")], &settings(), &params())
            .await
            .unwrap_err();
        assert!(
            matches!(error, serdes_ai_models::ModelError::InvalidResponse(_))
                && !error.is_retryable(),
            "done_only={done_only} case={case}: {error:?}"
        );
        server.await.unwrap();
    }
}

#[tokio::test]
async fn changed_scope_reconnects_without_previous_response() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let first = read_turn(&mut ws).await;
        send_completed_turn(&mut ws, "previous", &first).await;
        // A turn on the old connection is the failure under test. Watch it apart from the
        // accept, which must not be cancelled between the TCP accept and the handshake.
        let mut old = tokio::spawn(async move {
            while let Some(message) = ws.next().await {
                assert!(!matches!(message, Ok(Message::Text(_))), "reused old scope");
            }
        });
        let stream = tokio::select! {
            accepted = listener.accept() => accepted.unwrap().0,
            closed = &mut old => {
                closed.unwrap();
                listener.accept().await.unwrap().0
            }
        };
        let mut fresh = accept_async(stream).await.unwrap();
        let second = read_turn(&mut fresh).await;
        assert!(second.previous_response_id.is_none());
        send_completed_turn(&mut fresh, "fresh", &second).await;
    });
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    for scope in ["old", "new"] {
        let mut settings = settings();
        settings.extra = Some(serde_json::json!({"continuation_scope":scope}));
        client
            .request(&[user_turn(scope)], &settings, &params())
            .await
            .unwrap();
    }
    server.await.unwrap();
}

mod ws_records;

mod ws_errors;

mod ws_chain;

mod ws_codex;

mod ws_fallback;

mod ws_resend;

#[tokio::test]
async fn records_are_one_fragmented_text_message_with_the_original_digest() {
    use serdes_ai_models::telemetry::{Collector, RequestDigest};
    use std::sync::{atomic::Ordering, Arc};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = OpenResponsesModel::new(
        "fixture",
        format!("ws://{}", listener.local_addr().unwrap()),
    );
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let mut bytes = Vec::new();
        assert!(
            ws_records::read_fragments(ws.get_mut(), |part| bytes.extend_from_slice(part)).await
        );
        let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["type"], "response.create");
        let request: CreateResponseRequest = serde_json::from_value(json).unwrap();
        let history = vec![user_turn(&"x".repeat(8192)); 64];
        let (_, items) = serdes_ai_responses::convert::history_to_wire(&history, 0).unwrap();
        assert_eq!(
            request.input,
            serdes_ai_responses::ResponseInput::Items(items)
        );
        send_completed_turn(&mut ws, "resp_1", &request).await;
        RequestDigest::of(&bytes)
    });
    let feed = Arc::new(ws_records::Feed {
        records: 64,
        fail_at_end: false,
        opens: Default::default(),
    });
    let collector = Collector::default();
    let response = collector
        .scope(client.request_records(feed.clone(), &settings(), &params()))
        .await
        .unwrap();
    assert_eq!(text_of(&response), "ok");
    assert_eq!(feed.opens.load(Ordering::Relaxed), 1);
    assert_eq!(collector.snapshot().request, Some(server.await.unwrap()));
}

#[tokio::test]
async fn broken_record_abandons_partial_message_without_fin_or_retry() {
    use serdes_ai_models::{telemetry::Collector, ModelError};
    use std::sync::{atomic::Ordering, Arc};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = OpenResponsesModel::new(
        "fixture",
        format!("ws://{}", listener.local_addr().unwrap()),
    );
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let mut bytes = 0;
        assert!(!ws_records::read_fragments(ws.get_mut(), |part| bytes += part.len()).await);
        assert!(bytes > 0);
    });
    let feed = Arc::new(ws_records::Feed {
        records: 64,
        fail_at_end: true,
        opens: Default::default(),
    });
    let collector = Collector::default();
    let error = collector
        .scope(client.request_records(feed.clone(), &settings(), &params()))
        .await
        .unwrap_err();
    assert!(
        matches!(error, ModelError::History(ref message) if message == "broken record"),
        "{error}"
    );
    assert!(collector.snapshot().request.is_none());
    assert_eq!(feed.opens.load(Ordering::Relaxed), 1);
    tokio::time::timeout(std::time::Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
}
