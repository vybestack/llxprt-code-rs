use super::tests::{codex_turn_sse_payload, read_codex_request};
use super::*;
use crate::agent::{AgentError, CodingAgent};
use crate::model_api::credentials::{fake_keychain::FakeKeychain, SystemClock};
use crate::model_api::failover::Buckets;
use crate::session::{SessionId, SessionStore};
use std::io::Write;
use std::sync::Arc;

fn item(name: &str) -> serde_json::Value {
    serde_json::json!({
        "access_token": format!("fake-{name}"),
        "account_id": format!("pair-{name}"),
        "expiry": i64::MAX,
        "token_type": "Bearer"
    })
}

fn status(code: u16, body: &str) -> String {
    format!(
        "HTTP/1.1 {code} Rejected\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn sse_quota(partial: bool) -> String {
    let count = if partial { 5 } else { 2 };
    let mut prefix = codex_turn_sse_payload(0)
        .split_inclusive("\n\n")
        .take(count)
        .collect::<String>();
    prefix.push_str("data: {\"type\":\"error\",\"error\":{\"code\":\"usage_limit_reached\",\"message\":\"private\"}}\n\n");
    prefix
}

struct Fixture {
    source: Arc<FakeKeychain>,
    root: tempfile::TempDir,
    id: SessionId,
    url: String,
    server: crate::test_loopback::Server<Vec<&'static str>>,
}

impl Fixture {
    fn new(replies: Vec<String>) -> Self {
        Self::with_external_update(replies, false)
    }

    fn with_external_update(replies: Vec<String>, update_one: bool) -> Self {
        let owner = FakeKeychain::default();
        let source = Arc::new(owner.other_client());
        owner.write("one", &item("one"));
        owner.write("three", &item("three"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/responses", listener.local_addr().unwrap());
        let server = crate::test_loopback::spawn(listener, move |listener| {
            let mut seen = Vec::new();
            for payload in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let request = read_codex_request(&mut stream);
                let raw = std::str::from_utf8(&request).unwrap();
                let (headers, body) = raw.split_once("\r\n\r\n").unwrap();
                let headers = headers.to_ascii_lowercase();
                let name = ["one", "one-new", "two", "three"]
                    .into_iter()
                    .find(|name| {
                        headers
                            .lines()
                            .any(|l| l == format!("authorization: bearer fake-{name}"))
                            && headers
                                .lines()
                                .any(|l| l == format!("chatgpt-account-id: pair-{name}"))
                    })
                    .expect("expected paired fixture headers");
                assert_eq!(headers.matches("chatgpt-account-id:").count(), 1);
                assert!(!body.contains("fake-"));
                assert!(!body.contains("pair-"));
                if update_one && seen.is_empty() {
                    owner.write("one", &item("one-new"));
                }
                seen.push(name);
                stream.write_all(payload.as_bytes()).unwrap();
            }
            seen
        });
        Self {
            source,
            root: tempfile::tempdir().unwrap(),
            id: SessionId::fresh(),
            url,
            server,
        }
    }

    fn run(&self, missing: bool) -> Result<(), AgentError> {
        let store = SessionStore::load_at(&self.id, self.root.path()).unwrap();
        let reserved = store
            .start_request(None, None, "prompt", self.root.path())
            .unwrap();
        if !missing {
            self.source.other_client().write("two", &item("two"));
        }
        let buckets = Buckets::new(
            self.source.clone(),
            Arc::new(SystemClock),
            ["one", "two", "three"].map(String::from).to_vec(),
        );
        let model = OpenResponsesModel::new("loopback-codex", &self.url)
            .codex_http()
            .with_http_client(
                serdes_ai::models::model_http_client_builder()
                    .no_proxy()
                    .build()
                    .unwrap(),
            );
        let backend = ResponsesBackend::new(model, ModelSettings::default()).with_buckets(buckets);
        let agent = CodingAgent::with_backend(Box::new(backend), self.root.path().into(), false);
        let result = agent.run(&store, &reserved);
        self.source.assert_no_writes();
        result?;
        if missing {
            let report = store.log().unwrap().codex_bucket().unwrap();
            assert_eq!(report.failed.to_string(), "one: quota, two: missing");
        }
        Ok(())
    }
}

#[test]
fn quota_switches_are_fresh_sends_and_serving_bucket_survives_reopen() {
    let f = Fixture::new(vec![
        sse_quota(false),
        status(429, "insufficient_quota"),
        codex_turn_sse_payload(0),
        codex_turn_sse_payload(1),
    ]);
    f.run(false).unwrap();
    f.run(false).unwrap();
    assert_eq!(f.server.join().unwrap(), ["one", "two", "three", "three"]);
}

#[test]
fn missing_bucket_is_reported_without_a_send() {
    let f = Fixture::new(vec![status(402, ""), codex_turn_sse_payload(0)]);
    f.run(true).unwrap();
    assert_eq!(f.server.join().unwrap(), ["one", "three"]);
}

#[test]
fn exhausted_is_typed_and_never_contains_provider_prose() {
    let f = Fixture::with_external_update(
        vec![
            status(401, "private"),
            status(403, "private"),
            sse_quota(false),
        ],
        true,
    );
    let error = f.run(true).unwrap_err();
    assert_eq!(error.envelope_code, Some("model-buckets-exhausted"));
    assert!(error
        .message
        .contains("one: auth, two: missing, three: quota"));
    assert!(!error.message.contains("private"));
    assert!(!error.message.contains("fake-"));
    assert!(!error.message.contains("pair-"));
    assert_eq!(f.source.reads(), ["one", "one", "two", "three"]);
    assert_eq!(f.server.join().unwrap(), ["one", "one-new", "three"]);
}

#[test]
fn throttle_retries_once_before_switching() {
    let f = Fixture::new(vec![
        status(429, "slow"),
        status(429, "slow"),
        codex_turn_sse_payload(0),
    ]);
    f.run(false).unwrap();
    assert_eq!(f.server.join().unwrap(), ["one", "one", "two"]);
}

#[test]
fn partial_output_is_never_replayed_on_quota() {
    let f = Fixture::new(vec![sse_quota(true), codex_turn_sse_payload(0)]);
    assert!(f.run(false).is_err());
    assert_eq!(f.server.join().unwrap(), ["one"]);
}

#[test]
fn response_failed_quota_reissues_the_same_intent_with_new_permits() {
    use serdes_ai_responses::types::{ResponseObject, ResponseStatus, StreamEvent};
    let request =
        serde_json::from_value(serde_json::json!({"model":"fixture","input":[]})).unwrap();
    let mut response = ResponseObject::in_progress("r", 1, "fixture", &request);
    response.status = ResponseStatus::Failed;
    response.error = Some(
        serde_json::from_value(
            serde_json::json!({"code":"insufficient_quota","message":"private"}),
        )
        .unwrap(),
    );
    let event = serde_json::to_string(&StreamEvent::ResponseFailed {
        sequence_number: 1,
        response,
    })
    .unwrap();
    let f = Fixture::new(vec![format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n"),status(429,"usage_limit_reached"),codex_turn_sse_payload(0)]);
    f.run(false).unwrap();
    assert_eq!(f.server.join().unwrap(), ["one", "two", "three"]);
    let store = SessionStore::load_at(&f.id, f.root.path()).unwrap();
    let attempts = store.log().unwrap().inspect().unwrap();
    assert_eq!(attempts.len(), 3);
    for pair in attempts.windows(2) {
        let a = &pair[0].intent;
        let b = &pair[1].intent;
        assert_ne!(a.identity, b.identity);
        assert_eq!(a.request_hash, b.request_hash);
        assert_eq!(a.prefix, b.prefix);
        assert_eq!(b.retry, a.retry + 1);
    }
}

#[test]
fn rebound_credentials_are_checked_before_admitting_output() {
    let echo = codex_turn_sse_payload(0).replace("codex turn one", "pair-two");
    let f = Fixture::new(vec![status(402, ""), echo]);
    let error = f.run(false).unwrap_err();
    assert!(error.message.contains("configured secret"));
    assert!(!error.message.contains("pair-two"));
    assert_eq!(f.server.join().unwrap(), ["one", "two"]);
}

#[test]
fn unchanged_native_item_advances_after_one_reread() {
    for code in [401, 403] {
        let f = Fixture::new(vec![status(code, ""), codex_turn_sse_payload(0)]);
        f.run(false).unwrap();
        assert_eq!(f.source.reads(), ["one", "one", "two"]);
        assert_eq!(f.server.join().unwrap(), ["one", "two"]);
        let store = SessionStore::load_at(&f.id, f.root.path()).unwrap();
        let report = store.log().unwrap().codex_bucket().unwrap();
        assert_eq!(report.name, "two");
        assert_eq!(report.failed.to_string(), "one: auth");
    }
}

#[test]
fn external_update_retries_the_same_bucket_with_the_new_pair() {
    let f = Fixture::with_external_update(vec![status(401, ""), codex_turn_sse_payload(0)], true);
    f.run(false).unwrap();
    assert_eq!(f.source.reads(), ["one", "one"]);
    assert_eq!(f.server.join().unwrap(), ["one", "one-new"]);
}

#[test]
fn partial_transport_loss_is_terminal_for_a_pool() {
    let prefix = codex_turn_sse_payload(0)
        .split_inclusive("\n\n")
        .take(5)
        .collect();
    let f = Fixture::new(vec![prefix, codex_turn_sse_payload(0)]);
    let error = f.run(false).unwrap_err();
    assert!(error.message.contains("not replayed"));
    assert_eq!(f.server.join().unwrap(), ["one"]);
}
