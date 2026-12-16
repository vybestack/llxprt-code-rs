//! The production Codex client must report a redirect as a typed status error and never
//! follow it: the bearer token and request body belong to the configured endpoint only.
use serdes_ai_core::messages::ModelRequest;
use serdes_ai_core::ModelSettings;
use serdes_ai_models::error::TransportOrigin;
use serdes_ai_models::model::{Model, ModelRequestParameters};
use serdes_ai_models::ModelError;
use serdes_ai_responses::client::OpenResponsesModel;
use std::io::{Read, Write};
use std::net::TcpListener;

/// Read one request (fixed-length or chunked) so the peer never resets on unread bytes.
fn drain_request(socket: &mut std::net::TcpStream) {
    socket
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let mut request = Vec::new();
    loop {
        let mut buffer = [0; 4096];
        let n = socket.read(&mut buffer).unwrap();
        assert!(n > 0, "peer closed before the request completed");
        request.extend_from_slice(&buffer[..n]);
        let Some(start) = request.windows(4).position(|v| v == b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..start]).to_lowercase();
        let body = &request[start + 4..];
        let complete = match headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
        {
            Some(length) => body.len() >= length.parse::<usize>().unwrap(),
            None => body.ends_with(b"0\r\n\r\n"),
        };
        if complete {
            return;
        }
    }
}

#[tokio::test]
async fn codex_http_reports_307_and_308_without_following_them() {
    // The loopback fixture must not inherit an ambient proxy; this test binary builds
    // the production default client, so the exemption has to come from the environment.
    std::env::set_var("NO_PROXY", "127.0.0.1");
    std::env::set_var("no_proxy", "127.0.0.1");
    for status in [307u16, 308] {
        let target = TcpListener::bind("127.0.0.1:0").unwrap();
        target.set_nonblocking(true).unwrap();
        let target_url = format!("http://{}/stolen", target.local_addr().unwrap());
        let source = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = source.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = source.accept().unwrap();
            drain_request(&mut socket);
            write!(
                socket,
                "HTTP/1.1 {status} Redirect\r\nLocation: {target_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let model =
            OpenResponsesModel::new("fixture", format!("http://127.0.0.1:{port}/responses"))
                .codex_http()
                .bearer("secret-token");

        let error = model
            .request(
                &[ModelRequest::default()],
                &ModelSettings {
                    timeout: Some(std::time::Duration::from_secs(5)),
                    ..Default::default()
                },
                &ModelRequestParameters::default(),
            )
            .await
            .unwrap_err();

        let ModelError::Transport(detail) = error else {
            panic!("HTTP {status} must be a typed transport error: {error:?}");
        };
        assert!(matches!(detail.origin, TransportOrigin::Status(code) if code == status));
        server.join().unwrap();
        assert!(
            matches!(target.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock),
            "HTTP {status} redirect target received a request"
        );
    }
}
