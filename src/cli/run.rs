mod telemetry_output;
use super::*;
use crate::agent::container::{self, ContainerError};
use crate::session::log_file::records::ContainerBinding;
use std::path::PathBuf;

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
    let config_home = crate::config::ConfigHomeRoot::discover()
        .map_err(|error| AppError::new(Code::Config, "config-home", error))?;
    let session_id =
        SessionId::parse(&args.session).map_err(|m| AppError::new(Code::Usage, "session", m))?;
    let cwd = resolve_cwd(&args)?;
    // Lock an existing generation before stdin or provider setup. New sessions
    // still wait for successful configuration before creating any files.
    guard.session = SessionStore::open_existing(&session_id, config_home.as_path(), &cwd)
        .map_err(session_error)?;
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
    let dependencies = RuntimeDependencies::production(config_home, args.localoauth, true);
    let mut profile = resolve_run_profile(&args, settings.paths.config_root.value.as_path())?;
    apply_runtime_settings(&mut profile, &settings)?;
    profile_event(&profiler, "profile_parsed", Default::default())?;
    let (constructed, summarizer) =
        construct_backends(&args, &profile, &session_id, &dependencies, &settings)?;
    let agent = build_agent(
        &args,
        &profile,
        &settings,
        constructed,
        &cwd,
        profiler.clone(),
    )?
    .with_compression(profile.ephemeral.compression.threshold, summarizer)
    .with_cache_output(cache_output);
    let store = open_session(
        &mut guard.session,
        &session_id,
        &dependencies,
        &cwd,
        &settings,
        &agent,
    )?;
    profile_event(&profiler, "session_store_opened", Default::default())?;
    run_request(RunRequest {
        args,
        profiler,
        lease_slot: &mut guard.lease,
        session_id,
        cwd,
        settings: &settings,
        prompt,
        store,
        agent,
        telemetry_output,
    })
}

struct RunRequest<'a> {
    args: Args,
    profiler: Option<crate::memory_profile::Profiler>,
    lease_slot: &'a mut Option<std::sync::Arc<container::Lease>>,
    session_id: SessionId,
    cwd: PathBuf,
    settings: &'a Settings,
    prompt: String,
    store: &'a SessionStore,
    agent: CodingAgent,
    telemetry_output: Option<telemetry_output::Output>,
}

fn run_request(request: RunRequest<'_>) -> Result<RunOutcome, AppError> {
    let RunRequest {
        args,
        profiler,
        lease_slot,
        session_id,
        cwd,
        settings,
        prompt,
        store,
        mut agent,
        telemetry_output,
    } = request;
    // Issue 125: the resolved digest admission floor rides onto the session store so
    // the filter registry and every CTXDIGEST record agree on what a re-fetch window
    // must stay under.
    store
        .set_digest_size_floor(resolved_digest_size_floor(settings)?)
        .map_err(digest_floor_error)?;
    let _ = store.take_profile_metrics();
    // The selector is checked first, under the session lock.
    let bound = check_selector(store, args.container.as_deref())?;
    if let Some(name) = &args.container {
        // A replay is journal-only: no registry, lease, helper or worker.
        let replay = store
            .replays_request(args.turn, args.branch.as_deref(), &prompt)
            .map_err(|error| reservation_error(store, error))?;
        if !replay {
            let (record, lease) = bind_container(store, bound.as_ref(), name)?;
            *lease_slot = Some(lease.clone());
            agent = agent.with_container(record, lease);
            store.log().map_err(session_error)?.system_message = Some(agent.system_message());
        }
    }
    let reserved = store
        .start_request_with_workspace(
            args.turn,
            args.branch.as_deref(),
            &prompt,
            &cwd,
            agent.workspace_cap(),
        )
        .map_err(|error| reservation_error(store, error))?;
    let metrics = store.take_profile_metrics();
    profile_event(
        &profiler,
        "reservation_complete",
        crate::memory_profile::EventData {
            branch_count: store.profile_branch_count(),
            round_count: Some(0),
            session_slot_input_bytes: Some(metrics.input_bytes),
            session_slot_output_bytes: Some(metrics.output_bytes),
            ..Default::default()
        },
    )?;
    let output_caps = agent.output_caps();
    let result = agent.run(store, &reserved).map_err(agent_error);
    let run = publish_telemetry(telemetry_output, result)?;
    Ok(RunOutcome {
        session: session_id,
        session_dir: store.session_root().to_path_buf(),
        run,
        output_caps,
    })
}

fn container_error(error: ContainerError) -> AppError {
    AppError::new(error.envelope_code(), error.code(), error.to_string())
}

/// Refuse a change of execution mode or environment name for this session.
fn check_selector(
    store: &SessionStore,
    selector: Option<&str>,
) -> Result<Option<ContainerBinding>, AppError> {
    let bound = store.container_binding().map_err(session_error)?;
    let refusal = match (&bound, selector) {
        (Some(bound), selector) if selector != Some(bound.name.as_str()) => Some(format!(
            "session is bound to container {0}; pass --container {0}",
            bound.name
        )),
        (None, Some(_)) if store.has_turns().map_err(session_error)? => Some(
            "session is bound to local execution; use a new session for --container".to_string(),
        ),
        _ => None,
    };
    match refusal {
        Some(message) => Err(container_error(ContainerError::Mismatch(message))),
        None => Ok(bound),
    }
}

/// Take the environment lease, look up its generation and bind an unused
/// session so the coming reservation journals it.
fn bind_container(
    store: &SessionStore,
    bound: Option<&ContainerBinding>,
    name: &str,
) -> Result<(container::RegistryRecord, std::sync::Arc<container::Lease>), AppError> {
    let lease = container::Lease::acquire(name).map_err(container_error)?;
    container::check_marker(name).map_err(container_error)?;
    let record = container::read_record(name).map_err(container_error)?;
    match bound {
        Some(bound) if bound.generation != record.generation => {
            return Err(container_error(ContainerError::Mismatch(
                "container generation changed; use a new session".to_string(),
            )));
        }
        Some(_) => {}
        None => store
            .bind_container(ContainerBinding {
                name: name.to_string(),
                generation: record.generation.clone(),
            })
            .map_err(session_error)?,
    }
    Ok((record, std::sync::Arc::new(lease)))
}

fn session_error(e: crate::session::StoreError) -> AppError {
    AppError::new(Code::Session, "session-store", e.to_string())
}

fn open_session<'a>(
    session: &'a mut Option<SessionStore>,
    session_id: &SessionId,
    dependencies: &RuntimeDependencies,
    cwd: &std::path::Path,
    settings: &Settings,
    agent: &CodingAgent,
) -> Result<&'a SessionStore, AppError> {
    use sha2::{Digest, Sha256};
    if session.is_none() {
        *session = Some(
            SessionStore::open_in(
                session_id,
                dependencies.config_home().as_path(),
                Some(cwd),
                false,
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
    let max_tool_calls = match settings.budgets.max_tool_calls.value {
        -1 => None,
        value => Some(usize::try_from(value).map_err(|_| {
            AppError::new(
                Code::Config,
                "settings-resolve",
                "resolved max-tool-calls is invalid",
            )
        })?),
    };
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
