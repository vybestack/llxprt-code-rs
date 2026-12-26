//! The coding-agent loop: system prompt, materialized branch history, tool-call
//! execution, and the bounded read/edit/test cycle. Each process `run` drives one turn
//! and persists a transcript for it. The llxprt profile key stays in the adapter
//! and is never logged or persisted.
//!
//! Before every model call the selected branch's history is materialized: the system
//! prompt, each prior user prompt, the assistant text and its tool calls with preserved
//! ids and raw args, the matching tool returns, and the final assistant response. The
//! current turn's prompt follows. Sibling branches are never mixed in (the store only
//! returns the selected lineage).
//!
//! The loop inspects `finish_reason` after every round. Only allowed completion
//! reasons succeed; `length`/`content_filter`/`error`/unknown terminally fail and
//! are persisted. //! Empty/duplicate ids, non-object arguments, and the exact tool-call budget are
//! validated before any side effect; unknown or disabled tools return charged failures.
//! Malformed argument JSON is a hard error, not a normalized `{}` that could execute.

#[cfg(test)]
use crate::adapter::persisted_round_requests;
use crate::adapter::{
    assistant_request, make_adapter, system_request, user_request, ChatBackend, LlmResult, ToolCall,
};
use crate::model::ModelConfig;
use crate::session::{ReservedRequest, RoundRecord, SessionStore};
use serde_json::Value as JsonValue;
use serdes_ai::core::ModelRequest;

mod compression;
pub(crate) use compression::Summarizer;
mod deadline;
mod gateway;
mod provider_recovery;
mod provider_validation;
mod rate_limit;
mod rollover;
mod send_projection;
mod stream_retry;
mod telemetry;
mod turn_caps;
use deadline::Turn;
mod finish;
mod in_flight;
mod over_limit;
pub use finish::finish_check;

// Compatibility alias retained while route construction remains owned by the adapter.
pub use crate::adapter::chat_route;

pub use crate::limits::{
    prompt_digest, validate_timeout, MAX_RESPONSE_BYTES, MAX_TOOL_CALL_ID_BYTES,
    MAX_TOOL_NAME_BYTES, MAX_TURN_ARGS_BYTES, MAX_TURN_ASSISTANT_BYTES, MAX_TURN_OUTPUT_BYTES,
    MAX_TURN_ROUNDS, REQUEST_TIMEOUT_LIMIT_SECONDS,
};
/// Bounded framing overhead (bytes) folded into the conservative preflight estimate for
/// the **complete** outgoing request on top of the message parts. The value stays
/// published from the root module ([`crate::agent`]) for phase 1 consumers.
pub use request_budget::REQUEST_FIXED_OVERHEAD_BYTES;
pub use request_budget::{
    context_exceeded_message, estimate_history_bytes, estimate_request_bytes, history_needs_check,
    history_within, materialization_budget, round_budget_exceeded, turn_args_bytes,
    PER_PART_OVERHEAD_BYTES, PER_REQUEST_OVERHEAD_BYTES,
};

pub(crate) mod context_projection;
pub(crate) mod malformed_tool_call;
mod memory;
mod one_command;
pub mod request_budget;
mod summary;
mod tool_round;
mod tool_validation;
pub use crate::tools::known_tool;
use tool_validation::validate_calls;

/// Stable error key and terminal outcome for malformed tool-call syntax (issue 146)
/// or an invalid provider tool-name field after one corrective reissue (issue 310).
pub const MALFORMED_TOOL_CALL_KEY: &str = "malformed_tool_call";
/// Terminal outcome for a first-completion output truncation whose one bounded re-issue
/// also truncated (issue 153). The failure keeps the `finish-reason` error key and its
/// remediation text; this verdict marks the retry as exhausted.
pub const TRUNCATED_OUTPUT_RETRIED_KEY: &str = "truncated_output_retried";
pub use self::tool_round::parse_object_args;
mod truncation;
pub use truncation::is_output_truncation;

