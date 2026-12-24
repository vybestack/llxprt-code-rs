//! Failures reported by the WebSocket transport.

use super::*;
use serdes_ai_models::error::{cause::TerminalCause, TransportDetail, TransportOrigin};
use serdes_ai_models::ModelError;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Answer one request with a plain HTTP response.
async fn refuse(listener: TcpListener, response: String) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = Vec::new();
    let mut chunk = [0; 4096];
    // The head ends the upgrade request; a POST body is drained until its end.
    loop {
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0);
        request.extend_from_slice(&chunk[..read]);
        let text = String::from_utf8_lossy(&request);
        if text.starts_with("GET ") && text.ends_with("\r\n\r\n") || text.ends_with("0\r\n\r\n") {
            break;
        }
    }
    stream.write_all(response.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
}

async fn refusal(scheme: &str, response: &str) -> TransportDetail {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "{scheme}://{}/v1/responses?token=SECRET",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(refuse(listener, response.to_string()));
    let mut client = OpenResponsesModel::new("test-model", endpoint).bearer("SECRET");
    if scheme == "http" {
        client = client.codex_http();
    }
    let error = client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("SECRET"));
    server.await.unwrap();
    match error {
        ModelError::Transport(detail) => detail,
        other => panic!("expected a transport failure, got {other:?}"),
    }
}

#[tokio::test]
async fn handshake_refusals_match_the_http_transport() {
    let long = "x".repeat(900);
    for (status, header, body, retry) in [
        (401, "", "unauthorized", None),
        (403, "", "forbidden", None),
        (429, "Retry-After: 7\r\n", "slow down", Some(7)),
        (503, "", long.as_str(), None),
    ] {
        let response = format!(
            "HTTP/1.1 {status} Refused\r\n{header}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let socket = refusal("ws", &response).await;
        let http = refusal("http", &response).await;
        assert_eq!(socket.origin, TransportOrigin::Status(status));
        assert_eq!(socket.body_bytes, body.len());
        assert_eq!(
            socket.body_prefix.as_deref(),
            Some(&body[..body.len().min(512)])
        );
        assert_eq!(
            socket.retry_after,
            retry.map(std::time::Duration::from_secs)
        );
        assert_eq!(format!("{socket:?}"), format!("{http:?}"));
    }
}

#[tokio::test]
async fn refused_connection_is_a_connect_failure_with_its_cause() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/?token=SECRET"));
    let error = client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .unwrap_err();
    assert!(!error.to_string().contains("SECRET"));
    let ModelError::Transport(detail) = error else {
        panic!("expected a transport failure, got {error:?}")
    };
    assert_eq!(detail.origin, TransportOrigin::Connect);
    assert_eq!(detail.terminal_cause, TerminalCause::ConnectionRefused);
    assert_eq!(detail.body_prefix, None);
}

/// Send `frames` in reply to one turn and return the resulting error.
async fn failed_turn(frames: Vec<String>) -> ModelError {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        read_turn(&mut ws).await;
        for frame in frames {
            ws.send(Message::Text(frame.into())).await.unwrap();
        }
        // Hold the socket until the client drops it, so only the frames decide.
        while let Some(Ok(_)) = ws.next().await {}
    });
    let client = OpenResponsesModel::new("test-model", format!("ws://{addr}/v1/responses"));
    let error = client
        .request(&[user_turn("hello")], &settings(), &params())
        .await
        .unwrap_err();
    server.await.unwrap();
    error
}

fn output_frames() -> Vec<String> {
    let added = StreamEvent::OutputItemAdded {
        sequence_number: 1,
        output_index: 0,
        item: OutputItem::Message {
            phase: None,
            id: "msg".to_string(),
            role: "assistant".to_string(),
            status: serdes_ai_responses::types::OutputItemStatus::InProgress,
            content: Vec::new(),
        },
    };
    vec![serde_json::to_string(&added).unwrap()]
}

/// The error frame as the live backend spells it, with a secret in every free field.
fn provider_frame(status: u16, kind: &str, code: Option<&str>) -> String {
    serde_json::json!({
        "type": "error",
        "status": status,
        "headers": {"x-private": "SECRET"},
        "error": {"type": kind, "code": code, "message": "SECRET", "plan_type": "SECRET"}
    })
    .to_string()
}

fn api_parts(error: ModelError) -> (String, String) {
    match error {
        ModelError::Api { message, code } => {
            assert!(!message.contains("SECRET"), "{message}");
            (message, code.unwrap())
        }
        other => panic!("expected a provider error, got {other:?}"),
    }
}

#[tokio::test]
async fn provider_errors_use_the_sse_categories() {
    for (status, kind, code, expected) in [
        (
            429,
            "usage_limit_reached",
            None,
            "sse_provider_quota_before_output",
        ),
        (
            429,
            "error",
            Some("rate_limit_exceeded"),
            "sse_provider_rate_limit_exceeded",
        ),
        (
            400,
            "invalid_request_error",
            Some("context_length_exceeded"),
            "sse_provider_context_length_exceeded",
        ),
    ] {
        let error = failed_turn(vec![provider_frame(status, kind, code)]).await;
        let (message, category) = api_parts(error);
        assert_eq!(category, expected);
        assert!(message.starts_with("responses websocket: provider error"));
    }
}

#[tokio::test]
async fn quota_after_output_is_a_rate_limit() {
    let mut frames = output_frames();
    frames.push(provider_frame(429, "usage_limit_reached", None));
    let (_, category) = api_parts(failed_turn(frames).await);
    assert_eq!(category, "sse_provider_rate_limit_exceeded");
}

#[tokio::test]
async fn failed_response_matches_the_sse_category() {
    let request: CreateResponseRequest =
        serde_json::from_value(serde_json::json!({"model": "fixture", "input": []})).unwrap();
    let mut response = ResponseObject::in_progress("r", 1, "fixture", &request);
    response.status = ResponseStatus::Failed;
    response.error = Some(
        serde_json::from_value(
            serde_json::json!({"code": "insufficient_quota", "message": "SECRET"}),
        )
        .unwrap(),
    );
    let frame = serde_json::to_string(&StreamEvent::ResponseFailed {
        sequence_number: 1,
        response,
    })
    .unwrap();
    let (_, category) = api_parts(failed_turn(vec![frame]).await);
    assert_eq!(category, "sse_provider_quota_before_output");
}

#[tokio::test]
async fn informational_events_are_ignored_and_reserved_ones_fail() {
    let error = failed_turn(vec![
        r#"{"type":"codex.rate_limits","detail":"SECRET"}"#.to_string(),
        r#"{"type":"response.output_future.delta","detail":"SECRET"}"#.to_string(),
    ])
    .await;
    let ModelError::ProtocolUnsupported(detail) = error else {
        panic!("expected a protocol error, got {error:?}")
    };
    assert!(detail.contains("event_type=response.output_future.delta"));
    assert!(!detail.contains("SECRET"));
}

#[tokio::test]
async fn malformed_frames_are_invalid_responses_without_their_content() {
    for frame in ["SECRET{", "[DONE]", r#"{"detail":"SECRET"}"#] {
        let error = failed_turn(vec![frame.to_string()]).await;
        let ModelError::InvalidResponse(detail) = error else {
            panic!("expected an invalid response, got {error:?}")
        };
        assert!(!detail.contains("SECRET"), "{detail}");
    }
}
