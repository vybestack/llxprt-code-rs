use serdes_ai::models::{
    history::{RecordFeed, RecordSource, SourceError},
    Model, ModelError,
};
use std::sync::Arc;

struct Damaged;
impl RecordFeed for Damaged {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        Err(SourceError("damaged extent".into()))
    }
}

#[test]
fn failed_feed_never_connects_or_falls_back() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let models: Vec<Box<dyn Model>> = vec![
        Box::new(
            serdes_ai::models::anthropic::AnthropicModel::new("fixture", "key").with_base_url(&url),
        ),
        Box::new(
            serdes_ai::models::openai::OpenAIResponsesModel::new("fixture", "key")
                .with_base_url(&url),
        ),
    ];
    for model in models {
        let err = rt
            .block_on(model.request_records(
                Arc::new(Damaged),
                &Default::default(),
                &Default::default(),
            ))
            .unwrap_err();
        assert!(matches!(err, ModelError::History(_)), "{err}");
    }
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

use llxprt_code_rs::request_source::{
    BatchKey, InvalidPortableHistory, PortableBatch, Projection, ReplayTarget,
};
use serde_json::json;
use serdes_ai::core::{
    messages::ToolCallArgs, ModelResponse, ModelResponsePart as Part, ToolCallPart, ToolReturnPart,
};

fn target(model: &str) -> ReplayTarget {
    ReplayTarget::new("openai", "chat", "default", model, "v1")
}

fn batch() -> PortableBatch {
    let response = ModelResponse::with_parts(vec![
        Part::text("東京"),
        Part::thinking("opaque-private"),
        Part::ToolCall(
            ToolCallPart::new("read", ToolCallArgs::String("not JSON".into()))
                .with_tool_call_id("a"),
        ),
        Part::text("🌧"),
        Part::ToolCall(
            ToolCallPart::new("find", ToolCallArgs::Json(json!("not JSON"))).with_tool_call_id("b"),
        ),
    ]);
    PortableBatch::capture::<InvalidPortableHistory>(&response, |_, _| Ok(())).unwrap()
}

fn key() -> BatchKey<'static> {
    BatchKey {
        journal: "j1",
        branch: "b2",
        turn: 7,
        batch: 3,
    }
}

#[test]
fn portable_round_trip_keeps_order_and_argument_kind() {
    let bytes = serde_json::to_vec(&batch()).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains("opaque-private"));
    let restored: PortableBatch = serde_json::from_slice(&bytes).unwrap();
    let mut pass = Projection::new(target("one"));
    let reply = pass
        .assistant::<InvalidPortableHistory>(key(), Some(&target("one")), restored, |index| {
            assert_eq!(index, 1);
            Ok(Part::thinking("opaque-private"))
        })
        .unwrap();
    assert_eq!(reply.parts[0], Part::text("東京"));
    assert_eq!(reply.parts[1], Part::thinking("opaque-private"));
    assert_eq!(reply.parts[3], Part::text("🌧"));
    let Part::ToolCall(first) = &reply.parts[2] else {
        panic!()
    };
    let Part::ToolCall(second) = &reply.parts[4] else {
        panic!()
    };
    assert_eq!(first.args, ToolCallArgs::String("not JSON".into()));
    assert_eq!(second.args, ToolCallArgs::Json(json!("not JSON")));
    assert_eq!(first.tool_call_id.as_deref(), Some("a"));
}

#[test]
fn switch_that_fits_keeps_journal_and_skips_private_bytes() {
    let codex = ReplayTarget::new("codex", "responses", "default", "one", "v1");
    for origin in [
        None,
        Some(codex),
        Some(target("two")),
        Some(ReplayTarget::new("openai", "chat", "other", "one", "v1")),
        Some(ReplayTarget::new("openai", "chat", "default", "one", "v2")),
    ] {
        let mut pass = Projection::new(target("one"));
        let reply = pass
            .assistant::<InvalidPortableHistory>(key(), origin.as_ref(), batch(), |_| {
                panic!("private read")
            })
            .unwrap();
        assert_eq!(reply.parts.len(), 4);
        assert_eq!(reply.parts[2], Part::text("🌧"));
    }
    assert!(Projection::new(target("one"))
        .assistant::<InvalidPortableHistory>(key(), Some(&target("one")), batch(), |_| Ok(
            Part::text("bad")
        ))
        .is_err());
}

fn result(name: &str, id: &str) -> ToolReturnPart {
    ToolReturnPart::error(name, "error").with_tool_call_id(id)
}

