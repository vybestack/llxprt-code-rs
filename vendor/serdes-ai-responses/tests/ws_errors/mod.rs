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
