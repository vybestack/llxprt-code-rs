//! Pre-send input estimates through the production turn loop: which reported usage a
//! request extends, and when an estimate is made from neutral content instead.

use super::tests::shared_config_home;
use super::*;
use crate::adapter::{ChatBackend, LlmResult, LlmUsage, ToolCall};
use crate::session::{SessionId, SessionStore};
use serdes_ai::core::FinishReason;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

struct Scripted {
    replies: Mutex<VecDeque<LlmResult>>,
    sent: Mutex<Vec<usize>>,
    max_output: Option<u64>,
}

impl Scripted {
    fn new(replies: Vec<LlmResult>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            sent: Mutex::new(Vec::new()),
            max_output: None,
        })
    }

    fn with_output_cap(replies: Vec<LlmResult>, cap: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.into()),
            sent: Mutex::new(Vec::new()),
            max_output: cap,
        })
    }
}

impl ChatBackend for Arc<Scripted> {
    fn max_output_tokens(&self) -> Option<u64> {
        self.max_output
    }
    fn request<'a>(
        &'a self,
        requests: &'a [serdes_ai::core::ModelRequest],
        _: &'a [crate::tools::ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        Box::pin(async move {
            if compression::is_summary_call(requests) {
                return Ok(stop("scripted summary", usage(None, None)));
            }
            self.sent.lock().unwrap().push(requests.len());
            Ok(self
                .replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted reply"))
        })
    }
    fn request_calls(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

fn usage(input: Option<u64>, output: Option<u64>) -> LlmUsage {
    LlmUsage {
        request_tokens: input,
        response_tokens: output,
        ..Default::default()
    }
}

fn stop(text: &str, usage: LlmUsage) -> LlmResult {
    LlmResult {
        continuation: None,
        thinking: String::new(),
        text: text.into(),
        calls: Vec::new(),
        finish_reason: Some(FinishReason::Stop),
        usage,
    }
}

fn tool(text: &str, id: &str, usage: LlmUsage) -> LlmResult {
    LlmResult {
        calls: vec![ToolCall {
            id: id.into(),
            name: "list_directory".into(),
            args_json: r#"{"path":"."}"#.into(),
        }],
        finish_reason: Some(FinishReason::ToolCall),
        ..stop(text, usage)
    }
}

struct Fixture {
    cwd: tempfile::TempDir,
    store: SessionStore,
    /// The context limit and output cap are part of the render contract, so a baseline
    /// only carries across turns that share them.
    limit: Option<u64>,
    cap: Option<u64>,
}

fn fixture(name: &str) -> Fixture {
    let cwd = tempfile::tempdir().unwrap();
    let _config = shared_config_home();
    let store = SessionStore::load(&SessionId::parse(name).unwrap()).unwrap();
    Fixture {
        cwd,
        store,
        limit: None,
        cap: None,
    }
}

impl Fixture {
    fn limited(mut self, limit: u64, cap: u64) -> Self {
        self.limit = Some(limit);
        self.cap = Some(cap);
        self
    }

    fn backend(&self, replies: Vec<LlmResult>) -> Arc<Scripted> {
        Scripted::with_output_cap(replies, self.cap)
    }

    fn agent(&self, backend: &Arc<Scripted>) -> CodingAgent {
        CodingAgent::with_backend(Box::new(backend.clone()), self.cwd.path().into(), false)
            .with_context_limit(self.limit)
    }

    fn reserve(&self, branch: Option<&str>, prompt: &str) -> ReservedRequest {
        self.store
            .start_request(None, branch, prompt, self.cwd.path())
            .unwrap()
    }

    fn run(&self, agent: &CodingAgent, prompt: &str) -> CompletedRun {
        agent.run(&self.store, &self.reserve(None, prompt)).unwrap()
    }
}

fn calls(run: &CompletedRun) -> Vec<crate::telemetry::ModelCall> {
    run.telemetry.as_ref().unwrap().rounds.clone()
}

fn estimates(run: &CompletedRun) -> Vec<u64> {
    calls(run)
        .iter()
        .map(|call| call.request_token_estimate)
        .collect()
}

fn neutral(call: &crate::telemetry::ModelCall) -> u64 {
    call.request_estimate_bytes.div_ceil(3)
}

/// Estimates made from the last reported usage land just above it: the new content is
/// a small tool result or prompt, never another full-request estimate.
fn extends(estimate: u64, reported: u64) -> bool {
    (reported..reported + 2_000).contains(&estimate)
}

#[test]
fn tool_follow_ups_extend_the_last_accepted_reply() {
    let f = fixture("baseline-follow-ups");
    let backend = Scripted::new(vec![
        tool("", "c1", usage(Some(20_000), Some(50))),
        tool("", "c2", usage(Some(20_400), Some(60))),
        stop("done", usage(Some(20_800), Some(7))),
    ]);
    let run = f.run(&f.agent(&backend), "list the directory twice");
    let estimates = estimates(&run);
    assert!(estimates[0] < 20_000, "{estimates:?}");
    assert!(extends(estimates[1], 20_050), "{estimates:?}");
    assert!(extends(estimates[2], 20_460), "{estimates:?}");
    assert!(run.telemetry.unwrap().rounds[1].request_bound.is_none());
}

#[test]
fn missing_usage_ends_the_baseline_and_borrows_nothing() {
    let f = fixture("baseline-missing-usage");
    let backend = Scripted::new(vec![
        tool("", "c1", usage(Some(20_000), Some(50))),
        tool("", "c2", usage(None, None)),
        stop("done", usage(Some(20_800), Some(7))),
    ]);
    let run = f.run(&f.agent(&backend), "list the directory twice");
    let calls = calls(&run);
    assert!(extends(calls[1].request_token_estimate, 20_050));
    assert_eq!(calls[2].request_token_estimate, neutral(&calls[2]));
    assert!(calls[2].request_token_estimate < 20_000);
}

#[test]
fn a_reply_without_an_output_count_is_estimated_from_its_replayed_content() {
    let f = fixture("baseline-missing-output");
    let backend = Scripted::new(vec![
        tool("", "c1", usage(Some(20_000), None)),
        stop("done", usage(Some(20_800), Some(7))),
    ]);
    let run = f.run(&f.agent(&backend), "list the directory");
    assert!(extends(estimates(&run)[1], 20_000));
}

#[test]
fn restart_extends_the_resumed_branch_last_reply() {
    let f = fixture("baseline-restart");
    let parent = Scripted::new(vec![stop("answer", usage(Some(20_000), Some(7)))]);
    f.run(&f.agent(&parent), "first prompt");
    let child = Scripted::new(vec![stop("again", usage(Some(20_100), Some(5)))]);
    let run = f.run(&f.agent(&child), "second prompt");
    assert!(extends(estimates(&run)[0], 20_007), "{:?}", estimates(&run));
}

#[test]
fn a_fork_uses_the_branch_it_resumes_not_the_newest_call() {
    let f = fixture("baseline-fork");
    let first = f.reserve(None, "first prompt");
    f.agent(&Scripted::new(vec![stop(
        "answer",
        usage(Some(20_000), Some(7)),
    )]))
    .run(&f.store, &first)
    .unwrap();
    f.run(
        &f.agent(&Scripted::new(vec![stop(
            "later",
            usage(Some(30_000), Some(9)),
        )])),
        "second prompt",
    );
    let fork = f.reserve(Some(&first.branch_id), "fork from the first answer");
    let backend = Scripted::new(vec![stop("forked", usage(Some(20_100), Some(5)))]);
    let run = f.agent(&backend).run(&f.store, &fork).unwrap();
    assert!(extends(estimates(&run)[0], 20_007), "{:?}", estimates(&run));
}

/// A finished turn whose first round narrated before a tool call, so a later
/// compaction can rewrite the sent prefix.
fn narrated_parent(f: &Fixture, call: &str, final_input: u64) {
    let backend = f.backend(vec![
        tool(
            &"narration".repeat(400),
            call,
            usage(Some(20_000), Some(50)),
        ),
        stop("final summary", usage(Some(final_input), Some(7))),
    ]);
    f.run(&f.agent(&backend), "first prompt");
}

#[test]
fn a_compaction_that_rewrites_the_prefix_invalidates_the_baseline() {
    let f = fixture("baseline-compaction");
    for call in ["c1", "c2", "c3"] {
        narrated_parent(&f, call, 20_100);
    }
    let backend = Scripted::new(vec![stop("again", usage(Some(5_000), Some(5)))]);
    let agent = f.agent(&backend).with_checkpoint_request();
    let run = f.run(&agent, "second prompt");
    let calls = calls(&run);
    // The first call wrote the summary.
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].request_token_estimate, neutral(&calls[1]));
    assert!(calls[1].request_token_estimate < 20_000);
}

