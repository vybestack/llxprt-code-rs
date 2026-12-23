//! A failed Codex handshake moves the call to HTTP on the same listener.

use super::*;
use serdes_ai_core::messages::ModelResponseStreamEvent;
use serdes_ai_core::ModelResponse;
use serdes_ai_models::error::{cause::TerminalCause, TransportClass, TransportOrigin};
use serdes_ai_models::history::SharedHistory;
use serdes_ai_models::ModelError;
use serdes_ai_responses::ResponseInput;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Clone, Copy)]
enum Post {
    Completed,
    /// A 429 whose quota body follows its headers in a later packet.
    LateQuota,
}

/// One request as received: its head, and the body without transfer framing.
#[derive(Clone)]
struct Received {
    head: String,
    body: Vec<u8>,
}

impl Received {
    fn method(&self) -> &str {
        self.head.split(' ').next().unwrap()
    }
}

type Log = Arc<Mutex<Vec<Received>>>;

fn methods(log: &Log) -> Vec<String> {
    let log = log.lock().unwrap();
    log.iter().map(|r| r.method().to_string()).collect()
}

fn dechunk(mut raw: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = raw.windows(2).position(|w| w == b"\r\n")?;
        let size = std::str::from_utf8(&raw[..line]).unwrap();
        let size = usize::from_str_radix(size, 16).unwrap();
        raw = &raw[line + 2..];
        if size == 0 {
            return (raw == b"\r\n").then_some(body);
        }
        body.extend_from_slice(raw.get(..size)?);
        raw = raw.get(size + 2..)?;
    }
}

async fn receive(stream: &mut TcpStream) -> Received {
    let mut raw = Vec::new();
    loop {
        let mut chunk = [0; 4096];
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "request ended early");
        raw.extend_from_slice(&chunk[..read]);
        let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8(raw[..end].to_vec()).unwrap();
        let rest = &raw[end + 4..];
        let body = if head.starts_with("GET ") {
            Some(Vec::new())
        } else {
            let lower = head.to_ascii_lowercase();
            match lower
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
            {
                Some(n) => (rest.len() >= n.parse().unwrap()).then(|| rest.to_vec()),
                None => dechunk(rest),
            }
        };
        if let Some(body) = body {
            return Received { head, body };
        }
    }
}

/// Refuse every upgrade with `upgrade` and answer every POST as `post` says.
async fn serve(upgrade: u16, post: Post) -> (String, Log) {
    serve_after(Duration::ZERO, upgrade, post).await
}

/// [`serve`], holding each refusal back for `delay`.
async fn serve_after(delay: Duration, upgrade: u16, post: Post) -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let log = Log::default();
    let seen = Arc::clone(&log);
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.set_nodelay(true).unwrap();
            let request = receive(&mut stream).await;
            let is_get = request.method() == "GET";
            seen.lock().unwrap().push(request);
            if is_get {
                tokio::time::sleep(delay).await;
                let head = format!(
                    "HTTP/1.1 {upgrade} Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(head.as_bytes()).await.unwrap();
            } else {
                answer(&mut stream, post).await;
            }
            stream.shutdown().await.unwrap();
        }
    });
    (addr, log)
}

async fn answer(stream: &mut TcpStream, post: Post) {
    let (status, content_type, body) = match post {
        Post::Completed => {
            let request =
                serde_json::from_value(serde_json::json!({"model": "test-model", "input": []}))
                    .unwrap();
            let body: String = completed_turn("resp_http", &request)
                .iter()
                .map(|event| format!("data: {}\n\n", serde_json::to_string(event).unwrap()))
                .collect();
            ("200 OK", "text/event-stream", body)
        }
        Post::LateQuota => (
            "429 Too Many Requests",
            "application/json",
            r#"{"error":{"type":"usage_limit_reached"}}"#.to_string(),
        ),
    };
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    if matches!(post, Post::LateQuota) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stream.write_all(body.as_bytes()).await.unwrap();
}

fn model(url: String) -> OpenResponsesModel {
    OpenResponsesModel::new("test-model", url)
        .with_http_client(reqwest::Client::builder().no_proxy().build().unwrap())
}

fn codex(scheme: &str, addr: &str) -> OpenResponsesModel {
    model(format!("{scheme}://{addr}/v1/responses")).codex()
}

#[derive(Clone, Copy, Debug)]
enum Entry {
    Shared,
    Records,
    Stream,
}

const ENTRIES: [Entry; 3] = [Entry::Shared, Entry::Records, Entry::Stream];

