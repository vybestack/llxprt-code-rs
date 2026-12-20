//! The Chat body written from a record feed is the buffered body, byte for byte, and a
//! record that cannot be read stops the body without releasing anything derived from it.
use super::*;
use crate::history::{RecordFeed, RecordSource, SourceError};
use serdes_ai_core::messages::{ToolCallArgs, ToolCallPart};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Set by the peer once it has read the head and one body chunk.
#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    signal: Condvar,
}

impl Gate {
    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.signal.notify_all();
    }

    fn wait(&self) {
        let (open, timeout) = self
            .signal
            .wait_timeout_while(self.open.lock().unwrap(), Duration::from_secs(30), |open| {
                !*open
            })
            .unwrap();
        assert!(
            *open && !timeout.timed_out(),
            "peer never read the first chunk"
        );
    }
}

struct VecSource {
    requests: Vec<ModelRequest>,
    next: usize,
    fail_at: Option<usize>,
    failed: bool,
    gate: Option<Arc<Gate>>,
}

impl RecordSource for VecSource {
    fn advance(&mut self) -> Result<bool, SourceError> {
        if self.failed || self.fail_at == Some(self.next) {
            // Fail only after the peer holds earlier bytes, so a reset on close cannot
            // race the peer's first reads.
            if let Some(gate) = self.gate.take() {
                gate.wait();
            }
            self.failed = true;
            return Err(SourceError(format!("record {} is damaged", self.next)));
        }
        if self.next >= self.requests.len() {
            return Ok(false);
        }
        self.next += 1;
        Ok(true)
    }

    fn current(&self) -> &ModelRequest {
        &self.requests[self.next - 1]
    }
}

struct VecFeed {
    requests: Vec<ModelRequest>,
    fail_at: Option<usize>,
    refuse: bool,
    gate: Option<Arc<Gate>>,
}

impl RecordFeed for VecFeed {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        if self.refuse {
            return Err(SourceError("the prefix is not readable".into()));
        }
        Ok(Box::new(VecSource {
            requests: self.requests.clone(),
            next: 0,
            fail_at: self.fail_at,
            failed: false,
            gate: self.gate.clone(),
        }))
    }
}

fn history(records: usize) -> Vec<ModelRequest> {
    let mut requests = Vec::new();
    let mut system = ModelRequest::new();
    system.add_system_prompt("be exact");
    requests.push(system);
    for index in 0..records {
        let mut user = ModelRequest::new();
        user.add_user_prompt(format!("question {index} é {}", "x".repeat(900)));
        requests.push(user);
        let mut reply = ModelResponse::new();
        reply.parts.push(ModelResponsePart::ToolCall(
            ToolCallPart::new(
                "read_file",
                ToolCallArgs::json(serde_json::json!({"n": index})),
            )
            .with_tool_call_id(format!("call-{index}")),
        ));
        let mut asked = ModelRequest::new();
        asked
            .parts
            .push(ModelRequestPart::ModelResponse(Box::new(reply)));
        requests.push(asked);
        let mut answered = ModelRequest::new();
        answered.parts.push(ModelRequestPart::ToolReturn(
            ToolReturnPart::success("read_file", format!("result {index}"))
                .with_tool_call_id(format!("call-{index}")),
        ));
        requests.push(answered);
    }
    requests
}

struct Peer {
    body: Vec<u8>,
    terminated: bool,
}

/// Reads one chunked request; reports whether the zero chunk arrived.
fn serve(
    listener: TcpListener,
    reply: bool,
    gate: Option<Arc<Gate>>,
) -> std::thread::JoinHandle<Peer> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            if line == "\r\n" {
                break;
            }
        }
        let mut body = Vec::new();
        let mut terminated = false;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
            let Ok(size) = usize::from_str_radix(line.trim(), 16) else {
                break;
            };
            if size == 0 {
                terminated = true;
                break;
            }
            let mut chunk = vec![0; size];
            if reader.read_exact(&mut chunk).is_err() {
                break;
            }
            body.extend_from_slice(&chunk);
            if let Some(gate) = &gate {
                gate.open();
            }
            let mut crlf = [0u8; 2];
            if reader.read_exact(&mut crlf).is_err() {
                break;
            }
        }
        if reply && terminated {
            let json = br#"{"id":"r","object":"chat.completion","created":0,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                json.len()
            )
            .unwrap();
            stream.write_all(json).unwrap();
        }
        Peer { body, terminated }
    })
}

fn model(address: std::net::SocketAddr) -> OpenAIChatModel {
    OpenAIChatModel::new("m", "key").with_base_url(format!("http://{address}/v1"))
}

#[tokio::test]
async fn the_streamed_body_is_the_buffered_body_byte_for_byte() {
    let requests = history(120);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let model = model(listener.local_addr().unwrap());
    let settings = ModelSettings::default();
    let params = ModelRequestParameters::default();
    let expected =
        serde_json::to_vec(&model.build_request(&requests, &settings, &params, false)).unwrap();
    assert!(expected.len() > 4 * crate::upload::CHUNK_BYTES);
    let peer = serve(listener, true, None);
    let feed = Arc::new(VecFeed {
        requests,
        fail_at: None,
        refuse: false,
        gate: None,
    });
    let reply = model
        .request_records(feed, &settings, &params)
        .await
        .unwrap();
    assert_eq!(reply.parts.len(), 1);
    let peer = peer.join().unwrap();
    assert!(peer.terminated);
    assert_eq!(peer.body, expected);
}

#[tokio::test]
async fn an_unreadable_record_ends_the_body_unfinished_and_nothing_after_it_is_sent() {
    let requests = history(120);
    let damaged = 200;
    // Record 200 is the assistant turn that calls `call-66`; everything it and the records
    // after it carry is absent from what the peer saw.
    let markers = ["call-66", "question 67", "result 66"];
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let model = model(listener.local_addr().unwrap());
    let settings = ModelSettings::default();
    let params = ModelRequestParameters::default();
    let expected =
        serde_json::to_vec(&model.build_request(&requests, &settings, &params, false)).unwrap();
    let gate = Arc::new(Gate::default());
    let peer = serve(listener, true, Some(Arc::clone(&gate)));
    let feed = Arc::new(VecFeed {
        requests,
        fail_at: Some(damaged),
        refuse: false,
        gate: Some(gate),
    });
    let error = model
        .request_records(feed, &settings, &params)
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ModelError::History(message) if message.contains("damaged")),
        "{error:?}"
    );
    let peer = peer.join().unwrap();
    assert!(!peer.terminated, "the terminating chunk was released");
    assert!(peer.body.len() < expected.len());
    assert!(
        expected.starts_with(&peer.body),
        "sent bytes are a verified prefix"
    );
    let seen = String::from_utf8_lossy(&peer.body);
    for marker in markers {
        assert!(!seen.contains(marker), "{marker} was sent");
    }
    assert!(
        !peer.body.is_empty(),
        "verified earlier bytes were already on the wire"
    );
}

#[tokio::test]
async fn a_feed_that_cannot_open_sends_nothing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let model = model(listener.local_addr().unwrap());
    let feed = Arc::new(VecFeed {
        requests: history(2),
        fail_at: None,
        refuse: true,
        gate: None,
    });
    let error = model
        .request_records(
            feed,
            &ModelSettings::default(),
            &ModelRequestParameters::default(),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, ModelError::History(_)), "{error:?}");
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