/// Result of a completed turn (either live or replayed).
#[derive(Debug, Clone)]
pub struct CompletedRun {
    /// Observations for this invocation, absent before a turn exists.
    pub telemetry: Option<Box<crate::telemetry::Telemetry>>,
    pub turn: u32,
    pub attempt: u32,
    pub branch_id: String,
    pub summary: String,
    pub tool_count: usize,
    /// The budget this run declared: `None` = unlimited. Serialized as -1 in
    /// the envelope so consumers can require the field.
    pub declared_tool_calls: Option<usize>,
    /// True when the turn hit its tool-call budget: excess calls were refused
    /// and the summary came from the forced final round.
    pub budget_exhausted: bool,
    /// Consecutive trailing assistant rounds of this attempt that parsed to zero tool
    /// calls, including the final summary round. A healthy wrap-up ends on 1.
    pub zero_call_tail: u64,
    /// Terminal outcome the run itself declared (issue 146): a zero-call reply whose
    /// text structurally resembles tool-call syntax. `None` leaves the context
    /// runtime's own verdict ([`crate::context_policy`]) in place.
    pub terminal_outcome: Option<&'static str>,
    pub prompt_digest: String,
    pub status: String,
    pub branch: bool,
    pub replayed: bool,
    /// Transport reattempts actually issued during this invocation (zero on replay).
    pub retry_attempts: u64,
}

/// Resolved per-run output caps (issue 77). Defined in [`crate::envelope`] beside the
/// wire field that carries it and re-exported here for its established path.
pub use crate::envelope::OutputCaps;

/// The headless agent: drives the turn loop using a [`ChatBackend`].
pub struct CodingAgent {
    backend: std::sync::Arc<dyn ChatBackend>,
    cwd: std::path::PathBuf,
    workspace: crate::tools::WorkspaceCap,
    /// The resolved per-prompt tool-call budget: `None` = unlimited, `Some(n)` =
    /// `n` calls. Constructors start at the 16-call default; the CLI resolves
    /// CLI-over-profile and overrides via [`Self::with_max_tool_calls`].
    pub max_tool_calls: Option<usize>,

    /// Wall-clock budget for one prompt turn. `None` (the default) means no
    /// time limit; set from the CLI `--turn-time` flag.
    turn_time_budget: Option<std::time::Duration>,
    /// Resolved shell timeout policy from the profile. Every command receives the
    /// configured default and remains capped by the finite configured maximum.
    /// Resolved output caps (issue 77): per-result shell/tool caps and the live
    /// per-turn tool-output bound. Defaults until the resolver overrides them.
    output_caps: OutputCaps,
    /// Digest admission floor handed to every read so a re-fetch recipe can name a
    /// window that stays under it (issue 125).
    digest_size_floor: usize,

    /// Outbound model-request timeout. `None` (the default) means the backend's
    /// own default applies.
    request_timeout: Option<std::time::Duration>,
    max_rounds: usize,
    unattended: bool,
    allow_shell: bool,
    /// Discussion policy: `true` advertises no tools and refuses every call.
    tools_disabled: bool,
    secrets: Vec<String>,
    /// Profile prompt-notes passed to the system prompt (reasoning effort wording).
    pub prompt_notes: Option<String>,
    /// The profile's estimated context budget for materialized history.
    pub context_limit: Option<u64>,
    checkpoint_requested: bool,
    compression: compression::Compression,
    pub shell_timeouts: crate::tools::ShellTimeoutPolicy,
    emitter: std::sync::Arc<std::sync::Mutex<crate::transcript::Emitter>>,
    profiler: Option<crate::memory_profile::Profiler>,
    cache_output: Option<crate::cache_output::Output>,
    /// Container selection for this agent, if any. `None` is the local
    /// path: no registry, lease, helper, or runtime access.
    container: Option<ContainerSelection>,
    /// Live attachment for the current turn, if attached.
    container_attachment: std::cell::RefCell<Option<container::WorkerAttachment>>,
}

/// A live container turn: the pinned registry record and its held lease.
#[derive(Clone)]
struct ContainerSelection {
    record: container::RegistryRecord,
    lease: std::sync::Arc<container::Lease>,
}

