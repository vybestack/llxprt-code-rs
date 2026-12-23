//! The Codex contract over WebSocket.

use super::*;
use serdes_ai_core::{ModelResponse, ModelSettings};
use serdes_ai_responses::ResponseInput;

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
