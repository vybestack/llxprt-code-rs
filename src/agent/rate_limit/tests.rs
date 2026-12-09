use super::*;
use crate::adapter::{LlmUsage, ModelFuture};
use crate::session::{Lifecycle, SessionId};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

struct Script {
    replies: RefCell<VecDeque<Result<LlmResult, crate::adapter::BackendError>>>,
    inputs: Rc<RefCell<Vec<String>>>,
    interruption: Cell<Option<usize>>,
    provider_class: crate::context_gateway::ProviderClass,
    retry_delay: Duration,
    cancelled: Rc<Cell<usize>>,
}
impl ChatBackend for Script {
    fn provider_class(&self) -> crate::context_gateway::ProviderClass {
        self.provider_class
    }

    fn stream_interruption(&self) -> Option<usize> {
        self.interruption.get()
    }
    fn request<'a>(
        &'a self,
        requests: &'a [serdes_ai::core::ModelRequest],
        _: &'a [crate::tools::ToolSpec],
    ) -> ModelFuture<'a> {
        Box::pin(async move {
            self.inputs
                .borrow_mut()
                .push(serde_json::to_string(requests).unwrap());
            let reply = self
                .replies
                .borrow_mut()
                .pop_front()
                .expect("unexpected retry");
            if self.inputs.borrow().len() == 2 && !self.retry_delay.is_zero() {
                struct Pending<'a>(&'a Cell<usize>);
                impl Drop for Pending<'_> {
                    fn drop(&mut self) {
                        self.0.set(self.0.get() + 1);
                    }
                }
                let _pending = Pending(&self.cancelled);
                tokio::time::sleep(self.retry_delay).await;
            }
            self.interruption.set(match &reply {
                Err(crate::adapter::BackendError::Message(message)) if message == "interrupted" => {
                    Some(1)
                }
                _ => None,
            });
            reply
        })
    }
}
fn failure(
    status: u16,
    kind: crate::transport::TransportKind,
    seconds: u64,
) -> crate::adapter::BackendError {
    crate::adapter::BackendError::Transport(TransportFailure {
        status: Some(status),
        kind,
        origin: "status",
        url_class: None,
        body_prefix: None,
        body_bytes: 0,
        retry_after: Some(Duration::from_secs(seconds)),
        observation: Default::default(),
    })
}
type Run = (
    Result<CompletedRun, AgentError>,
    Vec<String>,
    Lifecycle,
    Duration,
);

fn run(
    replies: Vec<Result<LlmResult, crate::adapter::BackendError>>,
    budget: Option<Duration>,
) -> Run {
    run_with(
        replies,
        budget,
        crate::context_gateway::ProviderClass::StatelessAttested,
        Duration::ZERO,
    )
    .0
}

