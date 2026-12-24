//! Over-limit recovery verdict tests: compaction once, terminal failure twice.

mod accounting;
mod assistant_framing;
mod boundaries;
mod diagnostics;
mod effective_compaction;
mod epochs;
mod findings;
mod summaries;

use super::tests::shared_config_home;
use super::*;
use crate::adapter::{ChatBackend, LlmResult, LlmUsage};
use crate::session::{SessionId, SessionStore};
use crate::tools::ToolSpec;
use serdes_ai::core::FinishReason;
use std::sync::Mutex;

/// Scripted provider failures plus optional request capture for over-limit recovery.
struct RecoveryBackend {
    replies: Mutex<std::collections::VecDeque<Result<LlmResult, String>>>,
    requests: Mutex<Vec<Vec<serdes_ai::core::ModelRequest>>>,
    /// Compression calls, answered with `summary` and kept out of `requests`.
    summary_calls: Mutex<Vec<Vec<serdes_ai::core::ModelRequest>>>,
    summary: Result<String, String>,
}
impl RecoveryBackend {
    fn new(replies: Vec<Result<LlmResult, String>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            requests: Mutex::new(Vec::new()),
            summary_calls: Mutex::new(Vec::new()),
            summary: Ok("scripted summary".into()),
        }
    }
}
impl ChatBackend for RecoveryBackend {
    fn request<'a>(
        &'a self,
        requests: &'a [serdes_ai::core::ModelRequest],
        _: &'a [ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        Box::pin(async move {
            if compression::is_summary_call(requests) {
                self.summary_calls.lock().unwrap().push(requests.to_vec());
                let text = self.summary.clone()?;
                return Ok(LlmResult {
                    text,
                    ..stop_reply()
                });
            }
            self.requests.lock().unwrap().push(requests.to_vec());
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .unwrap()
                .map_err(Into::into)
        })
    }
    fn request_calls(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}
impl ChatBackend for std::sync::Arc<RecoveryBackend> {
    fn request<'a>(
        &'a self,
        requests: &'a [serdes_ai::core::ModelRequest],
        tools: &'a [ToolSpec],
    ) -> crate::adapter::ModelFuture<'a> {
        Box::pin(async move { (**self).request(requests, tools).await })
    }
    fn request_calls(&self) -> usize {
        (**self).request_calls()
    }
}
fn stop_reply() -> LlmResult {
    LlmResult {
        continuation: None,
        thinking: String::new(),
        text: "done".into(),
        calls: Vec::new(),
        finish_reason: Some(FinishReason::Stop),
        usage: LlmUsage::default(),
    }
}
fn recovery_store_with_prompt(
    name: &str,
    prompt: &str,
) -> (tempfile::TempDir, SessionStore, ReservedRequest) {
    let cwd = tempfile::tempdir().unwrap();
    let _config = shared_config_home();
    let store = SessionStore::load(&SessionId::parse(name).unwrap()).unwrap();
    let reserved = store.start_request(None, None, prompt, cwd.path()).unwrap();
    (cwd, store, reserved)
}
fn store_at(name: &str) -> (tempfile::TempDir, SessionStore) {
    let cwd = tempfile::tempdir().unwrap();
    let _config = shared_config_home();
    let store = SessionStore::load(&SessionId::parse(name).unwrap()).unwrap();
    (cwd, store)
}

pub(super) fn completed_history_rounds(summary: &str, rounds: &[RoundRecord]) -> Vec<RoundRecord> {
    let mut completed = rounds.to_vec();
    let ends_with_summary = completed
        .last()
        .is_some_and(|round| round.calls.is_empty() && round.assistant == summary);
    if !ends_with_summary {
        completed.push(RoundRecord {
            thinking: String::new(),
            continuation: None,
            assistant: summary.to_string(),
            calls: Vec::new(),
        });
    }
    completed
}

fn reserve_after_prior(
    cwd: &tempfile::TempDir,
    store: &SessionStore,
    prior_prompt: &str,
    prompt: &str,
    summary: &str,
    rounds: &[RoundRecord],
) -> ReservedRequest {
    let prior = store
        .start_request(None, None, prior_prompt, cwd.path())
        .unwrap();
    let completed = completed_history_rounds(summary, rounds);
    for (index, round) in completed.iter().enumerate() {
        if index > 0 && completed[index - 1].calls.is_empty() {
            store.follow_up(&prior, &final_summary_request()).unwrap();
        }
        store.publish(&prior, std::slice::from_ref(round)).unwrap();
    }
    store
        .finalize(&prior, summary, &Default::default())
        .unwrap();
    store.start_request(None, None, prompt, cwd.path()).unwrap()
}

