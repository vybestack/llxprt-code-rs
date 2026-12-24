//! The Codex WebSocket transport through the production agent loop and a loopback server.
use super::*;
use crate::agent::{AgentError, CodingAgent, CompletedRun};
use crate::session::log_file::{LogFile, RecordKind};
use crate::session::{SessionId, SessionStore};
use crate::test_loopback as loopback;
use serde_json::{json, Value};
use std::io::Write;
use std::net::TcpListener;
use tungstenite::handshake::server::{Callback, ErrorResponse, Request, Response};
use tungstenite::http::HeaderMap;
use tungstenite::{Message, WebSocket};

mod buckets;
mod fallback;

type Socket = WebSocket<loopback::Connection>;

/// Answers one upgrade and keeps its handshake headers.
struct Upgrade<'a> {
    headers: &'a mut HeaderMap,
    refusal: Option<ErrorResponse>,
}

impl Callback for Upgrade<'_> {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        *self.headers = request.headers().clone();
        self.refusal.map_or(Ok(response), Err)
    }
}

/// Accept one upgrade and return its handshake headers.
fn upgrade(listener: &loopback::Listener) -> (Socket, HeaderMap) {
    listener.keep_framing.set(true);
    let (stream, _) = listener.accept().unwrap();
    let mut headers = HeaderMap::new();
    let answer = Upgrade {
        headers: &mut headers,
        refusal: None,
    };
    let socket = tungstenite::accept_hdr(stream, answer).unwrap();
    (socket, headers)
}

/// Refuse one upgrade and return its handshake headers.
fn refuse(listener: &loopback::Listener, status: u16, body: &str) -> HeaderMap {
    listener.keep_framing.set(true);
    let (stream, _) = listener.accept().unwrap();
    let mut headers = HeaderMap::new();
    let mut refusal = ErrorResponse::new(Some(body.to_owned()));
    *refusal.status_mut() = status.try_into().unwrap();
    let answer = Upgrade {
        headers: &mut headers,
        refusal: Some(refusal),
    };
    tungstenite::accept_hdr(stream, answer).expect_err("refused upgrade");
    headers
}

fn read_turn(socket: &mut Socket) -> Value {
    loop {
        if let Message::Text(text) = socket.read().expect("client turn") {
            let turn: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(turn["type"], "response.create");
            return turn;
        }
    }
}

fn send(socket: &mut Socket, events: &[Value]) {
    for event in events {
        socket.send(Message::text(event.to_string())).unwrap();
    }
}

/// The client gave the socket up without writing to it again.
fn assert_abandoned(mut socket: Socket) {
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => panic!("sent on an abandoned socket: {text}"),
            Ok(_) => {}
            Err(_) => return,
        }
    }
}

fn completed(id: &str) -> Value {
    json!({"type":"response.completed","sequence_number":9,"response":{
        "id":id,"object":"response","created_at":1,"model":"fixture",
        "status":"completed","output":[]
    }})
}

fn call_item(index: u64, call: &str, name: &str, arguments: &str) -> [Value; 3] {
    let item = |arguments: &str, status: &str| {
        json!({"type":"function_call","id":format!("item_{call}"),"call_id":call,
            "name":name,"arguments":arguments,"status":status})
    };
    [
        json!({"type":"response.output_item.added","sequence_number":0,"output_index":index,
            "item":item("", "in_progress")}),
        json!({"type":"response.function_call_arguments.done","sequence_number":1,
            "output_index":index,"item_id":format!("item_{call}"),"arguments":arguments}),
        json!({"type":"response.output_item.done","sequence_number":2,"output_index":index,
            "item":item(arguments, "completed")}),
    ]
}

