mod forced_context;

use super::*;
use crate::adapter::{LlmUsage, ModelFuture};
use crate::session::{Lifecycle, SessionId};
use serdes_ai::core::FinishReason;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

struct Reply {
    delay: Duration,
    result: Result<LlmResult, String>,
}

struct Script {
    replies: RefCell<VecDeque<Reply>>,
    active: Rc<Cell<usize>>,
    calls: Cell<usize>,
}

struct InFlight(Rc<Cell<usize>>);

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl ChatBackend for Script {
    fn request<'a>(
        &'a self,
        _: &'a [serdes_ai::core::ModelRequest],
        _: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.calls.set(self.calls.get() + 1);
            self.active.set(self.active.get() + 1);
            let _guard = InFlight(self.active.clone());
            let reply = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("script exhausted");
            tokio::time::sleep(reply.delay).await;
            reply.result.map_err(Into::into)
        })
    }

    fn request_calls(&self) -> usize {
        self.calls.get()
    }
}

fn reply(seconds: u64, text: &str, calls: Vec<ToolCall>) -> Reply {
    Reply {
        delay: Duration::from_secs(seconds),
        result: Ok(LlmResult {
            continuation: None,
            thinking: String::new(),
            text: text.into(),
            finish_reason: Some(if calls.is_empty() {
                FinishReason::Stop
            } else {
                FinishReason::ToolCall
            }),
            calls,
            usage: LlmUsage::default(),
        }),
    }
}