#[test]
fn target_ids_survive_reopen_and_retry() {
    let project = |model| {
        let mut pass = Projection::new(target(model));
        let reply = pass
            .assistant::<InvalidPortableHistory>(key(), Some(&target("one")), batch(), |_| panic!())
            .unwrap();
        let mut b = result("find", "b");
        let mut a = result("read", "a");
        pass.returned(&mut b).unwrap();
        pass.returned(&mut a).unwrap();
        pass.finish().unwrap();
        for (i, ret) in [(1, &a), (3, &b)] {
            let Part::ToolCall(call) = &reply.parts[i] else {
                panic!()
            };
            assert_eq!(call.tool_call_id, ret.tool_call_id);
            assert!(call.tool_call_id.as_ref().unwrap().starts_with("call_"));
        }
        assert_ne!(a.tool_call_id, b.tool_call_id);
        (a.tool_call_id, b.tool_call_id)
    };
    assert_eq!(project("two"), project("two"));
    assert_ne!(project("three"), project("two"));
}

#[test]
fn bad_pairs_fail_before_transport() {
    let new_pass = || {
        let mut pass = Projection::new(target("two"));
        pass.assistant::<InvalidPortableHistory>(key(), None, batch(), |_| panic!())
            .unwrap();
        pass
    };
    assert!(new_pass().finish().is_err());
    assert!(new_pass().returned(&mut result("find", "a")).is_err());
    assert!(new_pass().returned(&mut result("find", "c")).is_err());
    let mut duplicate = new_pass();
    duplicate.returned(&mut result("find", "b")).unwrap();
    assert!(duplicate.returned(&mut result("find", "b")).is_err());
    let mut collision = new_pass();
    collision.returned(&mut result("find", "b")).unwrap();
    collision.returned(&mut result("read", "a")).unwrap();
    assert!(collision
        .assistant::<InvalidPortableHistory>(key(), None, batch(), |_| panic!())
        .is_err());
}

struct LaterFailure {
    next: std::sync::atomic::AtomicUsize,
    output: usize,
    received: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
struct Pass {
    record: serdes_ai::core::ModelRequest,
    left: u8,
    fail: Option<std::sync::mpsc::Receiver<()>>,
}
impl RecordSource for Pass {
    fn advance(&mut self) -> Result<bool, SourceError> {
        if self.left == 0 {
            if let Some(received) = &self.fail {
                received
                    .recv_timeout(std::time::Duration::from_secs(10))
                    .unwrap();
                return Err(SourceError("producer fault".into()));
            }
            return Ok(false);
        }
        self.left -= 1;
        Ok(true)
    }
    fn current(&self) -> &serdes_ai::core::ModelRequest {
        &self.record
    }
}
impl RecordFeed for LaterFailure {
    fn open(&self) -> Result<Box<dyn RecordSource>, SourceError> {
        let pass = self.next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Box::new(Pass {
            record: llxprt_code_rs::adapter::user_request(&"界".repeat(32000)),
            left: 4,
            fail: if pass == self.output {
                self.received.lock().unwrap().take()
            } else {
                None
            },
        }))
    }
}

#[test]
fn producer_failure_is_not_a_short_body_or_a_retry() {
    use std::io::Read;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    for anthropic in [false, true] {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let model: Box<dyn Model> = if anthropic {
            Box::new(
                serdes_ai::models::anthropic::AnthropicModel::new("fixture", "key")
                    .with_base_url(url),
            )
        } else {
            Box::new(
                serdes_ai::models::openai::OpenAIResponsesModel::new("fixture", "key")
                    .with_base_url(url),
            )
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let peer = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(8)))
                .unwrap();
            let mut data = vec![0; 4096];
            socket.read_exact(&mut data).unwrap();
            tx.send(()).unwrap();
            if let Err(error) = socket.read_to_end(&mut data) {
                assert_eq!(error.kind(), std::io::ErrorKind::ConnectionReset);
            }
            assert!(!data.ends_with(b"\r\n0\r\n\r\n"));
        });
        let collector = serdes_ai::models::telemetry::Collector::default();
        let feed = Arc::new(LaterFailure {
            next: Default::default(),
            output: if anthropic { 2 } else { 1 },
            received: std::sync::Mutex::new(Some(rx)),
        });
        let err = rt
            .block_on(collector.scope(model.request_records(
                feed,
                &Default::default(),
                &Default::default(),
            )))
            .unwrap_err();
        assert!(matches!(err, ModelError::History(_)), "{err}");
        assert!(collector.snapshot().request.is_none());
        peer.join().unwrap();
    }
}

#[test]
fn reopening_the_same_batch_preserves_admission_hash() {
    let bytes = serde_json::to_vec(&batch()).unwrap();
    let reopen = || {
        let mut pass = Projection::new(target("two"));
        let reply = pass
            .assistant::<InvalidPortableHistory>(
                key(),
                None,
                serde_json::from_slice(&bytes).unwrap(),
                |_| panic!(),
            )
            .unwrap();
        let request = serdes_ai::core::ModelRequest::with_parts(vec![
            serdes_ai::core::ModelRequestPart::ModelResponse(Box::new(reply)),
        ]);
        llxprt_code_rs::context_gateway::request_hash("contract", &[request], 0).unwrap()
    };
    assert_eq!(reopen(), reopen());
}