/// A reply of harmless tool calls. Without reasoning the host saves no response id.
fn calls(id: &str, call_ids: &[&str], reasoning: bool) -> Vec<Value> {
    let mut events = Vec::new();
    if reasoning {
        let item = json!({"type":"reasoning","id":format!("reason_{id}"),"summary":[]});
        events.extend([
            json!({"type":"response.output_item.added","sequence_number":0,"output_index":0,
                "item":item}),
            json!({"type":"response.reasoning_summary_text.delta","sequence_number":1,
                "item_id":format!("reason_{id}"),"output_index":0,"summary_index":0,
                "delta":"thought"}),
            json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,
                "item":item}),
        ]);
    }
    for (index, call) in (u64::from(reasoning)..).zip(call_ids) {
        events.extend(call_item(index, call, "list_directory", r#"{"path":"."}"#));
    }
    events.push(completed(id));
    events
}

fn message_start(text: &str) -> [Value; 2] {
    [
        json!({"type":"response.output_item.added","sequence_number":0,"output_index":0,
            "item":{"type":"message","id":"msg","role":"assistant","status":"in_progress",
                "content":[]}}),
        json!({"type":"response.output_text.delta","sequence_number":1,"item_id":"msg",
            "output_index":0,"content_index":0,"delta":text}),
    ]
}

fn answer(id: &str) -> Vec<Value> {
    let mut events = message_start("all done").to_vec();
    events.extend([
        json!({"type":"response.output_item.done","sequence_number":2,"output_index":0,
            "item":{"type":"message","id":"msg","role":"assistant","status":"completed",
                "content":[]}}),
        completed(id),
    ]);
    events
}

/// Text and a tool call that never completes.
fn partial() -> Vec<Value> {
    let mut events = message_start("partial-secret text").to_vec();
    events.extend([
        json!({"type":"response.output_item.added","sequence_number":2,"output_index":1,
            "item":{"type":"function_call","id":"item","call_id":"call","name":"write_file",
                "arguments":"","status":"in_progress"}}),
        json!({"type":"response.function_call_arguments.delta","sequence_number":3,
            "output_index":1,"item_id":"item",
            "delta":r#"{"path":"must-not-exist","content":"partial-secret"}"#}),
    ]);
    events
}

fn input(turn: &Value) -> &[Value] {
    turn["input"].as_array().unwrap()
}

/// The turn continues `previous` and carries only the results of `call_ids`.
fn assert_chained(turn: &Value, previous: &str, call_ids: &[&str]) {
    assert_eq!(turn["previous_response_id"], previous, "{turn}");
    let kinds: Vec<_> = input(turn).iter().map(|item| &item["type"]).collect();
    assert_eq!(kinds, vec!["function_call_output"; call_ids.len()]);
    let answered: Vec<_> = input(turn).iter().map(|item| &item["call_id"]).collect();
    assert_eq!(answered, call_ids);
}

/// The turn starts a chain over: the prompt and every earlier call with its result.
fn assert_full(turn: &Value, call_ids: &[&str]) {
    assert_eq!(turn.get("previous_response_id"), None, "{turn}");
    assert!(turn.to_string().contains("Inspect then summarize."));
    for kind in ["function_call", "function_call_output"] {
        let sent: Vec<_> = input(turn)
            .iter()
            .filter(|item| item["type"] == kind)
            .map(|item| &item["call_id"])
            .collect();
        assert_eq!(sent, call_ids, "{kind}: {turn}");
    }
}

/// The wrappers the registry puts around the production Codex backend.
fn production(backend: ResponsesBackend) -> Box<dyn ChatBackend> {
    let profile = serde_json::from_str(include_str!(
        "../../../tests/fixtures/task-profile/astramedium.json"
    ))
    .unwrap();
    let profile = crate::profile::parse_profile_value(&profile, "astramedium").unwrap();
    Box::new(crate::model_api::cache_observation::ObservedBackend::new(
        Box::new(crate::model_api::reasoning::BoundBackend::new(
            Box::new(backend),
            &profile,
        )),
        crate::model_api::cache_observation::InputAccounting::Inclusive,
    ))
}

fn codex(url: String) -> OpenResponsesModel {
    OpenResponsesModel::new("fixture", url)
        .codex()
        .with_http_client(
            serdes_ai::models::model_http_client_builder()
                .no_proxy()
                .build()
                .unwrap(),
        )
}

/// A backend with one fixed credential, as a profile without buckets gets.
fn solo(model: OpenResponsesModel) -> Box<dyn ChatBackend> {
    let model = model
        .bearer("fake-solo")
        .header("chatgpt-account-id", "pair-solo");
    production(
        ResponsesBackend::new(model, ModelSettings::default())
            .with_secrets(vec!["fake-solo".into(), "pair-solo".into()]),
    )
}

fn listen() -> (TcpListener, String) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("ws://{}/responses", listener.local_addr().unwrap());
    (listener, url)
}

struct Session {
    workspace: tempfile::TempDir,
    logs: tempfile::TempDir,
    id: SessionId,
}

impl Session {
    fn new() -> Self {
        Self {
            workspace: tempfile::tempdir().unwrap(),
            logs: tempfile::tempdir().unwrap(),
            id: SessionId::fresh(),
        }
    }

    fn run(&self, backend: Box<dyn ChatBackend>) -> Result<CompletedRun, AgentError> {
        let store = SessionStore::load_at(&self.id, self.logs.path()).unwrap();
        let reserved = store
            .start_request(None, None, "Inspect then summarize.", self.workspace.path())
            .unwrap();
        CodingAgent::with_backend(backend, self.workspace.path().into(), false)
            .run(&store, &reserved)
    }

    fn store(&self) -> SessionStore {
        SessionStore::load_at(&self.id, self.logs.path()).unwrap()
    }

    fn stream_retries(&self) -> Vec<Value> {
        let state = SessionStore::read_transcript_at(&self.id, self.logs.path()).unwrap();
        let retries = serde_json::to_value(&state.branches[0].stream_retries).unwrap();
        retries.as_array().unwrap().clone()
    }

    /// No record of the session log, which is encrypted on disk, holds any of `secrets`.
    fn assert_logs_omit(&self, secrets: &[&str]) {
        let root = self.logs.path().join("code-rs-sessions");
        let log = LogFile::open_latest_read_only(&root, &self.id.id).unwrap();
        let scan = log.scan_back_to(RecordKind::Seed).unwrap();
        let bytes: Vec<u8> = scan
            .found
            .into_iter()
            .chain(scan.suffix)
            .flat_map(|record| record.body)
            .collect();
        let records = String::from_utf8_lossy(&bytes);
        assert!(records.contains("Inspect then summarize."), "log not read");
        for secret in secrets {
            assert!(
                !records.contains(secret),
                "{secret} reached the session log"
            );
        }
    }
}

#[test]
fn tool_rounds_share_one_socket_and_send_only_new_items() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let (mut socket, headers) = upgrade(&listener);
        let replies = [
            calls("resp_1", &["call_1"], false),
            calls("resp_2", &["call_2"], true),
            calls("resp_3", &["call_3", "call_4"], false),
            answer("resp_4"),
        ];
        let turns = replies.map(|reply| {
            let turn = read_turn(&mut socket);
            send(&mut socket, &reply);
            turn
        });
        listener.expect_no_more_requests();
        (headers, turns)
    });
    let session = Session::new();
    let run = session.run(solo(codex(url))).unwrap();
    assert_eq!(run.summary, "all done");
    assert_eq!(run.retry_attempts, 0);
    let (headers, turns) = server.join().unwrap();
    assert_eq!(headers["authorization"], "Bearer fake-solo");
    assert_eq!(headers["chatgpt-account-id"], "pair-solo");
    for turn in &turns {
        assert_eq!(turn["store"], false);
        assert_eq!(turn.get("max_output_tokens"), None);
    }
    assert_eq!(turns[0].get("previous_response_id"), None);
    assert!(turns[0].to_string().contains("Inspect then summarize."));
    assert_chained(&turns[1], "resp_1", &["call_1"]);
    assert_chained(&turns[2], "resp_2", &["call_2"]);
    assert_chained(&turns[3], "resp_3", &["call_3", "call_4"]);
    session.assert_logs_omit(&["fake-solo", "pair-solo"]);
}

