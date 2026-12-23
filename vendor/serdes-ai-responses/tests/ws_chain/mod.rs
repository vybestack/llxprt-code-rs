//! A turn chains only when the previous reply is in the history it sends.

use super::*;
use serdes_ai_core::messages::{ModelResponsePart, ToolReturnPart};
use serdes_ai_core::ModelResponse;
use serdes_ai_responses::{OutputItem, ResponseInput};

type Turn = fn(&str, &CreateResponseRequest) -> Vec<StreamEvent>;

/// A completed turn of two tool calls. As on the live backend, the terminal response
/// lists no output.
fn call_turn(id: &str, request: &CreateResponseRequest) -> Vec<StreamEvent> {
    let mut events = Vec::new();
    for (output_index, call_id) in (0..).zip(["call_a", "call_b"]) {
        let item_id = format!("fc_{call_id}");
        let item = |arguments: &str, status: &str| -> OutputItem {
            serde_json::from_value(serde_json::json!({
                "type": "function_call", "id": item_id, "call_id": call_id,
                "name": "list_directory", "arguments": arguments, "status": status
            }))
            .unwrap()
        };
        events.extend([
            StreamEvent::OutputItemAdded {
                sequence_number: 0,
                output_index,
                item: item("", "in_progress"),
            },
            StreamEvent::FunctionCallArgumentsDone {
                sequence_number: 1,
                output_index,
                item_id: item_id.clone(),
                arguments: "{}".into(),
            },
            StreamEvent::OutputItemDone {
                sequence_number: 2,
                output_index,
                item: item("{}", "completed"),
            },
        ]);
    }
    let mut response = ResponseObject::in_progress(id, 0, request.model.clone(), request);
    response.status = ResponseStatus::Completed;
    events.push(StreamEvent::ResponseCompleted {
        sequence_number: 3,
        response,
    });
    events
}

fn result_of(call_id: &str) -> ModelRequest {
    ModelRequest::with_parts(vec![ModelRequestPart::ToolReturn(
        ToolReturnPart::new("list_directory", "ok").with_tool_call_id(call_id),
    )])
}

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
    second_request_after(completed_turn, edit).await
}

async fn second_request_after(
    turn: Turn,
    edit: impl FnOnce(ModelResponse) -> Vec<ModelRequest>,
) -> CreateResponseRequest {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        let first = read_turn(&mut ws).await;
        for event in &turn("resp_1", &first) {
            send_event(&mut ws, event).await;
        }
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

/// Answer both calls of `call_turn` after a reply that `edit` changed.
async fn after_calls(edit: impl FnOnce(&mut ModelResponse)) -> CreateResponseRequest {
    second_request_after(call_turn, |mut reply| {
        edit(&mut reply);
        vec![echo(reply), result_of("call_a"), result_of("call_b")]
    })
    .await
}

fn assert_full_send(request: &CreateResponseRequest) {
    assert_eq!(request.previous_response_id, None);
    // The prompt, both calls and both results.
    assert_eq!(item_count(request), 5);
}

#[tokio::test]
async fn a_reply_without_an_id_chains_by_its_call_ids() {
    let request = after_calls(|reply| reply.vendor_id = None).await;
    assert_eq!(request.previous_response_id.as_deref(), Some("resp_1"));
    assert_eq!(item_count(&request), 2);
}

#[tokio::test]
async fn a_reply_without_an_id_but_with_other_call_ids_sends_everything() {
    let request = after_calls(|reply| {
        reply.vendor_id = None;
        let Some(ModelResponsePart::ToolCall(call)) = reply.parts.last_mut() else {
            panic!("a call reply");
        };
        call.tool_call_id = Some("call_c".into());
    })
    .await;
    assert_full_send(&request);
}

#[tokio::test]
async fn a_reply_without_an_id_but_with_reordered_calls_sends_everything() {
    let request = after_calls(|reply| {
        reply.vendor_id = None;
        reply.parts.reverse();
    })
    .await;
    assert_full_send(&request);
}

#[tokio::test]
async fn another_id_sends_everything_although_the_call_ids_match() {
    let request = after_calls(|reply| reply.vendor_id = Some("resp_other".into())).await;
    assert_full_send(&request);
}
