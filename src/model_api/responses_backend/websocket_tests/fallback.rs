//! A handshake that fails for a reason other than authorization moves the process to HTTP.
use super::*;
use serdes_ai::models::model_http_client_builder;
use std::time::{Duration, Instant};

/// Read one POST and answer it with `events` as SSE.
fn post(listener: &loopback::Listener, events: &[Value]) -> Value {
    post_after(listener, Duration::ZERO, events)
}

fn post_after(listener: &loopback::Listener, delay: Duration, events: &[Value]) -> Value {
    let (mut stream, _) = listener.accept().unwrap();
    let request = super::super::tests::read_codex_request(&mut stream);
    assert!(request.starts_with(b"POST "), "expected the HTTP fallback");
    let start = super::super::tests::find_body_start(&request).unwrap();
    let body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    std::thread::sleep(delay);
    // The client may have given up before a late reply.
    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
    serde_json::from_slice(&request[start..]).unwrap()
}

/// Two tool rounds over HTTP, each replaying the whole history.
fn post_rounds(listener: &loopback::Listener) -> [Value; 3] {
    [
        post(listener, &calls("resp_1", &["call_1"], false)),
        post(listener, &calls("resp_2", &["call_2"], false)),
        post(listener, &answer("resp_3")),
    ]
}

fn assert_full_rounds(turns: &[Value; 3]) {
    assert_full(&turns[0], &[]);
    assert_full(&turns[1], &["call_1"]);
    assert_full(&turns[2], &["call_1", "call_2"]);
}

#[test]
fn a_missing_websocket_route_keeps_every_round_on_http() {
    // Each bucketed round binds a new attempt, which must see the earlier fallback.
    let solo: fn(String) -> Box<dyn ChatBackend> = |url| solo(codex(url));
    for backend in [solo, super::buckets::pooled] {
        let (listener, url) = listen();
        let server = loopback::spawn(listener, |listener| {
            refuse(&listener, 404, "");
            let turns = post_rounds(&listener);
            listener.expect_no_more_requests();
            turns
        });
        let session = Session::new();
        let run = session.run(backend(url)).unwrap();
        assert_eq!(run.summary, "all done");
        assert_eq!(run.retry_attempts, 0);
        assert_full_rounds(&server.join().unwrap());
        session.assert_logs_omit(&["fake-solo", "pair-solo", "fake-one", "pair-one"]);
    }
}

#[test]
fn a_refused_connect_keeps_every_round_on_http() {
    // Nothing listens at `url`. Only the HTTP client has a route past it, through the
    // proxy the fixture plays, which is bound first so it cannot take that port.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    let (closed, url) = listen();
    drop(closed);
    let proxy_url = format!("http://{}", proxy.local_addr().unwrap());
    let server = loopback::spawn(proxy, |listener| {
        listener.keep_framing.set(true);
        let turns = post_rounds(&listener);
        listener.expect_no_more_requests();
        turns
    });
    let http = model_http_client_builder()
        .proxy(reqwest::Proxy::http(proxy_url).unwrap())
        .build()
        .unwrap();
    let session = Session::new();
    let run = session
        .run(solo(codex(url).with_http_client(http)))
        .unwrap();
    assert_eq!(run.summary, "all done");
    assert_full_rounds(&server.join().unwrap());
    session.assert_logs_omit(&["fake-solo", "pair-solo"]);
}

#[test]
fn the_websocket_clock_also_bounds_the_fallback_post_of_that_call() {
    const LIMIT: Duration = Duration::from_secs(3);
    // Each delay is inside the limit, so the POST's own clock would let it through.
    const DELAY: Duration = Duration::from_secs(2);
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        std::thread::sleep(DELAY);
        refuse(&listener, 404, "");
        post_after(&listener, DELAY, &answer("resp_1"));
    });
    let backend = ResponsesBackend::new(
        codex(url),
        ModelSettings {
            timeout: Some(LIMIT),
            ..Default::default()
        },
    );
    let started = Instant::now();
    let error = super::super::tests::test_runtime()
        .block_on(backend.request(&[crate::adapter::user_request("hello")], &[]))
        .expect_err("the call outlives its limit");
    assert!(started.elapsed() < DELAY + DELAY, "{:?}", started.elapsed());
    let BackendError::Transport(failure) = error else {
        panic!("expected typed timeout: {error}");
    };
    assert_eq!(failure.origin, "timeout");
    server.join().unwrap();
}
