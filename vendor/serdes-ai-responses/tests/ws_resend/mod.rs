//! A call sends once; only explicit refusals before output are answered by sending again.

use super::*;
use serdes_ai_models::ModelError;
use serdes_ai_responses::ResponseInput;

/// Lose the socket on the second call, with or without partial output, then check that
/// the third call starts over.
async fn lost_socket(partial: bool, close_frame: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let first = read_turn(&mut ws).await;
        send_completed_turn(&mut ws, "resp_1", &first).await;
        let lost = read_turn(&mut ws).await;
        assert_eq!(lost.previous_response_id.as_deref(), Some("resp_1"));
        if partial {
            send_event(
                &mut ws,
                &StreamEvent::OutputItemAdded {
                    sequence_number: 1,
                    output_index: 0,
                    item: OutputItem::Message {
                        phase: None,
                        id: "msg_lost".to_string(),
                        role: "assistant".to_string(),
                        status: serdes_ai_responses::types::OutputItemStatus::InProgress,
                        content: Vec::new(),
                    },
                },
            )
            .await;
            send_event(
                &mut ws,
                &StreamEvent::OutputTextDelta {
                    sequence_number: 2,
                    item_id: "msg_lost".to_string(),
                    output_index: 0,
                    content_index: 0,
                    delta: "par".to_string(),
                },
            )
            .await;
        }
        if close_frame {
            ws.send(Message::Close(None)).await.unwrap();
        }
        drop(ws);

        // The next connection belongs to the third call, so the second sent once.
        let mut ws = accept_ws(&listener).await;
        let fresh = read_turn(&mut ws).await;
        assert_eq!(fresh.previous_response_id, None);
        match &fresh.input {
            ResponseInput::Items(items) => assert_eq!(items.len(), 4),
            other => panic!("expected items, got {other:?}"),
        }
        send_completed_turn(&mut ws, "resp_3", &fresh).await;
    });

    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let mut history = vec![user_turn("first")];
    let first = client
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    history.push(ModelRequest::with_parts(vec![
        ModelRequestPart::ModelResponse(Box::new(first)),
    ]));
    history.push(user_turn("second"));
    let error = client
        .request(&history, &settings(), &params())
        .await
        .unwrap_err();
    let expected = if partial { 2 } else { 0 };
    assert!(
        matches!(error, ModelError::StreamInterrupted { events } if events == expected),
        "{error:?}"
    );
    history.push(user_turn("third"));
    client
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn lost_socket_is_an_interruption_and_the_next_call_starts_over() {
    for partial in [false, true] {
        for close_frame in [false, true] {
            lost_socket(partial, close_frame).await;
        }
    }
}

async fn send_refusal(ws: &mut FakeWs, status: u16, code: &str) {
    let envelope = serde_json::json!({
        "type": "error",
        "status_code": status,
        "error": {"code": code, "message": "refused"}
    });
    ws.send(Message::Text(envelope.to_string().into()))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_second_stale_continuation_refusal_is_returned() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        for _ in 0..2 {
            read_turn(&mut ws).await;
            send_refusal(&mut ws, 404, "previous_response_not_found").await;
        }
        while let Some(Ok(message)) = ws.next().await {
            assert!(!matches!(message, Message::Text(_)), "sent a third time");
        }
    });
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .unwrap_err();
    server.await.unwrap();
}

#[tokio::test]
async fn a_second_connection_limit_refusal_is_returned() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let mut ws = accept_ws(&listener).await;
            read_turn(&mut ws).await;
            send_refusal(&mut ws, 429, "websocket_connection_limit_reached").await;
        }
        listener
    });
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .unwrap_err();
    let listener = server.await.unwrap();
    let third =
        tokio::time::timeout(std::time::Duration::from_millis(150), listener.accept()).await;
    assert!(third.is_err(), "connected a third time");
}
