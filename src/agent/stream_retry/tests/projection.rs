use super::*;
use crate::adapter::{
    assistant_request, openai_chat_model, system_request, tool_return_request, user_request,
};
use serdes_ai::core::{ModelRequest, ModelRequestPart};
use serdes_ai::models::history::SharedHistory;
use serdes_ai::models::Model as _;
use std::io::{BufRead, Write};
use std::{rc::Rc, time::Duration};

type Seen = Rc<RefCell<Vec<(usize, usize, Vec<u8>)>>>;

struct Wire {
    seen: Seen,
    first: First,
    interrupted: Cell<bool>,
}

#[derive(Clone, Copy)]
enum First {
    Success,
    Interrupted,
    Bound,
    Pending,
}

impl ChatBackend for Wire {
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        crate::context_gateway::ProviderClass::StatelessAttested
    }
    fn stream_interruption(&self) -> Option<usize> {
        self.interrupted.get().then_some(4)
    }

    fn request<'a>(
        &'a self,
        requests: &'a [ModelRequest],
        tools: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.request_shared(&SharedHistory::copied_from(requests), tools)
                .await
        })
    }

    fn request_shared<'a>(
        &'a self,
        history: &'a SharedHistory,
        _: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            let first = self.seen.borrow().is_empty();
            let body = capture_body(history);
            self.seen
                .borrow_mut()
                .push((history.as_ptr() as usize, prompt_ptr(history), body));
            if first && matches!(self.first, First::Pending) {
                return std::future::pending().await;
            }
            self.interrupted
                .set(first && matches!(self.first, First::Interrupted));
            if first && matches!(self.first, First::Bound) {
                Err(crate::adapter::BackendError::RequestBound { limit: 9000 })
            } else if self.interrupted.get() {
                Err("interrupted".into())
            } else {
                Ok(reply(vec![]))
            }
        })
    }
}

/// The exact request bytes the Chat provider streams for `history`, read by a loopback peer.
/// The send runs on its own runtime so a paused host clock cannot expire its timeout.
fn capture_body(history: &SharedHistory) -> Vec<u8> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    std::thread::scope(|scope| {
        let server = scope.spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
            }
            let body = crate::test_loopback::dechunk_body(&mut reader).unwrap();
            let reply = r#"{"id":"x","object":"chat.completion","created":1,"model":"fixture","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
            write!(
                reader.get_mut(),
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
            body
        });
        let client = scope.spawn(|| {
            let model = openai_chat_model("fixture", "fixture-key", &base, Duration::from_secs(5));
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(model.request_shared(history, &Default::default(), &Default::default()))
                .unwrap();
        });
        client.join().unwrap();
        server.join().unwrap()
    })
}

fn prompt_ptr(requests: &[ModelRequest]) -> usize {
    let ModelRequestPart::UserPrompt(prompt) = &requests[1].parts[0] else {
        panic!("expected prompt")
    };
    prompt.content.as_text().unwrap().as_ptr() as usize
}

fn setup(name: &str) -> (tempfile::TempDir, SessionStore, ReservedRequest) {
    let root = tempfile::tempdir().unwrap();
    let store = SessionStore::load_at(&SessionId::parse(name).unwrap(), root.path()).unwrap();
    store.log().unwrap().system_message = Some(system_request("fixture instructions"));
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    (root, store, reserved)
}

fn requests(evidence: &str) -> Vec<ModelRequest> {
    let timestamp = "2025-01-01T00:00:00Z".parse().unwrap();
    let mut requests = vec![
        system_request("fixture instructions"),
        user_request("P"),
        assistant_request(&reply(vec![ToolCall {
            id: "read".into(),
            name: "read_file".into(),
            args_json: r#"{"path":"example"}"#.into(),
        }])),
        tool_return_request("read_file", "read", true, evidence),
    ];
    for part in requests.iter_mut().flat_map(|r| &mut r.parts) {
        match part {
            ModelRequestPart::SystemPrompt(p) => p.timestamp = timestamp,
            ModelRequestPart::UserPrompt(p) => p.timestamp = timestamp,
            ModelRequestPart::ModelResponse(p) => p.timestamp = timestamp,
            ModelRequestPart::ToolReturn(p) => p.timestamp = timestamp,
            _ => unreachable!(),
        }
    }
    requests
}

