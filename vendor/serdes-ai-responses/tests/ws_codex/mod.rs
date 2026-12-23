//! The Codex contract over WebSocket.

use super::*;
use serdes_ai_core::{ModelResponse, ModelSettings};
use serdes_ai_responses::ResponseInput;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::http::HeaderMap;

fn echo(reply: ModelResponse) -> ModelRequest {
    ModelRequest::with_parts(vec![ModelRequestPart::ModelResponse(Box::new(reply))])
}

fn capped() -> ModelSettings {
    ModelSettings {
        max_tokens: Some(512),
        ..Default::default()
    }
}

fn item_count(request: &CreateResponseRequest) -> usize {
    match &request.input {
        ResponseInput::Items(items) => items.len(),
        other => panic!("expected items, got {other:?}"),
    }
}

#[tokio::test]
async fn codex_turns_store_nothing_send_no_cap_and_chain_with_deltas() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let mut frames = Vec::new();
        for id in ["resp_1", "resp_2", "resp_3"] {
            let (raw, request) = read_raw_turn(&mut ws).await;
            send_completed_turn(&mut ws, id, &request).await;
            frames.push((raw, request));
        }
        frames
    });
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses")).codex();
    let mut history = vec![user_turn("first")];
    let first = client
        .request(&history, &capped(), &params())
        .await
        .unwrap();
    history.extend([echo(first), user_turn("second")]);
    let second = client
        .request(&history, &capped(), &params())
        .await
        .unwrap();
    // Nothing new after the reply: the codex contract still sends a list.
    history.push(echo(second));
    client
        .request(&history, &capped(), &params())
        .await
        .unwrap();

    let frames = server.await.unwrap();
    for (raw, request) in &frames {
        assert_eq!(request.store, Some(false), "{raw}");
        assert!(!raw.contains("max_output_tokens"), "{raw}");
    }
    assert_eq!(frames[0].1.previous_response_id, None);
    assert_eq!(frames[1].1.previous_response_id.as_deref(), Some("resp_1"));
    assert_eq!(item_count(&frames[1].1), 1);
    assert_eq!(frames[2].1.previous_response_id.as_deref(), Some("resp_2"));
    assert_eq!(item_count(&frames[2].1), 0);
}

/// Accept one websocket connection and keep its handshake headers.
// The callback's error type is fixed by tungstenite.
#[allow(clippy::result_large_err)]
async fn accept_authorized(listener: &TcpListener) -> (FakeWs, HeaderMap) {
    let (stream, _) = listener.accept().await.unwrap();
    let mut headers = HeaderMap::new();
    let ws = accept_hdr_async(stream, |request: &Request, response: Response| {
        headers = request.headers().clone();
        Ok(response)
    })
    .await
    .unwrap();
    (ws, headers)
}

#[tokio::test]
async fn attempts_with_one_credential_share_the_socket_and_the_chain() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let first = read_turn(&mut ws).await;
        send_completed_turn(&mut ws, "resp_1", &first).await;
        let second = read_turn(&mut ws).await;
        send_completed_turn(&mut ws, "resp_2", &second).await;
        second
    });
    let base =
        OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses")).codex_http();
    let mut history = vec![user_turn("first")];
    let first = base
        .codex_attempt("token", "account")
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    history.extend([echo(first), user_turn("second")]);
    base.codex_attempt("token", "account")
        .request(&history, &settings(), &params())
        .await
        .unwrap();

    let second = server.await.unwrap();
    assert_eq!(second.previous_response_id.as_deref(), Some("resp_1"));
    assert_eq!(item_count(&second), 1);
}

#[tokio::test]
async fn a_changed_credential_opens_a_new_socket_with_the_full_history() {
    for (bearer, account) in [("renewed", "account"), ("token", "other")] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut old, _) = accept_authorized(&listener).await;
            let first = read_turn(&mut old).await;
            send_completed_turn(&mut old, "resp_1", &first).await;
            let (mut ws, headers) = accept_authorized(&listener).await;
            let second = read_turn(&mut ws).await;
            send_completed_turn(&mut ws, "resp_2", &second).await;
            while let Some(message) = old.next().await {
                assert!(
                    !matches!(message, Ok(Message::Text(_))),
                    "used old credential"
                );
            }
            (headers, second)
        });
        let base =
            OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses")).codex();
        let mut history = vec![user_turn("first")];
        let first = base
            .codex_attempt("token", "account")
            .request(&history, &settings(), &params())
            .await
            .unwrap();
        history.extend([echo(first), user_turn("second")]);
        base.codex_attempt(bearer, account)
            .request(&history, &settings(), &params())
            .await
            .unwrap();

        let (headers, second) = server.await.unwrap();
        assert_eq!(
            headers["authorization"],
            format!("Bearer {bearer}").as_str()
        );
        assert_eq!(headers["chatgpt-account-id"], account);
        assert_eq!(second.previous_response_id, None);
        assert_eq!(item_count(&second), 3);
    }
}