fn recovery_store_with_prior(
    name: &str,
    prompt: &str,
    summary: &str,
    rounds: &[RoundRecord],
) -> (tempfile::TempDir, SessionStore, ReservedRequest) {
    let (cwd, store) = store_at(name);
    let reserved = reserve_after_prior(&cwd, &store, "prior prompt", prompt, summary, rounds);
    (cwd, store, reserved)
}

pub(super) fn recovery_store(name: &str) -> (tempfile::TempDir, SessionStore, ReservedRequest) {
    recovery_store_with_prompt(name, "current prompt verbatim")
}

#[test]
fn over_limit_preflight_compacts_once_and_proceeds() {
    let (cwd, store, reserved) = recovery_store_with_prior(
        "over-preflight",
        "current prompt verbatim",
        "Prior work completed, routing preserved",
        &[RoundRecord {
            thinking: "prior reasoning".into(),
            continuation: None,
            assistant: "x".repeat(20_000),
            calls: Vec::new(),
        }],
    );
    let backend = std::sync::Arc::new(RecoveryBackend::new(vec![Ok(stop_reply())]));
    let agent =
        CodingAgent::with_backend(Box::new(backend.clone()), cwd.path().to_path_buf(), false)
            .with_context_limit(Some(10_000));
    assert_eq!(agent.run(&store, &reserved).unwrap().status, "ok");
    assert_eq!(agent.model_calls(), 1);
    let captured = backend.requests.lock().unwrap();
    assert!(serde_json::to_string(captured.last().unwrap())
        .unwrap()
        .contains("current prompt verbatim"));
}

#[test]
fn over_limit_provider_verdict_is_returned_without_compaction_or_replay() {
    let (cwd, store, reserved) = recovery_store_with_prior(
        "over-provider",
        "current prompt verbatim",
        "Full completed summary retained",
        &[compactable_round()],
    );
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![
            Err("Model context length exceeded (1 tokens maximum, 2 requested)".into()),
            Ok(stop_reply()),
        ])),
        cwd.path().to_path_buf(),
        false,
    );
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("not compacted or resent"));
    assert_eq!(agent.model_calls(), 1);
}

#[test]
fn over_limit_twice_fails_naming_both_attempts() {
    let prompt = "x".repeat(100_000);
    let (cwd, store, reserved) = recovery_store_with_prompt("over-twice", &prompt);
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![Ok(stop_reply())])),
        cwd.path().to_path_buf(),
        false,
    )
    .with_context_limit(Some(10_000));
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert!(error.message.contains("estimated request would be "));
    assert!(error.message.contains("still "));
}

#[test]
fn unrelated_provider_error_untouched() {
    let (cwd, store, reserved) = recovery_store("provider-unrelated");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![Err(
            "Model request rate limited (no retry delay supplied)".into(),
        )])),
        cwd.path().to_path_buf(),
        false,
    );
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(agent.model_calls(), 1);
    assert_eq!(error.key, "model");
    assert!(!error.message.contains("context length exceeded"));
}

pub(super) fn compactable_round() -> RoundRecord {
    RoundRecord {
        thinking: "prior reasoning".into(),
        continuation: None,
        assistant: "narration".repeat(400),
        calls: vec![],
    }
}

#[test]
fn unchanged_provider_rejection_is_not_replayed() {
    let (cwd, store, reserved) = recovery_store("provider-unchanged");
    let agent = CodingAgent::with_backend(
        Box::new(RecoveryBackend::new(vec![Err(
            "Model context length exceeded (1 tokens maximum, 2 requested)".into(),
        )])),
        cwd.path().to_path_buf(),
        false,
    );
    let error = agent.run(&store, &reserved).unwrap_err();
    assert_eq!(error.key, "context-limit");
    assert_eq!(agent.model_calls(), 1);
    assert!(error.message.contains("not compacted or resent"));
}

fn quoted_payload(part: &serdes_ai::core::ToolReturnPart) -> String {
    let envelope: crate::context_kernel::security::EnvironmentEnvelope = serde_json::from_value(
        part.content
            .as_json()
            .expect("task returns must be quoted JSON")
            .clone(),
    )
    .unwrap();
    assert!(envelope.valid());
    envelope.quoted_data
}

#[cfg(test)]
use crate::log_fixture::Fixture;