fn run_with(
    replies: Vec<Result<LlmResult, crate::adapter::BackendError>>,
    budget: Option<Duration>,
    provider_class: crate::context_gateway::ProviderClass,
    retry_delay: Duration,
) -> (Run, usize) {
    let root = tempfile::tempdir().unwrap();
    let id = SessionId::parse("rate-limit").unwrap();
    let store = SessionStore::load_at(&id, root.path()).unwrap();
    let reserved = store.start_request(None, None, "P", root.path()).unwrap();
    let inputs = Rc::new(RefCell::new(Vec::new()));
    let cancelled = Rc::new(Cell::new(0));
    let agent = CodingAgent::with_backend(
        Box::new(Script {
            replies: RefCell::new(replies.into()),
            inputs: inputs.clone(),
            interruption: Cell::new(None),
            provider_class,
            retry_delay,
            cancelled: cancelled.clone(),
        }),
        root.path().into(),
        false,
    )
    .with_turn_time(budget);
    let turn = Turn::new(&agent).unwrap();
    turn.runtime
        .as_ref()
        .unwrap()
        .block_on(async { tokio::time::pause() });
    let _entered = turn.runtime.as_ref().unwrap().enter();
    let start = tokio::time::Instant::now();
    let result = turn.run_reserved(&store, &reserved);
    let elapsed = start.elapsed();
    let captured = inputs.borrow().clone();
    (
        (
            result,
            captured,
            store.snapshot().unwrap().branches[0].lifecycle,
            elapsed,
        ),
        cancelled.get(),
    )
}
fn healthy() -> LlmResult {
    LlmResult {
        continuation: None,
        text: "recovered".into(),
        thinking: String::new(),
        calls: vec![],
        finish_reason: Some(serdes_ai::core::FinishReason::Stop),
        usage: LlmUsage::default(),
    }
}
#[test]
fn jitter_and_provider_minimum_are_bounded() {
    for retry in 0..MAX_RETRIES {
        let half = 250 << retry;
        assert_eq!(delay(retry, None, 0), Some(Duration::from_millis(half)));
        assert_eq!(
            delay(retry, None, half),
            Some(Duration::from_millis(half * 2))
        );
        assert!(delay(retry, Some(Duration::from_secs(7)), 0).unwrap() >= Duration::from_secs(7));
    }
    assert_eq!(delay(0, Some(MAX_DELAY), u64::MAX), Some(MAX_DELAY));
    assert_eq!(delay(0, Some(Duration::from_secs(u64::MAX)), 0), None);
}
#[test]
fn retry_after_recovers_with_identical_request_and_no_failed_round() {
    let (result, inputs, lifecycle, elapsed) = run(
        vec![
            Err(failure(429, crate::transport::TransportKind::RateLimit, 7)),
            Ok(healthy()),
        ],
        None,
    );
    let recovered = result.unwrap();
    assert_eq!(recovered.summary, "recovered");
    assert_eq!(recovered.retry_attempts, 1);
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], inputs[1]);
    assert_eq!(lifecycle, Lifecycle::Completed);
    assert!(elapsed >= Duration::from_secs(7));
}
#[test]
fn exhaustion_reports_used_and_remaining_budget() {
    let (result, inputs, lifecycle, _) = run(
        (0..4)
            .map(|_| Err(failure(429, crate::transport::TransportKind::RateLimit, 0)))
            .collect(),
        None,
    );
    let error = result.unwrap_err();
    assert_eq!(error.envelope_code, Some("model-rate-limit"));
    assert_eq!(error.retry_attempts, Some(3));
    assert!(error.message.contains("retry cap exhausted"));
    assert!(error.message.contains("3/3 used, 0 remaining"));
    assert_eq!(inputs.len(), 4);
    assert_eq!(lifecycle, Lifecycle::Failed);
}
#[test]
fn oversized_hint_and_deadline_never_send_an_early_retry() {
    let (result, inputs, _, elapsed) = run(
        vec![Err(failure(
            429,
            crate::transport::TransportKind::RateLimit,
            u64::MAX,
        ))],
        None,
    );
    assert!(result
        .unwrap_err()
        .message
        .contains("0/3 used, 3 remaining"));
    assert_eq!(inputs.len(), 1);
    assert_eq!(elapsed, Duration::ZERO);
    let (result, inputs, _, elapsed) = run(
        vec![Err(failure(
            429,
            crate::transport::TransportKind::RateLimit,
            7,
        ))],
        Some(Duration::from_secs(1)),
    );
    let error = result.unwrap_err();
    assert_eq!(error.key, "turn-time-exhausted");
    assert_eq!(error.retry_attempts, Some(0));
    assert_eq!(inputs.len(), 1);
    assert!(elapsed < Duration::from_secs(2));
}
#[test]
fn unrelated_and_nonretryable_failures_stay_terminal() {
    use crate::transport::TransportKind::*;
    for (status, kind) in [
        (429, QuotaExhausted),
        (401, Permanent),
        (400, Permanent),
        (400, RateLimit),
    ] {
        let (result, inputs, _, elapsed) = run(vec![Err(failure(status, kind, 7))], None);
        assert!(result.is_err());
        assert_eq!(inputs.len(), 1);
        assert_eq!(elapsed, Duration::ZERO);
    }
}