impl CodingAgent {
    /// Run this agent's tools in the leased environment. Shell stays
    /// enabled only when both the host flag and the grant allow it.
    pub(crate) fn with_container(
        mut self,
        record: container::RegistryRecord,
        lease: std::sync::Arc<container::Lease>,
    ) -> CodingAgent {
        self.allow_shell &= record.grants.iter().any(|g| g == "run_shell_command");
        self.container = Some(ContainerSelection { record, lease });
        self
    }

    /// Tool specs for advertisement: host policy intersected with
    /// container grants when a container is selected.
    pub(crate) fn advertised_tools(&self) -> Vec<crate::tools::ToolSpec> {
        if self.tools_disabled {
            return Vec::new();
        }
        match &self.container {
            Some(selection) => {
                container::effective_specs(self.allow_shell, &selection.record.grants)
            }
            None => crate::tools::tool_specs(self.allow_shell),
        }
    }

    /// Guest cwd shown to the model in container mode.
    fn prompt_cwd(&self) -> &std::path::Path {
        match self.container {
            Some(_) => std::path::Path::new("/workspace"),
            None => &self.cwd,
        }
    }
}

pub mod container;
mod emission;
mod history;
use history::{History, SendView};
mod error;
pub use error::AgentError;
mod helpers;
use crate::transport::TransportFailure;
pub(crate) use helpers::budget_notice;
use helpers::{
    final_summary_request, is_runtime_prompt, refuse_over_budget, split_over_budget,
    tool_call_record,
};
mod config;
pub(crate) use config::agent_prompt;
pub use config::{coding_system_prompt, round_limit_message};

struct TurnUsage {
    assistant_bytes: usize,
    args_bytes: usize,
    output_bytes: usize,
    total_calls: usize,
}

struct AttemptState {
    requests: History,
    rounds: Vec<RoundRecord>,
    // Some is the unassembled provider reply. Taking it transfers ownership to requests;
    // None means the answered tool batch is already assembled (including refusals).
    current: Option<LlmResult>,
    ids: std::collections::HashSet<String>,
    usage: TurnUsage,
    budget_exhausted: bool,
}

impl CodingAgent {
    /// Validate the per-request timeout before constructing the SerdesAI adapter.
    pub fn new(
        config: &ModelConfig,
        cwd: &std::path::Path,
        allow_shell: bool,
    ) -> Result<CodingAgent, crate::adapter::ModelErrorAdapter> {
        validate_timeout(config.timeout).map_err(|m| crate::adapter::ModelErrorAdapter {
            key: "request-timeout",
            message: m,
            code: crate::envelope::Code::Config,
        })?;
        let workspace = crate::tools::WorkspaceCap::open(cwd).map_err(|message| {
            crate::adapter::ModelErrorAdapter {
                key: "workspace",
                message,
                code: crate::envelope::Code::Config,
            }
        })?;
        let adapter = make_adapter(config)?;
        Ok(CodingAgent {
            backend: std::sync::Arc::new(adapter),
            cwd: cwd.to_path_buf(),
            workspace,
            max_tool_calls: None,
            turn_time_budget: None,
            output_caps: OutputCaps::default(),
            digest_size_floor: crate::context_ingress::filter::DEFAULT_DIGEST_SIZE_FLOOR,
            request_timeout: None,
            max_rounds: MAX_TURN_ROUNDS,
            unattended: false,
            allow_shell,
            tools_disabled: false,
            secrets: config.secret_values(),
            prompt_notes: None,
            shell_timeouts: crate::tools::ShellTimeoutPolicy::default(),
            context_limit: config.context_limit,
            checkpoint_requested: false,
            compression: Default::default(),
            emitter: Default::default(),
            profiler: None,
            cache_output: None,
            container: None,
            container_attachment: Default::default(),
        })
    }