/// The reply text through one of the three request entry points.
async fn call(
    client: &OpenResponsesModel,
    entry: Entry,
    history: &[ModelRequest],
) -> Result<String, ModelError> {
    let history = SharedHistory::copied_from(history);
    let (settings, params) = (settings(), params());
    let response: ModelResponse = match entry {
        Entry::Shared => client.request_shared(&history, &settings, &params).await?,
        Entry::Records => {
            let feed = Arc::new(history.lease());
            client.request_records(feed, &settings, &params).await?
        }
        Entry::Stream => {
            let mut stream = client
                .request_stream_shared(&history, &settings, &params)
                .await?;
            let mut text = String::new();
            while let Some(event) = stream.next().await {
                match event? {
                    ModelResponseStreamEvent::PartStart(start) => {
                        if let serdes_ai_core::messages::ModelResponsePart::Text(part) = start.part
                        {
                            text.push_str(&part.content);
                        }
                    }
                    ModelResponseStreamEvent::PartDelta(delta) => {
                        if let serdes_ai_core::messages::ModelResponsePartDelta::Text(delta) =
                            delta.delta
                        {
                            text.push_str(&delta.content_delta);
                        }
                    }
                    _ => {}
                }
            }
            return Ok(text);
        }
    };
    Ok(text_of(&response))
}

fn status_of(error: ModelError) -> TransportOrigin {
    match error {
        ModelError::Transport(detail) => detail.origin,
        other => panic!("expected a transport failure, got {other:?}"),
    }
}

#[tokio::test]
async fn credential_refusals_surface_without_a_post() {
    for status in [401, 402, 403] {
        for entry in ENTRIES {
            let (addr, log) = serve(status, Post::Completed).await;
            let client = codex("ws", &addr);
            let error = call(&client, entry, &[user_turn("hello")])
                .await
                .unwrap_err();
            assert_eq!(status_of(error), TransportOrigin::Status(status));
            assert_eq!(methods(&log), ["GET"]);
            assert!(!client.uses_http());
        }
    }
}

#[tokio::test]
async fn a_throttled_handshake_sends_only_that_call_over_http() {
    for entry in ENTRIES {
        let (addr, log) = serve(429, Post::LateQuota).await;
        let client = codex("ws", &addr);
        for _ in 0..2 {
            let error = call(&client, entry, &[user_turn("hello")])
                .await
                .unwrap_err();
            let ModelError::Transport(detail) = error else {
                panic!("expected a transport failure, got {error:?}")
            };
            assert_eq!(detail.classify(), TransportClass::QuotaExhausted);
            assert!(!client.uses_http());
        }
        assert_eq!(methods(&log), ["GET", "POST", "GET", "POST"], "{entry:?}");
    }
}

#[tokio::test]
async fn an_unavailable_websocket_keeps_every_attempt_on_http() {
    use serdes_ai_models::telemetry::Collector;

    for status in [426, 503] {
        for entry in ENTRIES {
            // Long enough to show in a wire clock started before the connect.
            let delay = Duration::from_secs(1);
            let (addr, log) = serve_after(delay, status, Post::Completed).await;
            let base = codex("ws", &addr);
            let history = [user_turn("hello")];
            let attempt = base.codex_attempt("first", "account");
            let collector = Collector::default();
            let reply = collector.scope(call(&attempt, entry, &history)).await;
            assert_eq!(reply.unwrap(), "ok", "{entry:?}");
            // The wire clock starts at the POST, after the delayed refusal.
            assert!(u128::from(collector.snapshot().headers_ms.unwrap()) < delay.as_millis());
            assert!(base.uses_http());

            assert_eq!(call(&base, entry, &history).await.unwrap(), "ok");
            let next = base.codex_attempt("second", "account");
            assert!(next.uses_http());
            assert_eq!(call(&next, entry, &history).await.unwrap(), "ok");
            assert_eq!(methods(&log), ["GET", "POST", "POST", "POST"]);
            let log = log.lock().unwrap();
            assert!(log[1].head.contains("authorization: Bearer first"));
            assert!(log[3].head.contains("authorization: Bearer second"));
        }
    }
}

#[tokio::test]
async fn a_refused_connection_reports_the_http_failure() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    drop(listener);
    for entry in ENTRIES {
        let client = codex("ws", &addr);
        let fallen = call(&client, entry, &[user_turn("hello")])
            .await
            .unwrap_err();
        let direct = call(&codex("http", &addr), entry, &[user_turn("hello")])
            .await
            .unwrap_err();
        assert!(client.uses_http());
        assert_eq!(format!("{fallen:?}"), format!("{direct:?}"));
        let ModelError::Transport(detail) = fallen else {
            panic!("expected a transport failure, got {fallen:?}")
        };
        assert_eq!(detail.origin, TransportOrigin::Connect);
        assert_eq!(detail.terminal_cause, TerminalCause::ConnectionRefused);
    }
}

