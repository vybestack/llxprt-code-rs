//! One execution clock and executor for a live turn, shared by every provider call.
//! Setup (including credential lookup and session reservation) precedes this boundary.

use super::*;
use tokio::time::Instant;

/// Longest teardown waits for spawned work after a turn ends. Blocking-pool jobs
/// that cannot be cancelled (OS DNS resolution inside the transport) finish
/// detached past this bound instead of delaying the terminal envelope.
const RUNTIME_SHUTDOWN_BOUND: std::time::Duration = std::time::Duration::from_millis(250);

/// A replay never constructs this state. Dropping a timed-out request cancels its
/// transport before the caller persists failure. Teardown also cancels any reader
/// tasks spawned by the transport on this executor; shutdown is bounded, so
/// live previews never extend a lease.
///
/// Provisional preview plumbing for one turn. Only incremental routes
/// install a sink.
pub(super) struct PreviewState {
    sink: std::sync::Arc<std::sync::Mutex<crate::preview::PreviewSink>>,
}

impl PreviewState {
    fn new(secrets: Vec<String>) -> Self {
        Self {
            sink: std::sync::Arc::new(std::sync::Mutex::new(crate::preview::PreviewSink::new(
                secrets,
            ))),
        }
    }
}
/// blocking-pool work that cannot be cancelled (an OS DNS lookup) finishes
/// detached instead of delaying the terminal envelope.
pub(super) struct Turn<'a> {
    agent: &'a CodingAgent,
    /// The child journal and reservation after a pressure rollover in this turn.
    pub(super) promoted: std::cell::RefCell<Option<ReservedRequest>>,
    pub(super) checkpoint_pending:
        std::cell::Cell<Option<crate::context_policy::cache::CutTrigger>>,
    pub(super) calibration: std::cell::RefCell<Vec<request_budget::calibration::Observation>>,
    /// The last accepted reply later requests extend, if one is provably matched.
    pub(super) baseline: std::cell::RefCell<Option<request_budget::baseline::Baseline>>,
    /// The resumed branch's reply has been looked up once for this turn.
    pub(super) baseline_restored: std::cell::Cell<bool>,
    // Rebuilding a message changes its timestamp and invalidates the stored request hash.
    pub(super) admitted_message: std::cell::RefCell<Option<ModelRequest>>,
    pub(super) latest_usage: std::cell::Cell<request_budget::baseline::ReportedUsage>,
    pub(super) observations: std::cell::RefCell<crate::telemetry::Telemetry>,
    pub(super) telemetry_round: std::cell::Cell<usize>,
    pub(super) telemetry_attempt: std::cell::Cell<u64>,
    pub(super) started: Instant,
    pub(super) deadline: Option<Instant>,
    pub(super) retry_attempts: std::cell::Cell<u64>,
    pub(super) runtime: Option<tokio::runtime::Runtime>,
    pub(super) preview: std::cell::RefCell<Option<PreviewState>>,
}

impl std::ops::Deref for Turn<'_> {
    type Target = CodingAgent;

    fn deref(&self) -> &Self::Target {
        self.agent
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_BOUND);
        }
    }
}

/// Blocking workers for one turn: the request body producer and DNS resolution. A turn
/// sends one request at a time, and a cancelled producer exits as soon as it wakes, so
/// a small fixed pool is enough and bounds what an abandoned producer can hold.
const BLOCKING_WORKERS: usize = 8;

impl<'a> Turn<'a> {
    pub(super) fn new(agent: &'a CodingAgent) -> Result<Self, AgentError> {
        let started = Instant::now();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(BLOCKING_WORKERS)
            .build()
            .map_err(|error| {
                AgentError::new(
                    crate::envelope::Code::Model,
                    "runtime",
                    format!("runtime: {error}"),
                )
            })?;
        let deadline = match agent.turn_time_budget {
            Some(budget) => match started.checked_add(budget) {
                Some(deadline) => Some(deadline),
                None => {
                    return Err(AgentError::new(
                        crate::envelope::Code::Usage,
                        "turn-time",
                        format!(
                            "--turn-time ({}s) is too large to represent as a turn deadline",
                            budget.as_secs()
                        ),
                    ));
                }
            },
            None => None,
        };
        Ok(Self {
            agent,
            promoted: Default::default(),
            checkpoint_pending: Default::default(),
            calibration: Default::default(),
            baseline: Default::default(),
            baseline_restored: Default::default(),
            admitted_message: Default::default(),
            latest_usage: Default::default(),
            observations: Default::default(),
            telemetry_round: std::cell::Cell::new(1),
            telemetry_attempt: std::cell::Cell::new(0),
            started,
            deadline,
            runtime: Some(runtime),
            retry_attempts: std::cell::Cell::new(0),
            preview: std::cell::RefCell::new(None),
        })
    }

    pub(super) fn check_time_limit(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
    ) -> Result<(), AgentError> {
        if crate::cli::jsonl::cancelled()
            || self
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
        {
            return Err(self.time_exhausted(store, reserved, rounds));
        }
        Ok(())
    }

    pub(super) fn time_exhausted(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        rounds: &[RoundRecord],
    ) -> AgentError {
        if crate::cli::jsonl::cancelled() {
            return AgentError::new(crate::envelope::Code::Turn, "cancelled", "turn cancelled");
        }
        self.dead_coded(
            store,
            reserved,
            crate::envelope::Code::Turn,
            "turn-time-exhausted",
            &format!(
                "turn time budget ({}s) exceeded; raise --turn-time or pass 0 to disable",
                self.turn_time_budget
                    .expect("deadline requires a budget")
                    .as_secs()
            ),
            rounds,
        )
    }