#[test]
fn base_wire_prefix_and_intents_survive_retry() {
    let (root, store, reserved) = setup("projection-fixture");
    let seen = Seen::default();
    let agent = CodingAgent::with_backend(
        Box::new(Wire {
            seen: seen.clone(),
            first: First::Interrupted,
            interrupted: Cell::new(false),
        }),
        root.path().into(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let rt = turn.runtime.as_ref().unwrap();
    rt.block_on(async { tokio::time::pause() });
    let _entered = rt.enter();
    let evidence = "raw \"evidence\"\n\t\0";
    let mut requests = requests(evidence);
    record_durable_read(&turn, &store, &reserved, evidence.into());
    let raw = serde_json::to_vec(&requests).unwrap();
    assert!(
        crate::agent::history::through_history(&mut requests, |h| turn.retry_stream(
            h,
            &[],
            (&store, &reserved, 2)
        ))
        .is_ok()
    );
    assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
    let mut records = store.log().unwrap().inspect().unwrap();
    assert_eq!(records.len(), 3);
    assert_eq!(records.remove(0).executions, ["read"]);
    assert_eq!(records[0].status, crate::context_gateway::Status::Rejected);
    assert_eq!(records[1].status, crate::context_gateway::Status::Admitted);
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].2, seen[1].2);

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/stream-retry.json")).unwrap();
    assert_eq!(
        seen[1].2,
        fixture["second_body"].as_str().unwrap().as_bytes()
    );
    assert_eq!(raw, fixture["prefix"].as_str().unwrap().as_bytes());
    for (record, intent) in records.iter().zip(fixture["intents"].as_array().unwrap()) {
        assert_eq!(record.intent.request_hash, intent.as_str().unwrap());
    }
}