#[test]
fn mixed_stream_loss_and_rate_limit_share_the_reissue_cap() {
    let (result, inputs, _, _) = run(
        vec![
            Err("interrupted".into()),
            Err(failure(429, crate::transport::TransportKind::RateLimit, 0)),
            Err("interrupted".into()),
            Err(failure(429, crate::transport::TransportKind::RateLimit, 0)),
        ],
        None,
    );
    assert!(result
        .unwrap_err()
        .message
        .contains("3/3 used, 0 remaining"));
    assert_eq!(inputs.len(), 4);
}
#[test]
fn permanent_failure_after_a_throttle_stops_immediately() {
    let (result, inputs, _, _) = run(
        vec![
            Err(failure(429, crate::transport::TransportKind::RateLimit, 0)),
            Err(failure(401, crate::transport::TransportKind::Permanent, 0)),
        ],
        None,
    );
    assert_eq!(result.unwrap_err().envelope_code, Some("model-permanent"));
    assert_eq!(inputs.len(), 2);
}

fn connection_failure(
    cause: serdes_ai::models::error::cause::TerminalCause,
) -> crate::adapter::BackendError {
    crate::adapter::BackendError::from_model(serdes_ai::models::ModelError::Transport(
        serdes_ai::models::error::TransportDetail {
            origin: serdes_ai::models::error::TransportOrigin::Connect,
            url_class: Some(serdes_ai::models::error::UrlClass::Http),
            body_prefix: None,
            body_bytes: 0,
            retry_after: None,
            terminal_cause: cause,
        },
    ))
}

fn refused() -> crate::adapter::BackendError {
    connection_failure(serdes_ai::models::error::cause::TerminalCause::ConnectionRefused)
}

#[test]
fn proven_unsent_request_recovers_with_exactly_one_identical_retry() {
    let (result, inputs, lifecycle, _) = run(vec![Err(refused()), Ok(healthy())], None);
    let recovered = result.unwrap();
    assert_eq!(recovered.summary, "recovered");
    assert_eq!(recovered.retry_attempts, 1);
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], inputs[1]);
    assert_eq!(lifecycle, Lifecycle::Completed);
}

#[test]
fn repeated_connection_refusal_stops_after_one_retry() {
    let (result, inputs, lifecycle, _) = run((0..4).map(|_| Err(refused())).collect(), None);
    let error = result.unwrap_err();
    assert_eq!(error.envelope_code, Some("model-connectivity"));
    assert_eq!(error.retry_attempts, Some(1));
    assert_eq!(inputs.len(), 2);
    assert_eq!(lifecycle, Lifecycle::Failed);
}

#[test]
fn unsent_retry_does_not_stack_with_status_retries() {
    use crate::transport::TransportKind::TransientServer;
    for replies in [
        vec![
            Err(refused()),
            Err(failure(503, TransientServer, 0)),
            Ok(healthy()),
        ],
        vec![
            Err(failure(503, TransientServer, 0)),
            Err(refused()),
            Ok(healthy()),
        ],
    ] {
        let (result, inputs, _, _) = run(replies, None);
        assert_eq!(result.unwrap_err().retry_attempts, Some(1));
        assert_eq!(inputs.len(), 2);
    }
}

#[test]
fn unknown_connect_cause_and_stateful_backend_do_not_retry() {
    let (result, inputs, _, elapsed) = run(
        vec![
            Err(connection_failure(
                serdes_ai::models::error::cause::TerminalCause::Unknown,
            )),
            Ok(healthy()),
        ],
        None,
    );
    assert_eq!(result.unwrap_err().retry_attempts, Some(0));
    assert_eq!(inputs.len(), 1);
    assert_eq!(elapsed, Duration::ZERO);
    let ((result, inputs, _, elapsed), _) = run_with(
        vec![Err(refused()), Ok(healthy())],
        None,
        crate::context_gateway::ProviderClass::AtMostOneAttempt,
        Duration::ZERO,
    );
    assert_eq!(result.unwrap_err().retry_attempts, Some(0));
    assert_eq!(inputs.len(), 1);
    assert_eq!(elapsed, Duration::ZERO);
}

#[test]
fn connection_refusal_after_tool_work_does_not_retry() {
    let mut tool = healthy();
    tool.finish_reason = Some(serdes_ai::core::FinishReason::ToolCall);
    tool.calls.push(ToolCall {
        id: "list-1".into(),
        name: "list_directory".into(),
        args_json: r#"{"path":"."}"#.into(),
    });
    let (result, inputs, _, _) = run(vec![Ok(tool), Err(refused()), Ok(healthy())], None);
    assert_eq!(result.unwrap_err().retry_attempts, Some(0));
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].contains("list-1"));
}