#[test]
fn a_socket_lost_before_output_is_retried_once_with_the_full_history() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let (mut socket, _) = upgrade(&listener);
        read_turn(&mut socket);
        send(&mut socket, &calls("resp_1", &["call_1"], false));
        let lost = read_turn(&mut socket);
        drop(socket);
        let (mut socket, _) = upgrade(&listener);
        let resent = read_turn(&mut socket);
        send(&mut socket, &answer("resp_2"));
        listener.expect_no_more_requests();
        (lost, resent)
    });
    let session = Session::new();
    let run = session.run(solo(codex(url))).unwrap();
    assert_eq!(run.summary, "all done");
    assert_eq!(run.retry_attempts, 1);
    let (lost, resent) = server.join().unwrap();
    assert_chained(&lost, "resp_1", &["call_1"]);
    assert_full(&resent, &["call_1"]);
    let retries = session.stream_retries();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0]["retry"], 1);
    assert_eq!(retries[0]["events"], 0);
    session.assert_logs_omit(&["fake-solo", "pair-solo"]);
}

/// Matches `interrupted_tool_reply_is_discarded_and_identical_request_recovers` over SSE.
#[test]
fn a_partial_reply_is_discarded_and_the_identical_request_recovers() {
    let (listener, url) = listen();
    let server = loopback::spawn(listener, |listener| {
        let (mut socket, _) = upgrade(&listener);
        let first = read_turn(&mut socket);
        send(&mut socket, &partial());
        drop(socket);
        let (mut socket, _) = upgrade(&listener);
        let second = read_turn(&mut socket);
        send(&mut socket, &answer("resp_1"));
        listener.expect_no_more_requests();
        [first, second]
    });
    let session = Session::new();
    let run = session.run(solo(codex(url))).unwrap();
    assert_eq!(run.summary, "all done");
    let [first, second] = server.join().unwrap();
    assert_eq!(first, second);
    assert!(!session.workspace.path().join("must-not-exist").exists());
    let retries = session.stream_retries();
    assert_eq!(retries.len(), 1);
    assert_eq!(retries[0]["delay_ms"], 250);
    assert!(retries[0]["events"].as_u64().unwrap() > 0);
    session.assert_logs_omit(&["partial-secret", "fake-solo", "pair-solo"]);
}