    pub(super) fn retry_delay(&self, delay: std::time::Duration) -> Result<(), RoundFailure> {
        self.runtime
            .as_ref()
            .expect("turn runtime")
            .block_on(crate::cli::jsonl::interruptible(
                async {
                    match self.deadline {
                        Some(deadline) => {
                            tokio::time::timeout_at(deadline, tokio::time::sleep(delay))
                                .await
                                .map_err(|_| RoundFailure::TurnTime)
                        }
                        None => {
                            tokio::time::sleep(delay).await;
                            Ok(())
                        }
                    }
                },
                RoundFailure::TurnTime,
            ))
    }

    pub(super) fn round_once(
        &self,
        store: &SessionStore,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        basis: &request_budget::baseline::SendBasis,
    ) -> Result<LlmResult, RoundFailure> {
        let before = self.profiler.as_ref().map(|_| store.io());
        let result = self.observed_round(requests, tools, reattempt, basis);
        if let (Some(profile), Some(before)) = (&self.profiler, before) {
            profile.provider_wait(before, store.io());
        }
        result
    }

    /// Install a preview sink only for incremental routes. Each releasable fragment
    /// is written once, from inside the stream fold.
    pub(super) fn install_preview_sink(&self, turn: u32, round: usize) {
        if matches!(
            self.backend.streaming_capability(),
            crate::preview::Capability::Incremental
        ) {
            // A fresh sink per round: a retry must not inherit a
            // previous try's buffered text.
            let state = PreviewState::new(self.secrets.clone());
            self.backend.set_preview_sink(state.sink.clone());
            *self.preview.borrow_mut() = Some(state);
            let secrets = self.secrets.clone();
            let emitter = self.emitter.clone();
            let live: std::sync::Arc<dyn Fn(&crate::preview::PreviewEvent) + Send + Sync> =
                std::sync::Arc::new(move |event: &crate::preview::PreviewEvent| {
                    let emitter = emitter.lock().expect("transcript mutex poisoned");
                    let _ = emitter.preview(turn, round, event, &secrets);
                });
            self.backend.set_live_preview(live);
        }
    }

    pub(super) fn reset_preview_sink(&self, turn: u32, round: usize) {
        if let Some(state) = self.preview.borrow().as_ref() {
            state.sink.lock().expect("preview mutex poisoned").reset();
            let _ = self
                .emitter
                .lock()
                .expect("transcript mutex poisoned")
                .preview_reset(turn, round);
        }
    }

    pub(super) fn commit_preview_sink(&self, turn: u32, round: usize) {
        if let Some(state) = self.preview.borrow().as_ref() {
            state.sink.lock().expect("preview mutex poisoned").reset();
            let _ = self
                .emitter
                .lock()
                .expect("transcript mutex poisoned")
                .preview_commit(turn, round);
        }
    }

    pub(super) fn round_once_inner(
        &self,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        collector: &serdes_ai::models::telemetry::Collector,
    ) -> Result<LlmResult, RoundFailure> {
        self.send_on(&*self.backend, requests, tools, reattempt, collector)
    }

    /// Send on `backend` under the turn's clock: its own model, or the summary model.
    pub(super) fn send_on(
        &self,
        backend: &dyn ChatBackend,
        requests: &SendView<'_>,
        tools: &[crate::tools::ToolSpec],
        reattempt: bool,
        collector: &serdes_ai::models::telemetry::Collector,
    ) -> Result<LlmResult, RoundFailure> {
        let result = self
            .runtime
            .as_ref()
            .expect("the turn runtime outlives every provider round")
            .block_on(crate::cli::jsonl::interruptible(
                async {
                    if self
                        .deadline
                        .is_some_and(|deadline| Instant::now() >= deadline)
                    {
                        return Err(RoundFailure::TurnTime);
                    }
                    if reattempt {
                        self.retry_attempts.set(self.retry_attempts.get() + 1);
                    }
                    let request = collector.scope(async {
                        match requests {
                            SendView::Resident(history) => {
                                backend.request_shared(history, tools).await
                            }
                            SendView::Saved(feed) => {
                                let feed: std::sync::Arc<
                                    dyn serdes_ai::models::history::RecordFeed,
                                > = (*feed).clone();
                                backend.request_records(feed, tools).await
                            }
                        }
                    });
                    match self.deadline {
                        Some(deadline) => tokio::time::timeout_at(deadline, request)
                            .await
                            .map_err(|_| RoundFailure::TurnTime),
                        None => Ok(request.await),
                    }
                },
                RoundFailure::TurnTime,
            ))?
            .map_err(|error| {
                if let Some(events) = backend.stream_interruption() {
                    return RoundFailure::StreamInterrupted(events);
                }
                match error {
                    crate::adapter::BackendError::Transport(failure) => {
                        RoundFailure::ModelTransport(failure)
                    }
                    crate::adapter::BackendError::Message(message) => RoundFailure::Model(message),
                    crate::adapter::BackendError::ProtocolUnsupported(message) => {
                        RoundFailure::ProtocolUnsupported(message)
                    }
                    crate::adapter::BackendError::RequestBound { limit } => {
                        RoundFailure::RequestBound { limit }
                    }
                }
            })?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
