//! A turn chains only when the previous reply is in the history it sends.

use super::*;
use serdes_ai_core::ModelResponse;
use serdes_ai_responses::ResponseInput;

fn echo(reply: ModelResponse) -> ModelRequest {
    ModelRequest::with_parts(vec![ModelRequestPart::ModelResponse(Box::new(reply))])
}

fn item_count(request: &CreateResponseRequest) -> usize {
    match &request.input {
        ResponseInput::Items(items) => items.len(),
        other => panic!("expected items, got {other:?}"),
    }
}

/// Complete one turn, let `edit` decide what follows the sent history, and return the
/// second request. Both turns must use one socket.
async fn second_request(
    edit: impl FnOnce(ModelResponse) -> Vec<ModelRequest>,
) -> CreateResponseRequest {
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
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let mut history = vec![user_turn("first")];
    let first = client
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    history.extend(edit(first));
    client
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    server.await.unwrap()
}

#[tokio::test]
async fn accepted_reply_chains_and_sends_only_new_items() {
    let request = second_request(|reply| vec![echo(reply), user_turn("second")]).await;
    assert_eq!(request.previous_response_id.as_deref(), Some("resp_1"));
    assert_eq!(item_count(&request), 1);
}

#[tokio::test]
async fn only_the_chained_reply_is_left_out() {
    let request = second_request(|reply| {
        let mut other = reply.clone();
        other.vendor_id = None;
        vec![echo(reply), echo(other), user_turn("second")]
    })
    .await;
    assert_eq!(request.previous_response_id.as_deref(), Some("resp_1"));
    assert_eq!(item_count(&request), 2);
}

#[tokio::test]
async fn missing_reply_sends_everything_without_a_chain() {
    let request = second_request(|_| vec![user_turn("second")]).await;
    assert_eq!(request.previous_response_id, None);
    assert_eq!(item_count(&request), 2);
}

#[tokio::test]
async fn history_ending_at_the_sent_prefix_does_not_chain() {
    let request = second_request(|_| Vec::new()).await;
    assert_eq!(request.previous_response_id, None);
    assert_eq!(item_count(&request), 1);
}

#[tokio::test]
async fn another_reply_or_one_without_an_id_sends_everything() {
    for vendor_id in [Some("resp_other".to_string()), None] {
        let request = second_request(|mut reply| {
            reply.vendor_id = vendor_id;
            vec![echo(reply), user_turn("second")]
        })
        .await;
        assert_eq!(request.previous_response_id, None);
        assert_eq!(item_count(&request), 3);
    }
}