#[test]
fn a_compaction_probe_that_changes_nothing_keeps_the_baseline() {
    let f = fixture("baseline-noop-compaction");
    let parent = Scripted::new(vec![stop("only summary", usage(Some(20_000), Some(7)))]);
    f.run(&f.agent(&parent), "first prompt");
    let backend = Scripted::new(vec![stop("again", usage(Some(20_100), Some(5)))]);
    let agent = f.agent(&backend).with_checkpoint_request();
    let run = f.run(&agent, "second prompt");
    assert!(extends(estimates(&run)[0], 20_007), "{:?}", estimates(&run));
}

#[test]
fn local_pressure_refusal_compacts_then_resends_from_a_fresh_estimate() {
    let f = fixture("baseline-pressure").limited(40_000, 1_000);
    narrated_parent(&f, "c1", 35_000);
    let backend = f.backend(vec![stop("again", usage(Some(5_000), Some(5)))]);
    let agent = f.agent(&backend);
    let run = f.run(&agent, "second prompt");
    // The anchored estimate (35,007 reported, the margin the parent learned, and 1,000
    // reserved) does not fit 40,000, so the opening call is refused before the backend
    // sees it. Compaction rewrites the prefix, the baseline no longer applies, and the
    // neutral estimate with the same margin fits.
    assert_eq!(backend.request_calls(), 1);
    let calls = calls(&run);
    assert_eq!(calls.len(), 3, "the refusal, the summary and the resend");
    assert!(calls[0].request_token_estimate >= 35_007, "{calls:?}");
    assert_ne!(calls[0].outcome, "completed");
    assert!(calls[0].reported_input_tokens.is_none());
    assert_eq!(calls[2].request_token_estimate, neutral(&calls[2]));
    assert_eq!(calls[2].outcome, "completed");
}

