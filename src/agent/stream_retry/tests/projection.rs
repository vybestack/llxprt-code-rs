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

/// The saved prefix as the JSON array it encodes, read back through the cursor.
fn segment(store: &SessionStore, reserved: &ReservedRequest) -> Vec<u8> {
    let pinned = store
        .pin_current_prefix(&reserved.branch_id)
        .unwrap()
        .expect("a saved prefix");
    let saved =
        crate::session::prefix::collect_bounded(&pinned, crate::session::prefix::COLLECT_BUDGET)
            .unwrap();
    serde_json::to_vec(&saved).unwrap()
}

#[test]
fn base_wire_prefix_and_intents_survive_retry_and_bound_recovery() {
    for recover in [false, true] {
        let (root, store, reserved) = setup("projection-fixture");
        let seen = Seen::default();
        let agent = CodingAgent::with_backend(
            Box::new(Wire {
                seen: seen.clone(),
                first: if recover {
                    First::Bound
                } else {
                    First::Interrupted
                },
                interrupted: Cell::new(false),
            }),
            root.path().into(),
            false,
        );
        let turn = Turn::new(&agent).unwrap();
        let rt = turn.runtime.as_ref().unwrap();
        rt.block_on(async { tokio::time::pause() });
        let _entered = rt.enter();
        let evidence = "raw \"evidence\"\n\t\0".repeat(if recover { 48 } else { 1 });
        let mut requests = requests(&evidence);
        let raw = serde_json::to_vec(&requests).unwrap();
        if recover {
            requests = recover_bound(&turn, &store, &reserved, requests, evidence);
        } else {
            assert!(
                crate::agent::history::through_history(&mut requests, |h| turn.retry_stream(
                    h,
                    &[],
                    (&store, &reserved, 1)
                ))
                .is_ok()
            );
            assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
        }
        let active = turn.active(&store, &reserved);
        let (current, owner) = active.pair();
        let records = if recover {
            assert_eq!(current.generation(), 1);
            assert_ne!(store.journal_id(), current.journal_id());
            assert_ne!(reserved.owner, owner.owner);
            let mut source = store.sealed_provider_turns().unwrap();
            assert_eq!(source.len(), 2);
            assert!(source[0].executions[0].completion.is_some());
            let mut retry = current.committed_provider_turns().unwrap();
            assert_eq!(retry.len(), 1);
            assert_eq!(retry[0].intent.owner, owner.owner);
            vec![source.pop().unwrap(), retry.pop().unwrap()]
        } else {
            assert_eq!(current.journal_id(), store.journal_id());
            store.committed_provider_turns().unwrap()
        };
        assert_eq!(records.len(), 2);
        assert!(matches!(
            records[0].status,
            crate::context_gateway::Status::Rejected
        ));
        assert!(records[1].response.is_some());
        let seen = seen.borrow();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0].2 == seen[1].2, !recover);
        let prefix = segment(current, owner);
        assert_eq!(prefix, serde_json::to_vec(&requests).unwrap());
        assert_base_fixture(recover, &requests, &records, &prefix, &seen[1].2);
    }
}

fn recover_bound(
    turn: &Turn<'_>,
    store: &SessionStore,
    reserved: &ReservedRequest,
    requests: Vec<ModelRequest>,
    evidence: String,
) -> Vec<ModelRequest> {
    let mut attempt = bound_attempt(requests, evidence);
    record_durable_read(store, reserved, &attempt);
    turn.provider_round_with_recovery(
        store,
        reserved,
        &[],
        &mut attempt,
        ("model_call_before", "model_call_after"),
    )
    .unwrap();
    std::mem::take(
        attempt
            .requests
            .requests()
            .expect("a resident history is readable"),
    )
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

fn record_durable_read(store: &SessionStore, reserved: &ReservedRequest, attempt: &AttemptState) {
    // The admitted read belongs to the source. A rollover requires its durable
    // completion and checkpoint; the empty follow-up is not an archived tool batch.
    use crate::context_gateway::{self as gateway, ExecutionIntent, SendIntent};
    let call = &attempt.rounds[0].calls[0];
    let permit = store
        .provider_intent(
            reserved,
            SendIntent {
                identity: String::new(),
                branch: reserved.branch_id.clone(),
                owner: reserved.owner.clone(),
                epoch: 0,
                context_version: 0,
                request_hash: gateway::digest(b"read"),
                contract_hash: gateway::digest(b"fixture"),
                class: gateway::ProviderClass::AtMostOneAttempt,
                kind: gateway::TurnKind::Conversation,
                allowance: 4096,
            },
        )
        .unwrap();
    let identity = store.admit_send(reserved, permit).unwrap().identity;
    let response = reply(vec![ToolCall {
        id: call.id.clone(),
        name: call.name.clone(),
        args_json: call.args.clone(),
    }]);
    store
        .admit_provider_response(
            reserved,
            &identity,
            serde_json::to_vec(&response).unwrap(),
            vec![ExecutionIntent {
                id: call.id.clone(),
                tool: call.name.clone(),
                args: call.args.clone(),
                read_only: true,
                completion: None,
            }],
        )
        .unwrap();
    store.complete_provider_tool(reserved, call).unwrap();
    store.checkpoint(reserved, &attempt.rounds[..1]).unwrap();
}

fn assert_base_fixture(
    recover: bool,
    requests: &[ModelRequest],
    records: &[crate::context_gateway::TurnRecord],
    prefix: &[u8],
    second_body: &[u8],
) {
    // Captured on 484e2be3. Only the clock-created checkpoint timestamp varies.
    let fixture: serde_json::Value = serde_json::from_str(if recover {
        include_str!("fixtures/bound-recovery.json")
    } else {
        include_str!("fixtures/stream-retry.json")
    })
    .unwrap();
    assert_eq!(
        second_body,
        fixture["second_body"].as_str().unwrap().as_bytes()
    );
    assert_eq!(
        records[0].intent.request_hash,
        fixture["intents"][0].as_str().unwrap()
    );
    let expected_prefix = fixture["prefix"].as_str().unwrap();
    if recover {
        let ModelRequestPart::SystemPrompt(checkpoint) = &requests[2].parts[0] else {
            panic!("expected checkpoint head");
        };
        let stamp = serde_json::to_value(checkpoint.timestamp).unwrap();
        let expected = expected_prefix.replace("@checkpoint-time@", stamp.as_str().unwrap());
        assert_eq!(prefix, expected.as_bytes());
        let raw: Vec<ModelRequest> = serde_json::from_str(&expected).unwrap();
        let quoted = crate::context_kernel::security::quote_requests(&raw);
        let expected_intent = serde_json::to_vec(&(
            "context-request",
            &records[0].intent.contract_hash,
            0, // The child starts its own epoch sequence.
            &quoted,
        ))
        .unwrap();
        assert_eq!(
            records[1].intent.request_hash,
            crate::context_gateway::digest(&expected_intent)
        );
    } else {
        assert_eq!(prefix, expected_prefix.as_bytes());
        assert_eq!(
            records[1].intent.request_hash,
            fixture["intents"][1].as_str().unwrap()
        );
    }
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
            assert!(store.committed_provider_turns().unwrap().is_empty());
        }
        assert_eq!(serde_json::to_vec(&requests).unwrap(), raw);
        assert_eq!(segment(&store, &reserved), raw);
    }
}
