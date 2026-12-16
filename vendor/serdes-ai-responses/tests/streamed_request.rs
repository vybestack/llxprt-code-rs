//! Every HTTP mode sends its body once, chunked, with no `Content-Length`, and publishes
//! the digest of exactly the bytes the peer received.
use serdes_ai_core::messages::ModelRequest;
use serdes_ai_core::ModelSettings;
use serdes_ai_models::history::SharedHistory;
use serdes_ai_models::model::{Model, ModelRequestParameters};
use serdes_ai_models::telemetry::{Collector, RequestDigest};
use serdes_ai_responses::client::OpenResponsesModel;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

fn read_line(stream: &mut TcpStream) -> String {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    while !line.ends_with(b"\r\n") {
        stream.read_exact(&mut byte).unwrap();
        line.push(byte[0]);
    }
    String::from_utf8(line).unwrap()
}

/// Returns the lower-cased headers and the dechunked body of one request.
fn read_chunked_request(stream: &mut TcpStream) -> (String, Vec<u8>) {
    let mut headers = String::new();
    loop {
        let line = read_line(stream);
        if line == "\r\n" {
            break;
        }
        headers.push_str(&line.to_ascii_lowercase());
    }
    let mut body = Vec::new();
    loop {
        let size = usize::from_str_radix(read_line(stream).trim(), 16).unwrap();
        if size == 0 {
            read_line(stream);
            return (headers, body);
        }
        assert!(size <= 32 * 1024, "chunk of {size} bytes");
        let mut chunk = vec![0; size];
        stream.read_exact(&mut chunk).unwrap();
        read_line(stream);
        body.extend_from_slice(&chunk);
    }
}

fn large_history() -> Vec<ModelRequest> {
    let mut history = Vec::new();
    for turn in 0..40 {
        let mut request = ModelRequest::new();
        request.add_user_prompt(format!("turn {turn} {}", "é".repeat(4_000)));
        history.push(request);
    }
    history
}

#[tokio::test]
async fn http_modes_stream_one_chunked_body_whose_digest_matches_the_wire() {
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::set_var("no_proxy", "127.0.0.1");
    for codex in [true, false] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let request = read_chunked_request(&mut stream);
            stream
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            request
        });
        let model =
            OpenResponsesModel::new("fixture", format!("http://127.0.0.1:{port}/responses"));
        let model = if codex { model.codex_http() } else { model };
        let history = SharedHistory::new(large_history());
        let collector = Collector::default();
        let result = collector
            .scope(model.request_shared(
                &history,
                &ModelSettings::default(),
                &ModelRequestParameters::default(),
            ))
            .await;
        assert!(result.is_err(), "the fixture rejects the request");
        let (headers, body) = server.join().unwrap();

        assert!(headers.contains("transfer-encoding: chunked"), "{headers}");
        assert!(!headers.contains("content-length"), "{headers}");
        assert!(body.len() > 100 * 1024, "body is larger than the queue");
        serde_json::from_slice::<serde_json::Value>(&body).unwrap();
        assert_eq!(
            collector.snapshot().request,
            Some(RequestDigest::of(&body)),
            "codex={codex}"
        );
        // The producer has released the history by the time the request returns.
        assert_eq!(history.into_vec().len(), 40);
    }
}