/// One recorded `read_file` round, with its call and result added to `history`.
fn read_round(name: &str, history: &mut Vec<ModelRequest>) -> RoundRecord {
    let call = ToolCall {
        id: name.into(),
        name: "read_file".into(),
        args_json: format!(r#"{{"path":"{name}.txt"}}"#),
    };
    let evidence = format!("{name} evidence\n").repeat(100);
    history.push(assistant_request(&reply(vec![call.clone()])));
    history.push(tool_return_request("read_file", name, true, &evidence));
    RoundRecord {
        assistant: "healthy".into(),
        thinking: String::new(),
        continuation: None,
        calls: vec![crate::session::ToolCallRecord {
            id: call.id,
            name: call.name,
            args: call.args_json,
            ok: true,
            refused: false,
            result: "digest".into(),
            result_live: evidence,
        }],
    }
}

#[test]
fn a_refused_send_is_compressed_and_sent_again_from_the_next_file() {
    let (root, store, reserved) = setup("projection-bound");
    let seen = Seen::default();
    let agent = CodingAgent::with_backend(
        Box::new(Wire {
            seen: seen.clone(),
            first: First::Bound,
            interrupted: Cell::new(false),
        }),
        root.path().into(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let _entered = turn.runtime.as_ref().unwrap().enter();
    let publication = turn
        .render_publication(&[])
        .unwrap_or_else(|_| panic!("invalid fixture publication"));
    store
        .publish_render_contract(&reserved, publication)
        .unwrap();
    let mut history = vec![system_request("fixture instructions"), user_request("P")];
    let mut attempt = bound_attempt(Vec::new(), String::new());
    attempt.rounds.clear();
    for name in ["older", "latest"] {
        attempt.rounds.push(read_round(name, &mut history));
    }
    use crate::log_fixture::Fixture;
    store.publish(&reserved, &attempt.rounds).unwrap();
    attempt.requests = crate::agent::history::History::resident(history);
    turn.provider_round_with_recovery(
        &store,
        &reserved,
        &[],
        &mut attempt,
        ("model_call_before", "model_call_after"),
    )
    .unwrap();

    let seen = seen.borrow();
    assert_eq!(seen.len(), 3, "the refusal, the summary and the resend");
    let [refused, summary, resent] =
        [0, 1, 2].map(|at| String::from_utf8(seen[at].2.clone()).unwrap());
    assert!(refused.contains("older evidence"));
    assert!(summary.contains("older evidence"));
    assert!(!summary.contains("latest evidence"));
    assert!(resent.contains("latest evidence"));
    assert!(!resent.contains("older evidence"));
    let resent: serde_json::Value = serde_json::from_str(&resent).unwrap();
    let roles: Vec<_> = resent["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["system", "user", "system", "assistant", "tool"]);
    // The scripted model answers every call, the summary included, with this text.
    assert!(resent["messages"][2]["content"]
        .as_str()
        .unwrap()
        .ends_with("healthy"));

    let active = turn.active(&store, &reserved);
    let (current, owner) = active.pair();
    assert_eq!(current.generation(), 1);
    let old = current.log().unwrap().previous_store().unwrap();
    assert_ne!(old.journal_id(), current.journal_id());
    assert_eq!(
        old.inspect().unwrap().last().unwrap().status,
        crate::context_gateway::Status::Rejected
    );
    // Reading the new log opens the old file again, and its lock is exclusive.
    drop(old);
    let sent = current.log().unwrap().inspect().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].branch, owner.branch_id);
    assert_eq!(sent[0].status, crate::context_gateway::Status::Admitted);
}

fn bound_attempt(requests: Vec<ModelRequest>, evidence: String) -> AttemptState {
    AttemptState {
        requests: crate::agent::history::History::resident(requests),
        rounds: vec![
            RoundRecord {
                assistant: "healthy".into(),
                thinking: String::new(),
                continuation: None,
                calls: vec![crate::session::ToolCallRecord {
                    id: "read".into(),
                    name: "read_file".into(),
                    args: r#"{"path":"example"}"#.into(),
                    ok: true,
                    refused: false,
                    result: "digest".into(),
                    result_live: evidence,
                }],
            },
            RoundRecord {
                assistant: String::new(),
                thinking: String::new(),
                continuation: None,
                calls: vec![],
            },
        ],
        current: None,
        ids: Default::default(),
        usage: TurnUsage {
            assistant_bytes: 0,
            args_bytes: 0,
            output_bytes: 0,
            total_calls: 0,
        },
        budget_exhausted: false,
    }
}

fn record_durable_read(
    turn: &Turn<'_>,
    store: &SessionStore,
    reserved: &ReservedRequest,
    evidence: String,
) {
    let publication = turn
        .render_publication(&[])
        .unwrap_or_else(|_| panic!("invalid fixture publication"));
    store
        .publish_render_contract(reserved, publication)
        .unwrap();
    let attempt = bound_attempt(Vec::new(), evidence);
    use crate::log_fixture::Fixture;
    store.publish(reserved, &attempt.rounds[..1]).unwrap();
}

#[test]
fn send_borrows_history_and_budget_scratch_is_request_local() {
    let (root, store, reserved) = setup("projection-scratch");
    let seen = Seen::default();
    let agent = CodingAgent::with_backend(
        Box::new(Wire {
            seen: seen.clone(),
            first: First::Success,
            interrupted: Cell::new(false),
        }),
        root.path().into(),
        false,
    );
    let turn = Turn::new(&agent).unwrap();
    let mut requests = requests(&"x".repeat(8192));
    requests.extend((0..24).map(|_| user_request(&"y".repeat(8192))));
    record_durable_read(&turn, &store, &reserved, "x".repeat(8192));
    for prompt in &requests[4..] {
        store.follow_up(&reserved, prompt).unwrap();
    }
    let addresses = (requests.as_ptr() as usize, prompt_ptr(&requests));
    let mut total = 0;
    let scratch = crate::allocation_counters::test_peak(|| {
        total = crate::agent::over_limit::request_total_bytes(&requests, &[]);
    });
    let oracle = crate::context_kernel::security::quote_requests(&requests);
    assert_eq!(total, estimate_request_bytes(&oracle));
    assert!(
        crate::agent::history::through_history(&mut requests, |h| turn.retry_stream(
            h,
            &[],
            (&store, &reserved, 1)
        ))
        .is_ok()
    );
    let seen = seen.borrow();
    assert_eq!(
        (
            seen[0].0 == addresses.0,
            seen[0].1 == addresses.1,
            scratch < 32 * 1024
        ),
        (true, true, true),
        "gateway request backing, ordinary prompt backing, and budget scratch ({scratch} bytes)",
    );
}

#[test]
fn cancellation_and_pre_admission_refusal_restore_the_raw_prefix() {
    for cancel in [false, true] {
        let (root, store, reserved) = setup("projection-exit");
        let seen = Seen::default();
        let agent = CodingAgent::with_backend(
            Box::new(Wire {
                seen: seen.clone(),
                first: First::Pending,
                interrupted: Cell::new(false),
            }),
            root.path().into(),
            false,
        )
        .with_context_limit((!cancel).then_some(1));
        let mut turn = Turn::new(&agent).unwrap();
        let rt = turn.runtime.as_ref().unwrap();
        rt.block_on(async { tokio::time::pause() });
        let _entered = rt.enter();
        if cancel {
            turn.deadline = Some(tokio::time::Instant::now() + Duration::from_secs(10));
        }
        let mut requests = requests("tool result");
        record_durable_read(&turn, &store, &reserved, "tool result".into());
        let before = store.log().unwrap().inspect().unwrap();
        assert_eq!(before.len(), 1);
        assert_eq!(before[0].executions, ["read"]);
        let raw = serde_json::to_vec(&requests).unwrap();
        let result = crate::agent::history::through_history(&mut requests, |h| {
            turn.retry_stream(h, &[], (&store, &reserved, 1))
        });
        if cancel {
            assert!(matches!(result, Err(RoundFailure::TurnTime)));
            assert_eq!(seen.borrow().len(), 1);
        } else {
            assert!(matches!(
                result,
                Err(RoundFailure::RequestBound { limit: 1 })
            ));
            assert!(seen.borrow().is_empty());
            let after = store.log().unwrap().inspect().unwrap();
            assert_eq!(after.len(), before.len());
            assert_eq!(after[0].identity, before[0].identity);
            assert_eq!(after[0].status, before[0].status);
        }
        assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
        assert_eq!(store.snapshot().unwrap().branches[0].round_count, 1);
        assert_eq!(
            store
                .read_archived_round(&reserved.branch_id, 0)
                .unwrap()
                .calls[0]
                .id,
            "read"
        );
    }
}