fn list() -> ToolCall {
    ToolCall {
        id: "list-1".into(),
        name: "list_directory".into(),
        args_json: r#"{"path":"."}"#.into(),
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    agent: CodingAgent,
    store: SessionStore,
    reserved: ReservedRequest,
    active: Rc<Cell<usize>>,
}

impl Fixture {
    fn new(replies: Vec<Reply>, budget: Option<u64>) -> Self {
        Self::build(replies, budget, None)
    }

    fn new_with_prior(replies: Vec<Reply>, budget: Option<u64>) -> Self {
        Self::build(
            replies,
            budget,
            Some((
                "Completed prior task",
                RoundRecord {
                    thinking: "prior reasoning".into(),
                    continuation: None,
                    assistant: "narration".repeat(100),
                    calls: vec![],
                },
            )),
        )
    }

    fn build(replies: Vec<Reply>, budget: Option<u64>, prior: Option<(&str, RoundRecord)>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let active = Rc::new(Cell::new(0));
        let agent = CodingAgent::with_backend(
            Box::new(Script {
                replies: RefCell::new(replies.into()),
                active: active.clone(),
                calls: Cell::new(0),
            }),
            root.path().to_path_buf(),
            false,
        )
        .with_turn_time(budget.map(Duration::from_secs));
        let store =
            SessionStore::load_at(&SessionId::parse("deadline").unwrap(), root.path()).unwrap();
        if let Some((summary, round)) = prior {
            let previous = store
                .start_request(None, None, "prior prompt", root.path())
                .unwrap();
            let rounds = if round.calls.is_empty() && round.assistant == summary {
                vec![round]
            } else {
                vec![
                    round,
                    RoundRecord {
                        thinking: String::new(),
                        continuation: None,
                        assistant: summary.to_string(),
                        calls: vec![],
                    },
                ]
            };
            use crate::log_fixture::Fixture;
            // A zero-call reply ends its send. A second request needs the
            // host instruction that solicits the final summary.
            if rounds.len() == 2 && rounds[0].calls.is_empty() {
                store.publish(&previous, &rounds[..1]).unwrap();
                store
                    .follow_up(
                        &previous,
                        &crate::adapter::user_request("Summarize the prior task"),
                    )
                    .unwrap();
                store.finish(&previous, summary, &rounds[1..]).unwrap();
            } else {
                store.finish(&previous, summary, &rounds).unwrap();
            }
        }
        let reserved = store.start_request(None, None, "P", root.path()).unwrap();
        Self {
            _root: root,
            agent,
            store,
            reserved,
            active,
        }
    }

    fn run(&mut self) -> Result<CompletedRun, AgentError> {
        let turn = Turn::new(&self.agent).unwrap();
        // Auto-advance a single turn's executor, not a fresh clock per request.
        let runtime = turn
            .runtime
            .as_ref()
            .expect("the turn runtime outlives every provider round");
        runtime.block_on(async { tokio::time::pause() });
        let _entered = runtime.enter();
        let result = turn.run_reserved(&self.store, &self.reserved);
        if let Some(budget) = self.agent.turn_time_budget {
            assert!(
                turn.started.elapsed() < budget + Duration::from_secs(1),
                "turn exceeded its single deadline: {:?}",
                turn.started.elapsed()
            );
        }
        result
    }

    fn assert_timeout(&mut self, calls: usize, rounds: usize) {
        let error = self.run().unwrap_err();
        assert_eq!(error.key, "turn-time-exhausted");
        assert_eq!(error.code, crate::envelope::Code::Turn);
        assert_eq!(error.code as i32, 6);
        assert!(error
            .message
            .contains("raise --turn-time or pass 0 to disable"));
        assert_eq!(self.agent.model_calls(), calls);
        assert_eq!(self.active.get(), 0, "cancelled request must be dropped");
        let snapshot = self.store.snapshot().unwrap();
        let branch = snapshot
            .branches
            .iter()
            .find(|branch| branch.branch_id == self.reserved.branch_id)
            .expect("the active reservation remains in the snapshot");
        assert_eq!(branch.lifecycle, Lifecycle::Failed);
        assert_eq!(branch.round_count, rounds);
        assert!(!self
            .store
            .session_dir()
            .join("tool-in-flight.json")
            .exists());
        let retry = self
            .store
            .start_request(None, None, "P", self._root.path())
            .unwrap();
        assert!(
            retry.retry,
            "timeout must release the reservation for retry"
        );
        assert!(!retry.replay);
    }
}

#[test]
fn initial_request_with_tools_is_interrupted_before_side_effects() {
    let mut f = Fixture::new(vec![reply(20, "list", vec![list()])], Some(10));
    f.assert_timeout(1, 0);
}

#[test]
fn initial_no_tools_response_is_interrupted() {
    let mut f = Fixture::new(vec![reply(20, "OK", vec![])], Some(10));
    f.assert_timeout(1, 0);
}

#[test]
fn subsequent_no_tools_response_uses_remaining_turn_time() {
    // Each request fits 10s individually; together they do not. A per-call reset fails.
    let mut f = Fixture::new(
        vec![reply(6, "list", vec![list()]), reply(6, "OK", vec![])],
        Some(10),
    );
    f.assert_timeout(2, 1);
}

#[test]
fn forced_summary_uses_the_same_deadline() {
    let mut f = Fixture::new(vec![reply(6, "", vec![]), reply(6, "OK", vec![])], Some(10));
    f.assert_timeout(2, 0);
}

#[test]
fn truncation_retry_does_not_restart_the_clock() {
    let mut first = reply(6, "truncated", vec![]);
    first.result.as_mut().unwrap().finish_reason = Some(FinishReason::Length);
    let mut f = Fixture::new(vec![first, reply(6, "OK", vec![])], Some(10));
    f.assert_timeout(2, 0);
}

#[test]
fn provider_context_verdict_is_returned_without_a_second_attempt() {
    let first = Reply {
        delay: Duration::from_secs(6),
        result: Err("context length exceeded".into()),
    };
    let mut f = Fixture::new_with_prior(vec![first], Some(10));
    let error = f.run().unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert_eq!(f.agent.model_calls(), 1);
    assert_eq!(f.active.get(), 0);
}

#[test]
fn normal_completion_and_replay_do_not_cancel_or_request_again() {
    let mut f = Fixture::new(vec![reply(1, "OK", vec![])], Some(10));
    assert_eq!(f.run().unwrap().summary, "OK");
    assert_eq!(f.active.get(), 0);
    let replay = f
        .store
        .start_request(Some(1), None, "P", f._root.path())
        .unwrap();
    assert!(f.agent.run(&f.store, &replay).unwrap().replayed);
    assert_eq!(f.agent.model_calls(), 1);
}

#[test]
fn disabled_turn_limit_allows_a_long_response() {
    let mut f = Fixture::new(vec![reply(100, "OK", vec![])], None);
    assert_eq!(f.run().unwrap().summary, "OK");
    assert_eq!(f.active.get(), 0);
}

#[test]
fn provider_timeout_keeps_its_own_failure_instead_of_turn_budget() {
    let mut f = Fixture::new(
        vec![Reply {
            delay: Duration::from_secs(1),
            result: Err("responses request exceeded the configured timeout".into()),
        }],
        Some(10),
    );
    let error = f.run().unwrap_err();
    assert_eq!(error.key, "model");
    assert_eq!(error.code, crate::envelope::Code::Model);
    assert_eq!(error.code as i32, 5);
    assert_eq!(f.active.get(), 0);
}

#[test]
fn naming_failure_prefix_survives_cancellation_on_the_same_turn_deadline() {
    let unknown = ToolCall {
        name: "run_socket_command".into(),
        ..list()
    };
    let mut f = Fixture::new(
        vec![reply(6, "naming", vec![unknown]), reply(6, "OK", vec![])],
        Some(10),
    );
    f.assert_timeout(2, 1);
    let snapshot = f.store.snapshot().unwrap();
    let round = f
        .store
        .read_archived_round(&snapshot.branches[0].branch_id, 0)
        .unwrap();
    let record = &round.calls[0];
    assert_eq!(record.name, "run_socket_command");
    assert_eq!((record.ok, record.refused), (false, false));
    assert!(record.result.contains("available:"));
    assert!(record.result_live.is_empty());
}

#[test]
fn provider_request_timeout_after_naming_failure_is_not_a_turn_timeout() {
    let unknown = ToolCall {
        name: "run_socket_command".into(),
        ..list()
    };
    let mut f = Fixture::new(
        vec![
            reply(1, "naming", vec![unknown]),
            Reply {
                delay: Duration::from_secs(1),
                result: Err("responses request exceeded the configured timeout".into()),
            },
        ],
        Some(10),
    );
    let error = f.run().unwrap_err();
    assert_eq!(error.key, "model");
    assert_eq!(error.code, crate::envelope::Code::Model);
    assert_eq!(error.code as i32, 5);
    assert!(error.message.contains("configured timeout"));
    assert_eq!(f.agent.model_calls(), 2);
    assert_eq!(f.active.get(), 0);
    let snapshot = f.store.snapshot().unwrap();
    assert_eq!(snapshot.branches[0].lifecycle, Lifecycle::Failed);
    assert_eq!(snapshot.branches[0].round_count, 1);
    assert!(
        !f.store
            .read_archived_round(&snapshot.branches[0].branch_id, 0)
            .unwrap()
            .calls[0]
            .refused
    );
}

#[test]
fn truncated_tool_preamble_summary_cancels_on_the_shared_deadline() {
    let unknown = ToolCall {
        id: "unknown".into(),
        name: "run_socket_command".into(),
        args_json: "{}".into(),
    };
    let write = ToolCall {
        id: "write".into(),
        name: "write_file".into(),
        args_json: r#"{"path":"must-not-exist","content":"bad"}"#.into(),
    };
    let mut f = Fixture::new(
        vec![
            reply(6, "Working on it", vec![unknown, write]),
            reply(6, "Final answer", vec![]),
        ],
        Some(10),
    );
    f.agent = f.agent.with_max_tool_calls(Some(1));
    f.assert_timeout(2, 1);
    assert!(!f._root.path().join("must-not-exist").exists());
    assert_eq!(f.active.get(), 0, "final request future was dropped");
    let snapshot = f.store.snapshot().unwrap();
    let round = f
        .store
        .read_archived_round(&snapshot.branches[0].branch_id, 0)
        .unwrap();
    let calls = &round.calls;
    assert_eq!(calls.len(), 2);
    assert!(!calls[0].ok);
    assert!(!calls[0].refused);
    assert!(!calls[1].ok);
    assert!(calls[1].refused);
}

#[test]
fn timed_out_turn_teardown_cancels_spawned_transport_work() {
    // Codex SSE drives its reader on a Tokio task. The turn executor must own
    // that task even when dropping the outer request alone cannot cancel it.
    // Its current-thread runtime drops async tasks synchronously during turn
    // teardown: cancellation must be observable when run returns, not within
    // a later wall-clock window. Non-cancellable blocking work remains covered by
    // tests/turn_deadline.rs.
    use std::sync::mpsc;
    struct SpawnedReader(mpsc::Sender<()>);
    struct Dropped(mpsc::Sender<()>);
    impl Drop for Dropped {
        fn drop(&mut self) {
            self.0.send(()).unwrap();
        }
    }
    impl ChatBackend for SpawnedReader {
        fn request<'a>(
            &'a self,
            _: &'a [serdes_ai::core::ModelRequest],
            _: &'a [crate::tools::ToolSpec],
        ) -> ModelFuture<'a> {
            Box::pin(async move {
                // Own the signal before spawning so teardown is observed even
                // if the reader is cancelled before its first poll.
                let guard = Dropped(self.0.clone());
                tokio::spawn(async move {
                    let _guard = guard;
                    std::future::pending::<()>().await;
                });
                // Only the turn deadline can end the outer request; scheduling
                // contention must not make a competing sleep complete it first.
                std::future::pending().await
            })
        }
    }
    let (sender, receiver) = mpsc::channel();
    let root = tempfile::tempdir().unwrap();
    let agent =
        CodingAgent::with_backend(Box::new(SpawnedReader(sender)), root.path().into(), false)
            .with_turn_time(Some(Duration::from_millis(100)));
    let store =
        SessionStore::load_at(&SessionId::parse("spawned-reader").unwrap(), root.path()).unwrap();
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    let mut turn = Turn::new(&agent).unwrap();
    // Pause before preflight so synchronous setup cannot exhaust the budget
    // before the backend is polled. Tokio advances directly to the deadline
    // once the spawned reader and outer request are both pending.
    turn.started = turn.runtime.as_ref().unwrap().block_on(async {
        tokio::time::pause();
        Instant::now()
    });
    turn.deadline = Some(turn.started + Duration::from_millis(100));
    {
        let _entered = turn.runtime.as_ref().unwrap().enter();
        assert_eq!(
            turn.run_reserved(&store, &reserved).unwrap_err().key,
            "turn-time-exhausted"
        );
    }
    // CodingAgent::run owns this same Turn until its return boundary. Drop it
    // explicitly here to assert the async-task guarantee without any wait.
    drop(turn);
    receiver
        .try_recv()
        .expect("spawned transport task must be dropped before run returns");
}
