mod telemetry_output;
use super::*;
use crate::agent::container;
use crate::session::ReservedRequest;
use std::path::{Path, PathBuf};

/// Installed only by a one-turn managed worker, before entering the CLI.
pub(crate) struct ManagedHooks {
    pub validate_presence: fn(bool) -> Result<(), AppError>,
    pub validate: fn(&SessionStore, bool, &Path) -> Result<Profile, AppError>,
    pub started: fn(&SessionStore, &ReservedRequest) -> Result<(), AppError>,
    pub completed: fn(&SessionStore) -> Result<(), AppError>,
}
static MANAGED: std::sync::OnceLock<ManagedHooks> = std::sync::OnceLock::new();

pub(crate) fn install_managed(hooks: ManagedHooks) {
    assert!(MANAGED.set(hooks).is_ok());
}

/// Maps a digest-size-floor failure to its CLI boundary error (issue 125): a tightening
/// refusal is a digest-size-floor configuration error carrying the actionable message;
/// a recovery or publication failure keeps the code/path the matching failure at this
/// boundary already uses.
fn digest_floor_error(error: crate::session::DigestFloorError) -> AppError {
    match error {
        crate::session::DigestFloorError::Refused { .. } => {
            AppError::new(Code::Config, "digest-size-floor", error.refusal_message())
        }
        crate::session::DigestFloorError::Recovery(message) => {
            AppError::new(Code::Session, "context-recovery", message)
        }
        crate::session::DigestFloorError::Publish(message) => {
            AppError::new(Code::Session, "context-publish", message)
        }
    }
}

/// Run while publishing optional memory-profile boundaries.
pub fn run_profiled(
    args: Args,
    profiler: Option<crate::memory_profile::Profiler>,
) -> Result<RunOutcome, AppError> {
    run_guarded(args, profiler, &mut RunGuard::default())
}

pub fn run_guarded(
    args: Args,
    profiler: Option<crate::memory_profile::Profiler>,
    guard: &mut RunGuard,
) -> Result<RunOutcome, AppError> {
    run_inner(args, profiler, guard, false)
}

/// Discussion turn via the `ui` protocol: same path as a normal run,
/// with the no-tools policy applied at agent construction.
pub fn run_discussion(args: Args) -> Result<RunOutcome, AppError> {
    run_inner(args, None, &mut RunGuard::default(), true)
}