#[test]
fn refusal_names_the_calibrated_limit_and_never_reaches_the_backend() {
    let f = fixture("baseline-refusal").limited(40_000, 1_000);
    let parent = f.backend(vec![stop("answer", usage(Some(35_000), Some(7)))]);
    f.run(&f.agent(&parent), "first prompt");
    let backend = f.backend(vec![]);
    let agent = f.agent(&backend);
    let error = agent
        .run(&f.store, &f.reserve(None, "second prompt"))
        .unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("calibrated"), "{}", error.message);
    assert_eq!(backend.request_calls(), 0);
}

#[test]
fn an_association_that_cannot_be_proven_estimates_from_neutral_content() {
    let f = fixture("baseline-unproven");
    let first = f.reserve(None, "first prompt");
    use crate::log_fixture::Fixture;
    let mut reply = stop("answer", usage(Some(20_000), Some(7)));
    f.store.admit(&first, &mut reply).unwrap();
    let telemetry = crate::telemetry::Telemetry {
        model_calls: 2,
        rounds: vec![Default::default(), Default::default()],
        ..Default::default()
    };
    f.store.finalize(&first, "answer", &telemetry).unwrap();
    let backend = Scripted::new(vec![stop("again", usage(Some(20_100), Some(5)))]);
    let run = f.run(&f.agent(&backend), "second prompt");
    let calls = calls(&run);
    assert_eq!(calls[0].request_token_estimate, neutral(&calls[0]));
    assert!(calls[0].request_token_estimate < 20_000);
}

#[test]
fn a_rejected_truncation_does_not_become_the_baseline() {
    let f = fixture("baseline-truncated");
    let truncated = LlmResult {
        finish_reason: Some(FinishReason::Length),
        ..stop("cut off", usage(Some(40_000), Some(100)))
    };
    let backend = Scripted::new(vec![
        truncated,
        stop("complete", usage(Some(20_000), Some(7))),
    ]);
    let run = f.run(&f.agent(&backend), "first prompt");
    let calls = calls(&run);
    // The re-issue extends nothing from the discarded reply.
    assert_eq!(calls[1].request_token_estimate, neutral(&calls[1]));
    // The restart association follows the admitted re-issue, not the rejected send.
    let next = Scripted::new(vec![stop("again", usage(Some(20_100), Some(5)))]);
    let second = f.run(&f.agent(&next), "second prompt");
    assert!(
        extends(estimates(&second)[0], 20_007),
        "{:?}",
        estimates(&second)
    );
}

#[test]
fn a_server_context_rejection_is_returned_after_admission() {
    struct Rejecting(Arc<Scripted>);
    impl ChatBackend for Rejecting {
        fn request<'a>(
            &'a self,
            requests: &'a [serdes_ai::core::ModelRequest],
            _: &'a [crate::tools::ToolSpec],
        ) -> crate::adapter::ModelFuture<'a> {
            Box::pin(async move {
                self.0.sent.lock().unwrap().push(requests.len());
                Err("Model context length exceeded (1 tokens maximum, 2 requested)".into())
            })
        }
        fn request_calls(&self) -> usize {
            self.0.request_calls()
        }
    }
    let f = fixture("baseline-server-rejection");
    narrated_parent(&f, "c1", 20_100);
    let backend = Scripted::new(vec![]);
    let agent = CodingAgent::with_backend(
        Box::new(Rejecting(backend.clone())),
        f.cwd.path().into(),
        false,
    );
    let error = agent
        .run(&f.store, &f.reserve(None, "second prompt"))
        .unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(backend.request_calls(), 1);
}