    pub(crate) fn new_with_backend(
        backend: Box<dyn ChatBackend>,
        cwd: &std::path::Path,
        allow_shell: bool,
    ) -> Result<CodingAgent, crate::adapter::ModelErrorAdapter> {
        let workspace = crate::tools::WorkspaceCap::open(cwd).map_err(|message| {
            crate::adapter::ModelErrorAdapter {
                key: "workspace",
                message,
                code: crate::envelope::Code::Config,
            }
        })?;
        Ok(CodingAgent {
            backend: std::sync::Arc::from(backend),
            cwd: cwd.to_path_buf(),
            workspace,
            max_tool_calls: None,
            turn_time_budget: None,
            output_caps: OutputCaps::default(),
            digest_size_floor: crate::context_ingress::filter::DEFAULT_DIGEST_SIZE_FLOOR,
            request_timeout: None,
            max_rounds: MAX_TURN_ROUNDS,
            unattended: false,
            allow_shell,
            tools_disabled: false,
            secrets: Vec::new(),
            prompt_notes: None,
            shell_timeouts: crate::tools::ShellTimeoutPolicy::default(),
            context_limit: None,
            checkpoint_requested: false,
            compression: Default::default(),
            emitter: Default::default(),
            profiler: None,
            cache_output: None,
            container: None,
            container_attachment: Default::default(),
        })
    }

    /// Build an agent over an arbitrary backend (used by tests with a mock).
    pub fn with_backend(
        backend: Box<dyn ChatBackend>,
        cwd: std::path::PathBuf,
        allow_shell: bool,
    ) -> CodingAgent {
        let workspace = crate::tools::WorkspaceCap::open(&cwd)
            .expect("test backend workspace must be an existing directory");
        CodingAgent {
            backend: std::sync::Arc::from(backend),
            cwd,
            workspace,
            max_tool_calls: None,
            turn_time_budget: None,
            output_caps: OutputCaps::default(),
            digest_size_floor: crate::context_ingress::filter::DEFAULT_DIGEST_SIZE_FLOOR,
            request_timeout: None,
            max_rounds: MAX_TURN_ROUNDS,
            unattended: false,
            allow_shell,
            tools_disabled: false,
            secrets: Vec::new(),
            prompt_notes: None,
            shell_timeouts: crate::tools::ShellTimeoutPolicy::default(),
            context_limit: None,
            checkpoint_requested: false,
            compression: Default::default(),
            emitter: Default::default(),
            profiler: None,
            cache_output: None,
            container: None,
            container_attachment: Default::default(),
        }
    }

    /// Override the outbound model-request timeout (`None` = backend default).
    pub fn with_request_timeout(mut self, timeout: Option<std::time::Duration>) -> CodingAgent {
        self.request_timeout = timeout;
        self
    }

    /// Attach the optional process-memory event sink.
    pub fn with_profiler(
        mut self,
        profiler: Option<crate::memory_profile::Profiler>,
    ) -> CodingAgent {
        self.profiler = profiler;
        self
    }

    /// Attach the independent, explicitly requested cache-observation file.
    pub(crate) fn with_cache_output(mut self, output: Option<crate::cache_output::Output>) -> Self {
        self.cache_output = output;
        self
    }

    /// Attach explicit secret values this agent must scrub from provider error text before
    /// any CLI output, stderr, or session persistence. The values live only on this agent; there
    /// is no process-global secret state, so nothing can leak across requests or tests.
    pub fn with_secrets(mut self, secrets: Vec<String>) -> CodingAgent {
        self.secrets = secrets;
        self
    }

    /// Number of backend model calls this agent has made so far.
    pub fn model_calls(&self) -> usize {
        self.backend.request_calls()
    }

    fn system_prompt(&self) -> config::AgentPrompt {
        agent_prompt(
            self.prompt_cwd(),
            self.prompt_notes.as_deref().unwrap_or(""),
            self.allow_shell,
            if self.tools_disabled {
                Some(0)
            } else {
                self.max_tool_calls
            },
        )
    }

    pub(crate) fn system_message(&self) -> ModelRequest {
        system_request(&self.system_prompt().text)
    }