fn run_inner(
    mut args: Args,
    profiler: Option<crate::memory_profile::Profiler>,
    guard: &mut RunGuard,
    force_no_tools: bool,
) -> Result<RunOutcome, AppError> {
    *guard = RunGuard::default();
    let config_home = crate::config::ConfigHomeRoot::discover()
        .map_err(|error| AppError::new(Code::Config, "config-home", error))?;
    let session_id = resolve_session_id(&args)?;
    let cwd = resolve_cwd(&args)?;
    // Lock an existing generation before stdin or provider setup. New sessions
    // still wait for successful configuration before creating any files.
    let (existing, bound) = namespace::existing(
        config_home.as_path(),
        &session_id,
        &cwd,
        args.container.as_deref(),
    )?;
    guard.session = existing;
    if let Some(hooks) = MANAGED.get() {
        args.ui_pinned_profile =
            Some(hooks.pin_session(guard, &session_id, config_home.as_path(), &cwd)?);
    }
    let cache_output = open_cache_output(&args, &config_home)?;
    let telemetry_output = open_telemetry_output(&args, &config_home)?;
    // Issue 88: install the cancellation handlers before anything else so a `kill -TERM` on this
    // worker takes the active tool's process group with it. Best-effort; a platform that rejects
    // the registration still runs the turn.
    let _ = crate::process::install_cancellation_signal_handlers();
    let prompt = match args.prompt.clone() {
        Some(prompt) => prompt,
        None => read_stdin_prompt()?,
    };
    // Resolve every settings layer before production dependencies can read credentials.
    let settings = resolve_settings_in(&args, config_home.as_path())?;
    let promptset = args.promptset.as_deref().unwrap_or("default");
    crate::agent::prompts::initialize(config_home.as_path(), promptset, args.avoid_emoji)
        .map_err(|error| AppError::new(Code::Config, "prompt-set", error))?;
    let dependencies = RuntimeDependencies::production(config_home, args.localoauth, true);
    let profile = turn_profile(&args, &settings)?;
    profile_event(&profiler, "profile_parsed", Default::default())?;
    let (constructed, summarizer) =
        construct_backends(&args, &profile, &session_id, &dependencies, &settings)?;
    let mut agent = build_agent(
        &args,
        &profile,
        &settings,
        constructed,
        &cwd,
        profiler.clone(),
    )?
    .with_compression(profile.ephemeral.compression.threshold, summarizer)
    .with_cache_output(cache_output);
    if force_no_tools {
        agent = agent.with_tools_disabled(true).with_max_tool_calls(Some(0));
    }
    let target = SessionTarget {
        config: dependencies.config_home().as_path(),
        id: &session_id,
        cwd: &cwd,
    };
    let agent = setup_guest(&target, &args, &prompt, bound.as_ref(), guard, agent)?;
    let store = open_session(&target, &mut guard.session, &settings, &agent)?;
    if promptset == "default" {
        crate::agent::prompts::seed_defaults(target.config)
            .map_err(|error| AppError::new(Code::Config, "prompt-set", error.to_string()))?;
    }
    profile_event(&profiler, "session_store_opened", Default::default())?;
    run_request(RunRequest {
        args,
        profiler,
        attached: guard.lease.is_some(),
        session_id,
        cwd,
        settings: &settings,
        prompt,
        store,
        agent,
        telemetry_output,
    })
}

impl ManagedHooks {
    /// Pin the profile under the same exclusive lock used for reservation.
    fn pin_session(
        &self,
        guard: &mut RunGuard,
        session_id: &SessionId,
        config_home: &Path,
        cwd: &Path,
    ) -> Result<Profile, AppError> {
        let existing = guard.session.is_some();
        (self.validate_presence)(existing)?;
        if !existing {
            guard.session = Some(
                SessionStore::open_version(
                    session_id,
                    config_home,
                    Some(cwd),
                    false,
                    jsonl::new_version(),
                )
                .map_err(session_error)?,
            );
        }
        (self.validate)(
            guard.session.as_ref().expect("locked"),
            existing,
            config_home,
        )
    }
}

struct RunRequest<'a> {
    args: Args,
    profiler: Option<crate::memory_profile::Profiler>,
    attached: bool,
    session_id: SessionId,
    cwd: PathBuf,
    settings: &'a Settings,
    prompt: String,
    store: &'a SessionStore,
    agent: CodingAgent,
    telemetry_output: Option<telemetry_output::Output>,
}

struct SessionTarget<'a> {
    config: &'a Path,
    id: &'a SessionId,
    cwd: &'a Path,
}