#[tokio::test]
async fn the_fallback_posts_the_codex_http_body() {
    for entry in ENTRIES {
        let (addr, log) = serve(426, Post::Completed).await;
        let direct = codex("http", &addr);
        let mut history = vec![system_turn("sys"), user_turn("first")];
        let reply = direct
            .request(&history, &settings(), &params())
            .await
            .unwrap();
        history.push(ModelRequest::with_parts(vec![
            ModelRequestPart::ModelResponse(Box::new(reply)),
        ]));
        history.push(user_turn("second"));
        call(&direct, entry, &history).await.unwrap();
        call(&codex("ws", &addr), entry, &history).await.unwrap();

        assert_eq!(methods(&log), ["POST", "POST", "GET", "POST"]);
        let log = log.lock().unwrap();
        assert_eq!(
            String::from_utf8_lossy(&log[3].body),
            String::from_utf8_lossy(&log[1].body),
            "{entry:?}"
        );
    }
}

#[tokio::test]
async fn a_websocket_model_without_the_codex_contract_never_posts() {
    for status in [426, 429, 503] {
        for entry in ENTRIES {
            let (addr, log) = serve(status, Post::Completed).await;
            let client = model(format!("ws://{addr}/v1/responses"));
            let error = call(&client, entry, &[user_turn("hello")])
                .await
                .unwrap_err();
            assert_eq!(status_of(error), TransportOrigin::Status(status));
            assert_eq!(methods(&log), ["GET"]);
            assert!(!client.uses_http());
        }
    }
}

#[tokio::test]
async fn a_socket_lost_after_sending_does_not_post() {
    for entry in ENTRIES {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let mut ws = accept_ws(&listener).await;
            read_turn(&mut ws).await;
            drop(ws);
            listener
        });
        let client = codex("ws", &addr);
        let error = call(&client, entry, &[user_turn("hello")])
            .await
            .unwrap_err();
        assert!(
            matches!(error, ModelError::StreamInterrupted { events: 0 }),
            "{error:?}"
        );
        assert!(!client.uses_http());
        let listener = server.await.unwrap();
        let next = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
        assert!(next.is_err(), "{entry:?} opened another connection");
    }
}

#[tokio::test]
async fn a_call_dropped_mid_reply_sends_the_full_history_on_a_new_socket() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let mut old = accept_ws(&listener).await;
        let first = read_turn(&mut old).await;
        send_completed_turn(&mut old, "resp_1", &first).await;
        let second = read_turn(&mut old).await;
        assert_eq!(second.previous_response_id.as_deref(), Some("resp_1"));
        // Start the reply and leave it unfinished.
        for event in completed_turn("resp_2", &second).iter().take(2) {
            send_event(&mut old, event).await;
        }
        let mut fresh = accept_ws(&listener).await;
        let third = read_turn(&mut fresh).await;
        send_completed_turn(&mut fresh, "resp_3", &third).await;
        third
    });
    let client = codex("ws", &addr);
    let mut history = vec![user_turn("first")];
    let first = client
        .request(&history, &settings(), &params())
        .await
        .unwrap();
    history.push(ModelRequest::with_parts(vec![
        ModelRequestPart::ModelResponse(Box::new(first)),
    ]));
    history.push(user_turn("second"));
    let mut stream = client
        .request_stream(&history, &settings(), &params())
        .await
        .unwrap();
    stream.next().await.expect("partial reply").unwrap();
    drop(stream);
    call(&client, Entry::Shared, &history).await.unwrap();

    let third = server.await.unwrap();
    assert_eq!(third.previous_response_id, None);
    let ResponseInput::Items(items) = third.input else {
        panic!("expected items")
    };
    assert_eq!(items.len(), 3);
}

#[tokio::test]
async fn a_refused_reconnect_after_sending_does_not_post() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let server = tokio::spawn(async move {
        let mut ws = accept_ws(&listener).await;
        read_turn(&mut ws).await;
        let limit = serde_json::json!({
            "type": "error",
            "status_code": 429,
            "error": {"code": "websocket_connection_limit_reached", "message": "limit"}
        });
        ws.send(Message::Text(limit.to_string().into()))
            .await
            .unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        receive(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 503 Refused\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        listener
    });
    let client = codex("ws", &addr);
    let error = call(&client, Entry::Shared, &[user_turn("hello")])
        .await
        .unwrap_err();
    assert_eq!(status_of(error), TransportOrigin::Status(503));
    assert!(!client.uses_http());
    let listener = server.await.unwrap();
    let next = tokio::time::timeout(Duration::from_millis(100), listener.accept()).await;
    assert!(next.is_err(), "posted after the request was sent");
}