    #[cfg(test)]
    fn materialize_requests(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<Vec<ModelRequest>, crate::session::StoreError> {
        let mut requests = vec![self.system_message()];
        for (turn_index, history) in reserved.history.iter().enumerate() {
            requests.push(user_request(&history.read_prompt(store)?));
            let summary = history.read_summary(store)?;
            let mut summary_in_round = false;
            for ordinal in 0..history.round_count {
                let round = reserved.history.read_round(store, turn_index, ordinal)?;
                if !round.assistant.is_empty()
                    || !round.calls.is_empty()
                    || round.continuation.is_some()
                {
                    requests.extend(persisted_round_requests(&round));
                }
                summary_in_round |= round.assistant == summary;
            }
            if !summary.is_empty() && !summary_in_round {
                let summary = LlmResult {
                    continuation: None,
                    thinking: String::new(),
                    text: summary,
                    calls: Vec::new(),
                    finish_reason: None,
                    usage: Default::default(),
                };
                requests.push(assistant_request(&summary));
            }
        }
        requests.push(user_request(&reserved.prompt));
        Ok(requests)
    }

    fn replayed_run(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<CompletedRun, AgentError> {
        let mut tool_count = 0usize;
        let mut zero_call_tail = 0u64;
        for round in store.rounds(reserved).map_err(AgentError::from_store)? {
            tool_count += round.calls.iter().filter(|call| !call.refused).count();
            if round.calls.is_empty() {
                zero_call_tail = zero_call_tail.saturating_add(1);
            } else {
                zero_call_tail = 0;
            }
        }
        Ok(CompletedRun {
            telemetry: None,
            turn: reserved.turn,
            attempt: reserved.attempt,
            branch_id: reserved.branch_id.clone(),
            summary: reserved.summary.clone(),
            tool_count,
            prompt_digest: prompt_digest(&reserved.prompt),
            status: "ok".into(),
            branch: reserved.attempt > 1,
            declared_tool_calls: self.max_tool_calls,
            budget_exhausted: false,
            zero_call_tail,
            replayed: true,
            retry_attempts: 0,
            terminal_outcome: None,
        })
    }

    /// Drive the reserved branch and persist the final result. A `replay` reservation
    /// never talks to the backend. A `retry` reservation re-runs a previously failed
    /// prompt as a fresh attempt; it never reports ok on its own.
    pub fn run(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<CompletedRun, AgentError> {
        self.emitter
            .lock()
            .expect("transcript mutex poisoned")
            .reset();
        store
            .verify_workspace_identity(self.workspace.identity())
            .map_err(AgentError::from_store)?;
        self.profile_store(store, "session_read", 0, None)?;
        if reserved.replay {
            self.profile(
                "replay_resolved",
                crate::memory_profile::EventData {
                    branch_count: Some(1),
                    round_count: Some(reserved.round_count as u64),
                    ..Default::default()
                },
            )?;
            let mut run = self.replayed_run(store, reserved)?;
            let mut telemetry = crate::telemetry::Telemetry::default();
            store.observe_store(&mut telemetry);
            run.telemetry = Some(Box::new(telemetry));
            return Ok(run);
        }
        let turn = if self.unattended && !self.backend.provider_class().unattended() {
            Err(AgentError::new(
                crate::envelope::Code::Config,
                "provider-class",
                "provider class does not support unattended operation",
            ))
        } else {
            Turn::new(self)
        };
        match turn {
            Ok(turn) => {
                turn.observations.borrow_mut().materialized_history_bytes =
                    estimate_history_bytes(&reserved.history) as u64;
                turn.run_reserved(store, reserved)
            }
            Err(error) => {
                let mut telemetry = crate::telemetry::Telemetry::default();
                store.observe_store(&mut telemetry);
                self.close_run(store, reserved, Err(error), telemetry, None)
            }
        }
    }

    fn close_run(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        mut result: Result<CompletedRun, AgentError>,
        telemetry: crate::telemetry::Telemetry,
        elapsed: Option<std::time::Duration>,
    ) -> Result<CompletedRun, AgentError> {
        // No further append is legal on a poisoned log, even a failure close.
        let close = match &result {
            Ok(run) => store.finalize(reserved, &run.summary, &telemetry),
            Err(e) if e.envelope_code == Some("session-append-durability-unknown") => Ok(()),
            Err(e) => store.fail(
                reserved,
                &crate::redact::scrub_and_bound(&e.message, &self.secrets),
                &telemetry,
            ),
        };
        match close {
            Err(e) => result = Err(AgentError::from_store(e)),
            Ok(()) if result.is_ok() => {
                if let Err(error) =
                    self.profile_store(store, "session_written", telemetry.rounds.len(), elapsed)
                {
                    result = Err(error);
                }
            }
            Ok(()) => (),
        }
        match &mut result {
            Ok(run) => run.telemetry = Some(Box::new(telemetry)),
            Err(e) => e.telemetry = Some(Box::new(telemetry)),
        }
        result
    }
}
impl Turn<'_> {
    pub(super) fn run_reserved(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<CompletedRun, AgentError> {
        let result = self.run_live(store, reserved).map_err(|mut error| {
            error.retry_attempts = Some(self.retry_attempts.get());
            error
        });
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        self.close_run(
            store,
            reserved,
            result,
            self.snapshot_observations(store),
            Some(self.started.elapsed()),
        )
    }

    fn run_live(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
    ) -> Result<CompletedRun, AgentError> {
        self.restore_calibration(store)
            .map_err(AgentError::from_store)?;
        let mission = self.mission_command(store, reserved)?.map(str::to_owned);
        // Attach once, before any model request. Failure ends the turn
        // before dispatch; there is no local fallback.
        if let Some(selection) = &self.container {
            let attachment =
                container::WorkerAttachment::attach(&selection.lease, &selection.record)
                    .map_err(|e| self.container_failure(store, reserved, e))?;
            self.container_attachment.replace(Some(attachment));
        }
        let result = self.run_turn(store, reserved, mission);
        let Some(attachment) = self.container_attachment.take() else {
            return result;
        };
        // A failed turn keeps its own error; an unconfirmed close still
        // leaves the helper's quarantine marker behind.
        match (attachment.close(), result) {
            (Err(error), Ok(_)) => {
                let active = self.active(store, reserved);
                let (store, reserved) = active.pair();
                Err(self.container_failure(store, reserved, error))
            }
            (_, result) => result,
        }
    }

    fn container_failure(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        error: container::ContainerError,
    ) -> AgentError {
        self.dead_coded(
            store,
            reserved,
            error.envelope_code(),
            error.code(),
            &error.to_string(),
            &[],
        )
    }

    fn run_turn(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        mission: Option<String>,
    ) -> Result<CompletedRun, AgentError> {
        let requests = self.preflight_recovery(store, reserved)?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        self.profile(
            "requests_materialized",
            crate::memory_profile::EventData {
                branch_count: Some(1),
                round_count: Some(0),
                ..Default::default()
            },
        )?;
        let mut tools = self.advertised_tools();
        if mission.is_some() {
            tools.retain(|tool| tool.name == "run_shell_command");
        }
        let config = self
            .tools_config(self.allow_shell)
            .map_err(|error| self.dead(store, reserved, "workspace", &error, &[]))?;
        let mut attempt = self.resume_or_begin(store, reserved, requests, &tools)?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        if let Some(command) = mission {
            return self.run_one_command(store, reserved, &command, &config, attempt);
        }
        self.run_tool_rounds(store, reserved, &tools, &config, &mut attempt)?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        self.check_time_limit(store, reserved, &attempt.rounds)?;
        let summary = self.resolve_summary(store, reserved, &tools, &mut attempt)?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        self.complete_attempt(store, reserved, summary, attempt)
    }

    fn begin_attempt(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        mut requests: History,
        tools: &[crate::tools::ToolSpec],
    ) -> Result<AttemptState, AgentError> {
        self.check_request_budget(store, reserved, &requests, tools, &[])?;
        // A first completion cut by the output cap is re-issued once here, before any
        // round exists: the truncated bytes never join the request list or the transcript.
        let current = self.first_completion(store, reserved, &mut requests, tools)?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        self.check_finish(store, reserved, &current, &[])?;
        let usage = TurnUsage {
            assistant_bytes: current.assistant_bytes(),
            args_bytes: turn_args_bytes(&current),
            output_bytes: 0,
            total_calls: 0,
        };
        self.enforce_usage(store, reserved, &[], &usage)?;
        self.emit_response(store, reserved, &[], &current)?;
        Ok(AttemptState {
            requests,
            rounds: Vec::new(),
            current: Some(current),
            ids: std::collections::HashSet::new(),
            usage,
            budget_exhausted: false,
        })
    }

    fn run_tool_rounds(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        tools: &[crate::tools::ToolSpec],
        config: &crate::tools::ToolConfig,
        attempt: &mut AttemptState,
    ) -> Result<(), AgentError> {
        while attempt
            .current
            .as_ref()
            .is_some_and(|reply| !reply.calls.is_empty())
        {
            let active = self.active(store, reserved);
            let (store, reserved) = active.pair();
            if self.execute_tool_round(store, reserved, config, attempt)? {
                // The budget truncated this round; no more exploration. The
                // loop exit resolves the forced summary from here.
                break;
            }
            self.request_next_round(store, reserved, tools, attempt)?;
        }
        Ok(())
    }

    /// Execute one tool call of a round and record it. `index`/`total` decide
    /// whether the budget notice rides on this result (last call of the round).
    /// Failures carry their kind so the caller keeps the right error code.
    fn execute_one_call(
        &self,
        config: &crate::tools::ToolConfig,
        store: &SessionStore,
        attempt: &mut AttemptState,
        round: &mut RoundRecord,
        call: &ToolCall,
        position: (usize, usize),
    ) -> Result<Option<crate::session::log_file::records::Admission>, ToolCallFailure> {
        // `position` is `(index, total)` packed into one argument so the call site and
        // the signature stay inside clippy's argument budget now that the session store
        // handle is threaded in for pre-entry compaction.
        let (index, total) = position;
        let remaining_output = self
            .output_caps
            .turn
            .saturating_sub(attempt.usage.output_bytes);
        if remaining_output == 0 {
            return Err(ToolCallFailure::OutputCap);
        }
        let parsed = parse_object_args(call).map_err(ToolCallFailure::Invalid)?;
        // The notice must survive truncation, so reserve its bytes (plus the blank
        // line that carries it) first; with no notice there is nothing to reserve.
        // The reservation happens before the tool runs so the inner, registered
        // renderer also sees the exact bytes the model will get: a digest cut by the
        // inner cap and then cut again here would re-create the abbreviated-hash
        // retry loop this boundary owns.
        let notice = if index + 1 == total {
            budget_notice(self.max_tool_calls, attempt.usage.total_calls + 1)
        } else {
            String::new()
        };
        let body_budget = if notice.is_empty() {
            remaining_output
        } else {
            remaining_output.saturating_sub(notice.len().saturating_add(2))
        };
        let tool_started = std::time::Instant::now();
        let (ok, raw_text) = self.dispatch_recorded(config, call, parsed, body_budget)?;
        self.observe_tool(
            attempt.rounds.len() + 1,
            call,
            ok,
            &raw_text,
            tool_started.elapsed(),
        );
        attempt.usage.total_calls += 1;
        let text = bounded_tool_output(&raw_text, &self.secrets, body_budget, &notice);
        // Pre-entry compaction (#39): a bulk tool result is admitted before it joins
        // the request list and the round, so neither the next provider request nor
        // the checkpointed transcript ever carries raw bulk bytes. The same ingress
        // record yields two projections (#66): the live sanitized admitted content
        // the provider sees and the turn budget charges, and the compact persisted
        // representation the round and checkpoint keep.
        let (projection, admission) = store
            .compact_tool_result(&call.name, &text)
            .map_err(ToolCallFailure::Session)?;
        attempt.usage.output_bytes = attempt
            .usage
            .output_bytes
            .saturating_add(projection.live.len());
        round.calls.push(tool_call_record(call, ok, projection));
        Ok(admission)
    }

    fn request_next_round(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        tools: &[crate::tools::ToolSpec],
        attempt: &mut AttemptState,
    ) -> Result<(), AgentError> {
        self.recover_request_budget(
            store,
            reserved,
            &mut attempt.requests,
            tools,
            &attempt.rounds,
        )?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        let current = self.provider_round_with_recovery(
            store,
            reserved,
            tools,
            attempt,
            ("model_call_before", "model_call_after"),
        )?;
        let active = self.active(store, reserved);
        let (store, reserved) = active.pair();
        attempt.usage.assistant_bytes = attempt
            .usage
            .assistant_bytes
            .saturating_add(current.assistant_bytes());
        attempt.usage.args_bytes = attempt
            .usage
            .args_bytes
            .saturating_add(turn_args_bytes(&current));
        self.enforce_usage(store, reserved, &attempt.rounds, &attempt.usage)?;
        self.check_finish(store, reserved, &current, &attempt.rounds)?;
        self.emit_response(store, reserved, &attempt.rounds, &current)?;
        attempt.current = Some(current);
        Ok(())
    }

    fn complete_attempt(
        &self,
        store: &SessionStore,
        reserved: &ReservedRequest,
        summary: String,
        mut attempt: AttemptState,
    ) -> Result<CompletedRun, AgentError> {
        self.check_time_limit(store, reserved, &attempt.rounds)?;
        attempt.rounds.push(RoundRecord {
            thinking: attempt
                .current
                .as_ref()
                .map(|r| r.thinking.clone())
                .unwrap_or_default(),
            continuation: attempt.current.take().and_then(|r| r.continuation),
            assistant: summary.clone(),
            calls: Vec::new(),
        });
        self.update_profile_usage(&attempt.usage);
        Ok(CompletedRun {
            telemetry: None,
            turn: reserved.turn,
            attempt: reserved.attempt,
            branch_id: reserved.branch_id.clone(),
            summary,
            tool_count: attempt.usage.total_calls,
            declared_tool_calls: self.max_tool_calls,
            budget_exhausted: attempt.budget_exhausted
                || self
                    .max_tool_calls
                    .is_some_and(|cap| attempt.usage.total_calls >= cap),
            zero_call_tail: malformed_tool_call::zero_call_tail(&attempt.rounds),
            prompt_digest: prompt_digest(&reserved.prompt),
            status: "ok".into(),
            terminal_outcome: None,
            branch: reserved.attempt > 1,
            replayed: false,
            retry_attempts: self.retry_attempts.get(),
        })
    }
}

/// The budget notice appended to the last tool result of a round so the model
/// always knows what remains. `None` budget stays silent.
/// The vendored model error's Display wording is the stable provider verdict.
fn is_context_limit_error(message: &str) -> bool {
    message.contains("context length exceeded")
}

/// Per-call failure kinds that keep the caller's error codes intact.
enum ToolCallFailure {
    Session(crate::session::StoreError),
    Invalid(String),
    OutputCap,
    /// Container execution evidence was lost: fail the turn with
    /// `container-interrupted`, never convert it into a tool result.
    Interrupted(String),
    /// The turn deadline cancelled a container call.
    TurnTime,
}

enum RoundFailure {
    RequestBound {
        limit: u64,
    },
    StreamInterrupted(usize),
    RetryStore(crate::session::StoreError),
    RetryTranscript(std::io::Error),
    TurnTime,
    Model(String),
    ProtocolUnsupported(String),
    ToolCallRefusal(String),
    InvalidToolCall(String),
    FinishReason(String),
    ModelTransport(TransportFailure),
    Buckets(crate::adapter::buckets::SelectionError),
    TransportRetryStopped {
        failure: TransportFailure,
        retries: usize,
        reason: &'static str,
    },
    Profiling(AgentError),
    CacheOutput(crate::cache_output::OutputError),
}

impl RoundFailure {
    /// Only the local pre-send refusal is recoverable by compaction. A provider's own
    /// context verdict arrives after admission and is returned as it is.
    fn context_limit_message(&self) -> Option<String> {
        match self {
            Self::RequestBound { limit } => {
                Some(format!("calibrated request exceeds context limit {limit}"))
            }
            _ => None,
        }
    }
}

fn bounded_tool_output(
    raw_text: &str,
    secrets: &[String],
    body_budget: usize,
    notice: &str,
) -> String {
    let scrubbed = crate::redact::scrub_secrets(raw_text, secrets);
    let text = crate::redact::truncate_utf8(scrubbed, body_budget);
    if notice.is_empty() {
        text
    } else {
        format!("{text}\n\n{notice}")
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod baseline_tests;

#[cfg(test)]
mod naming_projection_tests;
#[cfg(test)]
mod naming_recovery_tests;
#[cfg(test)]
mod tool_validation_tests;

#[cfg(test)]
mod over_limit_tests;

#[cfg(test)]
mod cache_output_tests;