#[test]
fn unsent_retry_respects_deadline_during_backoff_and_in_flight() {
    let (result, inputs, _, _) = run(
        vec![Err(refused()), Ok(healthy())],
        Some(Duration::from_millis(100)),
    );
    let error = result.unwrap_err();
    assert_eq!(error.key, "turn-time-exhausted");
    assert_eq!(error.retry_attempts, Some(0));
    assert_eq!(inputs.len(), 1);

    let ((result, inputs, _, elapsed), cancelled) = run_with(
        vec![Err(refused()), Ok(healthy())],
        Some(Duration::from_secs(1)),
        crate::context_gateway::ProviderClass::StatelessAttested,
        Duration::from_secs(10),
    );
    let error = result.unwrap_err();
    assert_eq!(error.key, "turn-time-exhausted");
    assert_eq!(error.retry_attempts, Some(1));
    assert_eq!(inputs.len(), 2);
    assert_eq!(cancelled, 1);
    assert!(elapsed < Duration::from_secs(2));
}

#[test]
fn provider_prose_cannot_authorize_retries() {
    let (result, inputs, _, elapsed) = run(
        vec![Err(
            "model transport failed (status 429, origin status, class rate-limit, retryable)"
                .into(),
        )],
        None,
    );
    let error = result.unwrap_err();
    assert_eq!(error.envelope_code, None);
    assert_eq!(error.retry_attempts, Some(0));
    assert_eq!(inputs.len(), 1);
    assert_eq!(elapsed, Duration::ZERO);
}

#[test]
fn mixed_stream_and_transport_failures_cannot_multiply_the_request_cap() {
    use crate::transport::TransportKind::*;
    let (result, inputs, lifecycle, _) = run(
        vec![
            Err(failure(503, TransientServer, 0)),
            Err("interrupted".into()),
            Err(failure(429, RateLimit, 0)),
            Err(failure(503, TransientServer, 0)),
        ],
        None,
    );
    let error = result.unwrap_err();
    assert_eq!(inputs.len(), 4);
    assert!(inputs.iter().all(|request| request == &inputs[0]));
    assert_eq!(error.retry_attempts, Some(3));
    assert_eq!(error.envelope_code, Some("model-transient-server"));
    assert_eq!(lifecycle, Lifecycle::Failed);
}

#[test]
fn accepted_or_ambiguous_transport_loss_is_terminal_without_backoff() {
    for origin in ["request", "body", "decode", "timeout", "unknown"] {
        let failure = TransportFailure {
            kind: crate::transport::TransportKind::Connectivity,
            status: None,
            origin,
            url_class: None,
            body_prefix: None,
            body_bytes: 0,
            retry_after: None,
            observation: Default::default(),
        };
        let (result, inputs, lifecycle, elapsed) = run(
            vec![Err(crate::adapter::BackendError::Transport(failure))],
            None,
        );
        let error = result.unwrap_err();
        assert_eq!(error.envelope_code, Some("model-connectivity"));
        assert_eq!(error.retry_attempts, Some(0));
        assert!(error.message.contains("request not replayed"));
        assert_eq!(inputs.len(), 1);
        assert_eq!(lifecycle, Lifecycle::Failed);
        assert_eq!(elapsed, Duration::ZERO);
    }
}

#[test]
fn one_second_hint_keeps_the_backoff_bounds() {
    let (result, inputs, lifecycle, elapsed) = run(
        vec![
            Err(failure(429, crate::transport::TransportKind::RateLimit, 1)),
            Ok(healthy()),
        ],
        None,
    );
    assert_eq!(result.unwrap().retry_attempts, 1);
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], inputs[1]);
    assert_eq!(lifecycle, Lifecycle::Completed);
    // Moved unchanged from the compiled loopback test: OS scheduling is not
    // backoff. This measures the actual Turn retry executor's virtual clock.
    assert!(elapsed >= Duration::from_secs(1));
    assert!(elapsed < Duration::from_secs(5));
}