fn setup_guest(
    target: &SessionTarget<'_>,
    args: &Args,
    prompt: &str,
    bound: Option<&namespace::Binding>,
    guard: &mut RunGuard,
    agent: CodingAgent,
) -> Result<CodingAgent, AppError> {
    let Some(name) = args.container.as_deref() else {
        return Ok(agent);
    };
    let replay = match guard.session.as_ref() {
        Some(store) => {
            namespace::replay_candidate(store, args.turn, args.branch.as_deref(), prompt)?
        }
        None => false,
    };
    if replay {
        return Ok(agent);
    }
    let initial_claim = guard.session.is_none();
    if initial_claim {
        namespace::check_lease(name)?;
        guard.session = Some(namespace::prepare_claim(
            target.config,
            target.id,
            target.cwd,
        )?);
    }
    let (record, lease) = match namespace::live(name, bound) {
        Ok(live) => live,
        Err(error)
            if initial_claim && matches!(error.key, "container-busy" | "container-quarantined") =>
        {
            if let Some(store) = guard.session.take() {
                namespace::release_unbound_claim(target.config, target.id, store)?;
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    if initial_claim || bound.is_none() {
        namespace::bind(
            target.config,
            target.id,
            guard.session.as_ref().expect("session claim reserved"),
            &record,
        )?;
    }
    guard.lease = Some(lease.clone());
    Ok(agent.with_container(record, lease))
}

fn run_request(request: RunRequest<'_>) -> Result<RunOutcome, AppError> {
    let RunRequest {
        args,
        profiler,
        attached,
        session_id,
        cwd,
        settings,
        prompt,
        store,
        agent,
        telemetry_output,
    } = request;
    // Issue 125: the resolved digest admission floor rides onto the session store so
    // the filter registry and every CTXDIGEST record agree on what a re-fetch window
    // must stay under.
    store
        .set_digest_size_floor(resolved_digest_size_floor(settings)?)
        .map_err(digest_floor_error)?;
    let reserved = reserve(store, &args, &prompt, &cwd, &agent, &profiler)?;
    if args.container.is_some() && !attached && !reserved.replay {
        return Err(namespace::error(container::ContainerError::Mismatch(
            "journal selection changed".into(),
        )));
    }
    let output_caps = agent.output_caps();
    {
        let log = store.log().map_err(session_error)?;
        jsonl::start(log.version(), !reserved.replay && log.accepts_nudges());
    }
    if let Some(hooks) = MANAGED.get() {
        (hooks.started)(store, &reserved)?;
    }
    let result = agent.run(store, &reserved).map_err(agent_error);
    let run = publish_telemetry(telemetry_output, result)?;
    if let Some(hooks) = MANAGED.get() {
        (hooks.completed)(store)?;
    }
    Ok(RunOutcome {
        session: session_id,
        session_dir: store.session_root().to_path_buf(),
        run,
        output_caps,
    })
}

fn reserve(
    store: &SessionStore,
    args: &Args,
    prompt: &str,
    cwd: &std::path::Path,
    agent: &CodingAgent,
    profiler: &Option<crate::memory_profile::Profiler>,
) -> Result<ReservedRequest, AppError> {
    let _ = store.take_profile_metrics();
    let reserved = store
        .start_request_with_workspace(
            args.turn,
            args.branch.as_deref(),
            prompt,
            cwd,
            agent.workspace_cap(),
        )
        .map_err(|error| reservation_error(store, error))?;
    let metrics = store.take_profile_metrics();
    profile_event(
        profiler,
        "reservation_complete",
        crate::memory_profile::EventData {
            branch_count: store.profile_branch_count(),
            round_count: Some(0),
            session_slot_input_bytes: Some(metrics.input_bytes),
            session_slot_output_bytes: Some(metrics.output_bytes),
            ..Default::default()
        },
    )?;
    Ok(reserved)
}

/// The profile a turn runs under, after every settings layer.
pub(crate) fn turn_profile(args: &Args, settings: &Settings) -> Result<Profile, AppError> {
    let mut profile = resolve_run_profile(args, settings.paths.config_root.value.as_path())?;
    apply_runtime_settings(&mut profile, settings)?;
    // A UI turn carries a resolved snapshot: apply it after the
    // runtime-settings pass so env/user-file layers cannot redirect
    // it, preserving only the resolved request timeout.
    if let Some(pinned) = &args.ui_pinned_profile {
        let timeout = profile.ephemeral.timeout_ms;
        profile = pinned.clone();
        profile.ephemeral.timeout_ms = timeout;
    }
    Ok(profile)
}

fn resolve_session_id(args: &Args) -> Result<SessionId, AppError> {
    SessionId::parse(&args.session)
        .map_err(|message| AppError::new(Code::Usage, "session", message))
}

pub(super) fn session_error(e: crate::session::StoreError) -> AppError {
    if matches!(e, crate::session::StoreError::Busy) && MANAGED.get().is_some() {
        return AppError::new(Code::Session, "external_busy", "session busy");
    }
    AppError::new(Code::Session, "session-store", e.to_string())
}

fn open_session<'a>(
    target: &SessionTarget<'_>,
    session: &'a mut Option<SessionStore>,
    settings: &Settings,
    agent: &CodingAgent,
) -> Result<&'a SessionStore, AppError> {
    use sha2::{Digest, Sha256};
    if session.is_none() {
        *session = Some(
            SessionStore::open_version(
                target.id,
                target.config,
                Some(target.cwd),
                false,
                jsonl::new_version(),
            )
            .map_err(session_error)?,
        );
    }
    let store = session.as_ref().expect("session opened");
    let settings_bytes = serde_json::to_vec(settings)
        .map_err(|e| AppError::new(Code::Config, "settings-json", e.to_string()))?;
    store
        .log()
        .map_err(session_error)?
        .configure(Sha256::digest(settings_bytes).into(), None)
        .map_err(|e| session_error(e.into()))?;
    store.log().map_err(session_error)?.system_message = Some(agent.system_message());
    Ok(store)
}

fn open_cache_output(
    args: &Args,
    config_home: &crate::config::ConfigHomeRoot,
) -> Result<Option<crate::cache_output::Output>, AppError> {
    args.cache_observations
        .as_deref()
        .map(|path| crate::cache_output::Output::create_external(path, config_home))
        .transpose()
        .map_err(|error| AppError::new(Code::Config, "cache-output-open", error.to_string()))
}

fn resolve_cwd(args: &Args) -> Result<PathBuf, AppError> {
    let cwd = match &args.cwd {
        Some(path) => path.clone(),
        None => std::env::current_dir().map_err(|error| {
            AppError::new(Code::Usage, "cwd", format!("cannot resolve cwd: {error}"))
        })?,
    };
    if !cwd.is_dir() {
        return Err(AppError::new(
            Code::Usage,
            "cwd-not-dir",
            format!("cwd is not a directory: {}", cwd.display()),
        ));
    }
    Ok(cwd.canonicalize().unwrap_or(cwd))
}

/// Build the session's model and, when the profile names one, the model that writes its
/// summaries. The summary model's credentials are scrubbed from output like the session's own.
fn construct_backends(
    args: &Args,
    profile: &Profile,
    session_id: &SessionId,
    dependencies: &RuntimeDependencies,
    settings: &Settings,
) -> Result<
    (
        crate::model_api::registry::ConstructedBackend,
        Option<crate::agent::Summarizer>,
    ),
    AppError,
> {
    let mut constructed = construct_backend(
        profile,
        session_id,
        dependencies,
        args.profile_load.is_some(),
        args.allow_insecure_http,
        settings.provider.model_params_mode.value,
    )
    .map_err(|error| AppError::new(Code::Config, "model-config", error))?;
    let summary = construct_summarizer(args, profile, session_id, dependencies, settings)?;
    let summarizer = summary.map(|summary| {
        constructed.secret_values.extend(summary.secret_values);
        crate::agent::Summarizer {
            backend: summary.backend.into(),
            context_limit: summary.context_limit,
        }
    });
    Ok((constructed, summarizer))
}

/// Build the model that writes compression summaries when the profile names one. It is
/// built before the turn is reserved, so a bad setting stops the run at startup.
fn construct_summarizer(
    args: &Args,
    profile: &Profile,
    session_id: &SessionId,
    dependencies: &RuntimeDependencies,
    settings: &Settings,
) -> Result<Option<crate::model_api::registry::ConstructedBackend>, AppError> {
    let Some(name) = profile.ephemeral.compression.profile.as_deref() else {
        return Ok(None);
    };
    let failed = |error: String| {
        AppError::new(
            Code::Config,
            "compression-profile",
            format!("compression.profile {name:?}: {error}"),
        )
    };
    let mut summary = match ProfileResolver.load_in(name, &settings.paths.config_root.value) {
        Ok(ResolveOutcome::Loaded(summary)) => *summary,
        Ok(ResolveOutcome::Missing(_)) => return Err(failed("profile not found".into())),
        Err(error) => return Err(failed(error.to_string())),
    };
    summary.ephemeral.timeout_ms = summary
        .ephemeral
        .timeout_ms
        .or(profile.ephemeral.timeout_ms);
    construct_backend(
        &summary,
        session_id,
        dependencies,
        false,
        args.allow_insecure_http,
        settings.provider.model_params_mode.value,
    )
    .map(Some)
    .map_err(failed)
}

fn build_agent(
    args: &Args,
    profile: &Profile,
    settings: &Settings,
    constructed: crate::model_api::registry::ConstructedBackend,
    cwd: &std::path::Path,
    profiler: Option<crate::memory_profile::Profiler>,
) -> Result<CodingAgent, AppError> {
    let mut max_tool_calls = match settings.budgets.max_tool_calls.value {
        -1 => None,
        value => Some(usize::try_from(value).map_err(|_| {
            AppError::new(
                Code::Config,
                "settings-resolve",
                "resolved max-tool-calls is invalid",
            )
        })?),
    };
    if crate::agent::isolated::selected() || crate::jsonl::host::enabled() {
        if max_tool_calls == Some(0) {
            return Err(AppError::new(
                Code::Usage,
                "containment_required",
                "profile denies tool calls",
            ));
        }
        let cap = if crate::jsonl::host::enabled() { 4 } else { 1 };
        max_tool_calls = Some(max_tool_calls.unwrap_or(cap).min(cap));
    }
    let turn_time = settings.budgets.turn_time.value;
    let mut agent = CodingAgent::new_with_backend(constructed.backend, cwd, args.allow_shell)
        .map_err(|error| AppError::new(error.code, error.key, error.message))?;
    agent.shell_timeouts = if profile.provider == "codex" {
        profile.ephemeral.shell_timeouts
    } else {
        crate::tools::ShellTimeoutPolicy {
            default: Some(std::time::Duration::from_secs(
                profile
                    .ephemeral
                    .shell_default_timeout_seconds
                    .unwrap_or(crate::profile::DEFAULT_SHELL_TIMEOUT_SECONDS),
            )),
            maximum: Some(std::time::Duration::from_secs(
                profile
                    .ephemeral
                    .shell_max_timeout_seconds
                    .unwrap_or(crate::profile::DEFAULT_SHELL_TIMEOUT_SECONDS),
            )),
        }
    };
    agent = agent
        .with_unattended(args.unattended)
        .with_emission(args.emit.clone())
        .with_secrets(constructed.secret_values)
        .with_context_limit(constructed.context_limit)
        .with_max_rounds(constructed.max_rounds)
        .with_max_tool_calls(max_tool_calls)
        .with_turn_time(turn_time)
        .with_output_caps(resolved_output_caps(settings))
        .with_request_timeout(Some(settings.budgets.request_timeout.value))
        .with_profiler(profiler);
    agent = agent
        .with_digest_size_floor(resolved_digest_size_floor(settings)?)
        .map_err(agent_error)?;
    agent.prompt_notes = CodingAgent::prompt_reason_note(profile);
    Ok(agent)
}

/// Resolve the output caps (issue 77) the agent enforces and the run reports: per-result
/// shell/tool caps and the aggregate per-turn tool-output cap. The resolver has already
/// validated that neither per-result cap exceeds the turn cap.
fn resolved_output_caps(settings: &Settings) -> crate::agent::OutputCaps {
    let cap = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
    crate::agent::OutputCaps {
        shell: cap(settings.budgets.max_shell_output.value),
        tool: cap(settings.budgets.max_tool_output.value),
        turn: cap(settings.budgets.max_turn_output.value),
    }
}

/// The resolved digest admission floor (issue 125): the agent hands it to every read
/// so a re-fetch recipe can name a window that stays under the floor, and the session
/// store applies it to the filter registry as an in-session relaxation. The conversion
/// is typed like the sibling conversions above it: a value no `usize` can hold is a
/// configuration error, never a silent rewrite into "never digest".
fn resolved_digest_size_floor(settings: &Settings) -> Result<usize, AppError> {
    let value = settings.budgets.digest_size_floor.value;
    if value < crate::settings::baseline_floor_u64() {
        return Err(AppError::new(
            Code::Config,
            "digest-size-floor",
            format!(
                "digest-size-floor ({value}) must be at least the baseline floor ({})",
                crate::settings::baseline_floor_u64()
            ),
        ));
    }
    usize::try_from(value).map_err(|_| {
        AppError::new(
            Code::Config,
            "digest-size-floor",
            "resolved digest-size-floor is invalid",
        )
    })
}

fn agent_error(error: crate::agent::AgentError) -> AppError {
    if error.code == Code::Profiling {
        let mut app = AppError::profiling_at(error.key, error.message);
        app.observations = Some(Box::new(FailureObservations {
            telemetry: error.telemetry,
            retry_attempts: error.retry_attempts,
        }));
        return app;
    }
    let mut app =
        AppError::new(error.code, error.key, error.message).with_envelope_code(error.envelope_code);
    app.observations = Some(Box::new(FailureObservations {
        telemetry: error.telemetry,
        retry_attempts: error.retry_attempts,
    }));
    if error.terminal_outcome.is_some() {
        // The run declared its own terminal verdict (issues 146 and 153); carry it into
        // the stdout envelope so a headless caller can branch on this condition alone.
        app.terminal_outcome = error.terminal_outcome;
    } else if error.key == crate::agent::MALFORMED_TOOL_CALL_KEY {
        // The malformed-tool-call collapse (issue 146) declares the same verdict through
        // its typed key, so a caller can retry on this condition alone.
        app.terminal_outcome = Some(crate::agent::MALFORMED_TOOL_CALL_KEY);
    }
    app
}

#[cfg(test)]
mod shell_policy_tests;

fn open_telemetry_output(
    args: &Args,
    config: &crate::config::ConfigHomeRoot,
) -> Result<Option<telemetry_output::Output>, AppError> {
    args.telemetry_output
        .as_deref()
        .map(|path| telemetry_output::Output::create(path, config))
        .transpose()
        .map_err(|message| AppError::new(Code::Config, "telemetry-output", message))
}

fn publish_telemetry(
    mut output: Option<telemetry_output::Output>,
    result: Result<crate::agent::CompletedRun, AppError>,
) -> Result<crate::agent::CompletedRun, AppError> {
    let telemetry = match &result {
        Ok(run) => run.telemetry.as_deref(),
        Err(error) => error.telemetry(),
    };
    if let (Some(output), Some(telemetry)) = (&mut output, telemetry) {
        if let Err(message) = output.publish(telemetry) {
            let mut error = AppError::new(Code::Turn, "telemetry-output", message);
            error.session_status = Some(if result.is_ok() { "ok" } else { "failed" }.into());
            error.observations = Some(Box::new(FailureObservations {
                telemetry: Some(Box::new(telemetry.clone())),
                retry_attempts: match &result {
                    Ok(run) => Some(run.retry_attempts),
                    Err(failed) => failed.retry_attempts(),
                },
            }));
            return Err(error);
        }
    }
    result
}

fn reservation_error(
    store: &crate::session::SessionStore,
    error: crate::session::StoreError,
) -> AppError {
    let mut app = AppError::new(Code::Turn, "turn", error.to_string());
    let mut telemetry = crate::telemetry::Telemetry::default();
    store.observe_store(&mut telemetry);
    app.observations = Some(Box::new(FailureObservations {
        telemetry: Some(Box::new(telemetry)),
        retry_attempts: None,
    }));
    app
}
