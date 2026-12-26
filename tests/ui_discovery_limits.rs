use llxprt_code_rs::connections::{ApiKind, AuthSource, Connection, Implementation};
use llxprt_code_rs::models_list::{self, ListError, MAX_MODELS_BYTES};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

fn conn(addr: std::net::SocketAddr) -> Connection {
    Connection {
        id: "loopback".into(),
        name: "loopback".into(),
        implementation: Implementation::OpenaiCompatible,
        api: ApiKind::Chat,
        endpoint: format!("http://{addr}/v1"),
        auth_source: AuthSource {
            kind: "none".into(),
            ref_: None,
        },
        revision: 1,
    }
}

fn request(stream: &mut TcpStream) {
    let mut bytes = Vec::new();
    let mut byte = [0];
    while !bytes.ends_with(b"\r\n\r\n") {
        stream.read_exact(&mut byte).unwrap();
        bytes.push(byte[0]);
    }
}

fn check(reply: Vec<u8>, expected: ListError) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let conn = conn(listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        stream.write_all(&reply).unwrap();
    });
    assert_eq!(
        models_list::list_models_for(&conn, 10).unwrap_err(),
        expected
    );
    worker.join().unwrap();
}

fn response(body: &[u8]) -> Vec<u8> {
    let mut reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    reply.extend_from_slice(body);
    reply
}

#[test]
fn chunked_oversize_is_reported_before_body_completion() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (finished, observed) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .unwrap();
        write!(stream, "{MAX_MODELS_BYTES:x}\r\n").unwrap();
        stream.write_all(&vec![b' '; MAX_MODELS_BYTES]).unwrap();
        stream.write_all(b"\r\n1\r\nx\r\n").unwrap();
        stream.flush().unwrap();
        // Withhold the terminating chunk until the client has rejected the body.
        observed.recv_timeout(Duration::from_secs(5))
    });
    let result = models_list::list_models_for(&conn(addr), 10);
    let sent = finished.send(());
    worker
        .join()
        .unwrap()
        .expect("the client waited for the response to end");
    sent.unwrap();
    assert_eq!(result.unwrap_err(), ListError::Oversized);
}

#[test]
fn exact_cap_is_accepted() {
    let mut body = br#"{"data":[{"id":"at-cap"}]}"#.to_vec();
    body.resize(MAX_MODELS_BYTES, b' ');
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let conn = conn(listener.local_addr().unwrap());
    let worker = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        request(&mut stream);
        stream.write_all(&response(&body)).unwrap();
    });
    assert_eq!(
        models_list::list_models_for(&conn, 10).unwrap().0[0].id,
        "at-cap"
    );
    worker.join().unwrap();
}

#[test]
fn advertised_oversize_malformed_failure_and_typed_status() {
    let advertised = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{",
        MAX_MODELS_BYTES + 1
    )
    .into_bytes();
    check(advertised, ListError::Oversized);
    check(response(b"not json"), ListError::Malformed);
    check(
        b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\nConnection: close\r\n\r\n{\"data\":".to_vec(),
        ListError::Malformed,
    );
    check(
        b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            .to_vec(),
        ListError::RateLimited,
    );
}
