//! Command-line entry point and JSON stdout contract.
//!
//! Every runtime outcome — including failures — emits exactly one JSON object on stdout
//! with a `session_id`. `--help`/`--version` are protocol exceptions (Clap renders
//! them and exits 0). All other outcomes (including Clap usage errors) are exactly one
//! JSON object.

use crate::agent::CodingAgent;
use crate::envelope::{Envelope, OkEnvelope};
use crate::model::{ProfileResolver, ResolveOutcome};
use crate::model_api::dependencies::RuntimeDependencies;
use crate::model_api::registry::construct_backend;
use crate::profile::{Profile, RedactedUrl};
use crate::session::load_session_store_in;
use crate::session::SessionId;
use crate::settings::Settings;
use clap::Parser;
use std::io::IsTerminal;
use std::path::PathBuf;

pub(crate) mod run;
pub use run::{run_discussion, run_profiled};

/// Read-only capability document. This build loads only the current store format.
pub fn session_state_versions() -> serde_json::Value {
    serde_json::json!({"session_state_versions": [crate::session::STORE_VERSION]})
}

/// Re-exported exit code type (defined in the leaf `envelope` module).
pub use crate::envelope::Code;

/// Perform an explicitly selected filesystem OAuth login without resolving a profile or prompt.
pub fn local_oauth_login() -> Result<(), AppError> {
    crate::model_api::local_oauth::login()
        .map_err(|error| AppError::new(Code::Config, "local-oauth", error))
}

/// The maximum number of bytes read from stdin before the prompt is rejected. The cap is
/// applied **while reading**, not after allocation.
const MAX_STDIN_BYTES: usize = crate::session::MAX_PROMPT_BYTES;

/// CLI arguments. Doc comments surface in `--help`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "llxprt-code-rs",
    version,
    about = "Headless coding agent. Exactly one JSON object on stdout per run.",
    after_help = "Examples:\n  llxprt-code-rs --session demo --cwd ws -p 'fix the test' 2>thinking.jsonl\n  llxprt-code-rs --session demo -p 'now add coverage'\n  llxprt-code-rs --session demo --emit all -p 'inspect' 2>turn.jsonl\n  llxprt-code-rs transcript --session demo --turn 1 --json\n\nExit codes: 2 usage, 3 config, 4 session, 5 model, 6 turn.\nReturned readable thinking is emitted and persisted by default. Text/calls/results are optional.\nTranscript human output and --help/--version are stdout protocol exceptions."
)]
pub struct Args {
    /// List loadable session-store versions and exit; must be used alone.
    #[arg(long)]
    pub session_state_versions: bool,

    /// Require an explicitly attested stateless or idempotent provider.
    #[arg(long)]
    pub unattended: bool,

    /// Read a finished or in-progress session without changing it.
    #[command(subcommand)]
    pub command: Option<crate::transcript::Command>,

    /// Emit thinking,text,calls,results (or all) as live stderr JSONL; repeatable.
    /// Returned readable thinking is emitted and persisted by default, including compatible Chat.
    #[arg(long, value_delimiter = ',')]
    pub emit: Vec<crate::transcript::Emit>,
    /// Session id: a safe identifier of [A-Za-z0-9_-]; no '/', '.', '..'.
    #[arg(long, default_value = "default")]
    pub session: String,

    /// 1-based turn. Omitted appends the next turn after the newest completed branch.
    #[arg(long)]
    pub turn: Option<u32>,

    /// Branch id to continue from (deterministic continuation). Must already exist.
    #[arg(long)]
    pub branch: Option<String>,

    /// Named llxprt profile (from the llxprt-code profiles dir).
    #[arg(long, conflicts_with = "profile_load")]
    pub profile: Option<String>,

    /// Path to a profile JSON file. Must carry its own auth-key/auth-keyfile.
    #[arg(long, conflicts_with = "profile")]
    pub profile_load: Option<PathBuf>,

    /// Working directory that bounds all tool paths and shell execution.
    #[arg(long)]
    pub cwd: Option<PathBuf>,

    /// Prompt. If omitted, read from stdin (entire input).
    #[arg(short, long)]
    pub prompt: Option<String>,

    /// Write provider-reported cache call/run counters to a create-only JSONL file.
    /// Independent of prompt caching and live stderr transcript emission; default off.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["oauth_login", "print_config"])]
    pub cache_observations: Option<PathBuf>,

    /// Write per-call telemetry and the terminal turn to a create-only private JSONL file.
    #[arg(long, value_name = "PATH", conflicts_with_all = ["oauth_login", "print_config"])]
    pub telemetry_output: Option<PathBuf>,

    /// Stream phase-sampled process RSS events to a create-only JSONL file (default off).
    #[arg(long, value_name = "PATH")]
    pub mem_profile: Option<PathBuf>,

    /// Explicit opt-in to allow plaintext HTTP to a remote host (dsflash-mi300x style).
    #[arg(long)]
    pub allow_insecure_http: bool,

    /// Use filesystem OAuth storage (0700 directory, 0600 files), never Keychain.
    #[arg(long)]
    pub localoauth: bool,

    /// Sign in using device authorization and save locally, then exit. Requires --localoauth.
    #[arg(long, requires = "localoauth", conflicts_with_all = ["prompt", "print_config", "mem_profile"])]
    pub oauth_login: bool,

    /// Explicit opt-in to register the run_shell_command tool.
    #[arg(long)]
    pub allow_shell: bool,

    /// Per-prompt tool-call budget: `1..=512`, or `-1` for unlimited. Overrides the
    /// profile's `maxToolCallsPerPrompt`; when omitted, the profile field applies.
    /// The built-in default is 256 (half the ceiling).
    #[arg(long, value_name = "N", allow_hyphen_values = true)]
    pub max_tool_calls: Option<i64>,

    /// Wall-clock budget per prompt like `90s`, `30m`, `2h`; `0` disables.
    /// Includes all provider calls; starts after setup/session reservation.
    /// Omitted means no time limit. Shell commands keep their separate timeout.
    #[arg(long, value_name = "DURATION")]
    pub turn_time: Option<String>,

    /// Cap on one shell result in bytes (default 32768).
    #[arg(long, value_name = "BYTES")]
    pub max_shell_output: Option<u64>,

    /// Cap on one tool result in bytes (default 16777216).
    #[arg(long, value_name = "BYTES")]
    pub max_tool_output: Option<u64>,

    /// Cap on the combined tool-result bytes of one turn (default 16777216).
    #[arg(long, value_name = "BYTES")]
    pub max_turn_output: Option<u64>,

    /// Digest admission floor in bytes (default 1024): tool results at or above this
    /// size are digested into a bounded handle before they reach the model. Values
    /// below the baseline floor are refused; raises are in-session relaxations.
    #[arg(long, value_name = "BYTES")]
    pub digest_size_floor: Option<u64>,

    /// How `modelParams` keys this build does not itself type are handled:
    /// `loose` (default) forwards them verbatim on the provider wire,
    /// `known-model` checks them against the checked-in model registry at load,
    /// `strict` refuses them at load.
    #[arg(long, value_name = "MODE")]
    pub model_params_mode: Option<crate::settings::ModelParamsMode>,

    /// Provider request timeout: seconds as an integer or a duration string like
    /// `90s`, `30m`, `2h`, `1500ms`. Defaults to 900 seconds for every
    /// provider. Overrides the settings file and the profile's provider `timeoutMs`.
    #[arg(long, value_name = "DURATION")]
    pub request_timeout: Option<String>,

    /// Print the resolved layered settings JSON and exit without constructing a backend.
    #[arg(long)]
    pub print_config: bool,

    /// UI turn resolution: an in-memory profile resolved from a
    /// saved connection/profile target and validated overrides.
    /// Set only by `ui::run_turn`; never a CLI flag.
    #[arg(skip)]
    pub ui_pinned_profile: Option<crate::profile::Profile>,
}

/// Validate CLI-provided limits without resolving a profile or any other settings layer.
///
/// The settings resolver performs the same validation for every source.  It cannot be
/// the first validation point, though: resolving settings reads profile/config layers,
/// whereas the CLI contract requires malformed command-line limits to fail before even
/// consuming stdin. Call this at the common CLI boundary before dispatching runtime
/// or `--print-config`.
pub fn validate_cli_limits(args: &Args) -> Result<(), AppError> {
    if args.session_state_versions {
        return Err(AppError::new(
            Code::Usage,
            "usage",
            "--session-state-versions must be used alone",
        ));
    }
    if args.command.is_some() && args.telemetry_output.is_some() {
        return Err(AppError::new(
            Code::Usage,
            "telemetry-output-mode",
            "--telemetry-output is available only for agent turns",
        ));
    }
    if args.command.is_some() && args.cache_observations.is_some() {
        return Err(AppError::new(
            Code::Usage,
            "cache-output-mode",
            "cache observations require a live run, not read-only transcript",
        ));
    }
    if let Some(value) = args.max_tool_calls {
        crate::settings::validate_max_tool_calls(value)
            .map_err(|message| AppError::new(Code::Usage, "max-tool-calls", message))?;
    }
    if let Some(value) = args.digest_size_floor {
        crate::settings::validate_digest_size_floor(value)
            .map_err(|message| AppError::new(Code::Usage, "digest-size-floor", message))?;
    }
    if let Some(raw) = args.turn_time.as_deref() {
        crate::settings::parse_turn_time(raw)
            .map_err(|message| AppError::new(Code::Usage, "turn-time", message))?;
    }
    Ok(())
}

/// Resolve the actual configuration layers used both by runtime and `--print-config`.
pub(crate) fn resolve_settings(args: &Args) -> Result<Settings, AppError> {
    let root = crate::config::std_profile_dir()
        .map_err(|e| AppError::new(Code::Config, "config-home", e))?;
    resolve_settings_in(args, &root)
}

pub(crate) fn resolve_settings_in(
    args: &Args,
    root: &std::path::Path,
) -> Result<Settings, AppError> {
    use crate::settings::{self, SettingsBudgets, SettingsLayer, SettingsLayers, SettingsProvider};
    let profile = resolve_profile(args, root)?;
    let profile_max = match profile.ephemeral.max_tool_calls_per_prompt {
        crate::profile::MaxToolCalls::Limited(value) => i64::try_from(value).ok(),
        crate::profile::MaxToolCalls::Unset | crate::profile::MaxToolCalls::Unlimited => None,
    };
    let profile_path = args.profile_load.clone().or_else(|| {
        args.profile
            .as_ref()
            .map(|name| root.join("profiles").join(format!("{name}.json")))
    });
    let env = settings::environment_layer()
        .map_err(|e| AppError::new(Code::Config, "settings-resolve", e))?;
    let cli = SettingsLayer {
        provider: SettingsProvider {
            model_params_mode: args.model_params_mode.map(|mode| mode.as_str().to_string()),
            ..Default::default()
        },
        budgets: SettingsBudgets {
            max_tool_calls: args.max_tool_calls,
            turn_time: args.turn_time.clone(),
            max_shell_output: args.max_shell_output,
            max_tool_output: args.max_tool_output,
            max_turn_output: args.max_turn_output,
            digest_size_floor: args.digest_size_floor,
            request_timeout: args.request_timeout.clone(),
        },
        ..Default::default()
    };
    let profile = SettingsLayer {
        provider: SettingsProvider {
            base_url: profile
                .ephemeral
                .base_url
                .as_ref()
                .map(|url| url.full().to_string()),
            model: Some(profile.model),
            profile_path,
            model_params_mode: None,
        },
        budgets: SettingsBudgets {
            max_tool_calls: profile_max,
            request_timeout: profile.ephemeral.timeout_ms.map(|ms| format!("{ms}ms")),
            ..Default::default()
        },
        ..Default::default()
    };
    let user_file = settings::load_user_file(root)
        .map_err(|e| AppError::new(Code::Config, "settings-load", e))?;
    settings::resolve(SettingsLayers {
        user_file,
        profile,
        env,
        cli,
        config_root: root.to_path_buf(),
    })
    .map_err(|e| AppError::new(Code::Config, "settings-resolve", e.to_string()))
}

/// Render the resolved settings without constructing a backend.
pub fn print_config(args: &Args) -> Result<String, AppError> {
    serde_json::to_string(&resolve_settings(args)?)
        .map_err(|e| AppError::new(Code::Config, "settings-json", e.to_string()))
}

/// Apply the resolver's provider values to the selected profile before backend construction.
pub(crate) fn apply_runtime_settings(
    profile: &mut Profile,
    settings: &Settings,
) -> Result<(), AppError> {
    profile.model.clone_from(&settings.provider.model.value);
    profile.ephemeral.base_url = Some(
        RedactedUrl::parse(&settings.provider.base_url.value)
            .map_err(|e| AppError::new(Code::Config, "settings-resolve", e))?,
    );
    // The single resolved request-timeout policy is written onto the profile as provider
    // data; every provider backend consumes `profile.ephemeral.timeout_ms`.
    profile.ephemeral.timeout_ms = Some(settings.budgets.request_timeout.value.as_millis() as u64);
    Ok(())
}
/// Outcome of a successful invocation.
pub struct RunOutcome {
    pub session: SessionId,
    pub session_dir: std::path::PathBuf,
    pub run: crate::agent::CompletedRun,
    /// Resolved output caps (issue 77): per-result shell/tool caps and the aggregate
    /// per-turn tool-output cap, reported once per run.
    pub output_caps: crate::agent::OutputCaps,
}

/// Run the full workflow from parsed args.
pub fn run(args: Args) -> Result<RunOutcome, AppError> {
    run_profiled(args, None)
}

/// Record an optional memory-profile boundary.
fn profile_event(
    profiler: &Option<crate::memory_profile::Profiler>,
    phase: &'static str,
    data: crate::memory_profile::EventData,
) -> Result<(), AppError> {
    match profiler {
        Some(profiler) => profiler.event(phase, data).map_err(AppError::profiling),
        None => Ok(()),
    }
}

/// Durable context facts re-read from the session directory after the run.
struct ContextDeclaration {
    terminal_outcome: Option<String>,
    preserved: Vec<String>,
}

/// Best-effort re-read of `context/manifest.json`, published by the session store.
///
/// The agent owns the run; the envelope only reports what the store already committed,
/// so a missing or unreadable manifest changes nothing about the reported outcome.
fn context_declaration(session_dir: &std::path::Path) -> ContextDeclaration {
    let mut declared = ContextDeclaration {
        terminal_outcome: None,
        preserved: Vec::new(),
    };
    // Both readable locations are consulted independently: the manifest keeps
    // supplying `preserved`, while the best-effort marker the store drops beside
    // the session when only `context/` is unwritable wins for `quiesce`.
    // Both live in the active journal, which a pressure rollover may have replaced
    // during the run. An unreadable locator declares nothing.
    let read = |path: std::path::PathBuf| {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
    };
    let journal_dir = crate::session::active_journal_dir(session_dir);
    let manifest = journal_dir
        .as_deref()
        .and_then(|dir| read(crate::session::context_artifact_dir(dir).join("manifest.json")));
    let marker = journal_dir
        .as_deref()
        .and_then(|dir| read(dir.join("context-quiesce.json")));
    if let Some(value) = &marker {
        if let Some(outcome) = value.get("quiesce").and_then(serde_json::Value::as_str) {
            if !outcome.is_empty() {
                declared.terminal_outcome = Some(outcome.to_string());
            }
        }
    }
    // Without a marker the manifest's own quiesce verdict still counts.
    if declared.terminal_outcome.is_none() {
        if let Some(value) = &manifest {
            if let Some(outcome) = value.get("quiesce").and_then(serde_json::Value::as_str) {
                if !outcome.is_empty() {
                    declared.terminal_outcome = Some(outcome.to_string());
                }
            }
        }
    }
    // A normal policy terminal is considered only after both quiesce locations.
    if declared.terminal_outcome.is_none() {
        for value in [&marker, &manifest].into_iter().flatten() {
            if let Some(outcome) = value
                .get("terminal_outcome")
                .and_then(serde_json::Value::as_str)
            {
                if !outcome.is_empty() {
                    declared.terminal_outcome = Some(outcome.to_string());
                    break;
                }
            }
        }
    }
    let preserved_from = manifest.as_ref().or(marker.as_ref());
    if let Some(value) = preserved_from {
        if let Some(spans) = value.get("preserved").and_then(serde_json::Value::as_array) {
            declared.preserved = spans
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_string)
                .collect();
        }
    }
    declared
}

/// Construct a typed outcome envelope with the final session identity.
///
/// `error_session_id` supplies identity only when `outcome` is an error. For successful
/// outcomes a debug-only assertion checks that it agrees with [`RunOutcome`]'s validated session.
pub fn envelope(outcome: &Result<RunOutcome, AppError>, error_session_id: &str) -> Envelope {
    let mut envelope = match outcome {
        Ok(o) => {
            debug_assert_eq!(error_session_id, o.session.id);
            let declared = context_declaration(&o.session_dir);
            let summary = if declared.preserved.is_empty() {
                o.run.summary.clone()
            } else {
                let spans = declared.preserved.join(" / ");
                format!("{} | preserved: {spans}", o.run.summary)
            };
            Envelope::Ok(OkEnvelope {
                telemetry: o.run.telemetry.clone(),
                session_id: o.session.id.clone(),
                session_state_version: crate::session::STORE_VERSION,
                session_dir: o.session_dir.display().to_string(),
                turn: u64::from(o.run.turn),
                attempt: u64::from(o.run.attempt),
                branch_id: o.run.branch_id.clone(),
                branch: o.run.branch,
                replayed: o.run.replayed,
                summary,
                tool_calls: u64::try_from(o.run.tool_count).unwrap_or(u64::MAX),
                declared_tool_calls: o
                    .run
                    .declared_tool_calls
                    .and_then(|n| i64::try_from(n).ok())
                    .unwrap_or(-1),
                budget_exhausted: o.run.budget_exhausted,
                zero_call_tail: o.run.zero_call_tail,
                retry_attempts: o.run.retry_attempts,
                prompt_digest: o.run.prompt_digest.clone(),
                output_caps: o.output_caps,
                terminal_outcome: declared.terminal_outcome,
            })
        }
        Err(error) if error.code == Code::Profiling => {
            let mut envelope = Envelope::profiling_error(
                error_session_id,
                error.message.clone(),
                error.profiling_stage.unwrap_or("sample"),
                error.session_status.as_deref().unwrap_or("ok"),
            );
            if let Envelope::Error(detail) = &mut envelope {
                detail.error.retry_attempts = error.retry_attempts();
                detail.telemetry = error.telemetry().cloned().map(Box::new);
            }
            envelope
        }
        Err(error) => {
            let mut envelope = Envelope::error(
                error_session_id,
                error.envelope_code.unwrap_or(error.key),
                error.message.clone(),
            );
            if let Envelope::Error(detail) = &mut envelope {
                detail.error.retry_attempts = error.retry_attempts();
                detail.telemetry = error.telemetry().cloned().map(Box::new);
                if let Some(outcome) = error.terminal_outcome {
                    detail.error.terminal_outcome = Some(outcome.to_string());
                }
            }
            envelope
        }
    };
    if let Envelope::Error(detail) = &mut envelope {
        detail.session_state_version = crate::session::persisted_version(error_session_id);
    }
    envelope
}

/// Serialize the typed outcome through `Value` to preserve historical sorted-key bytes.
pub fn json(outcome: &Result<RunOutcome, AppError>, session_id: &str) -> serde_json::Value {
    envelope(outcome, session_id).to_value()
}

/// Exit code for an outcome.
pub fn exit_code(outcome: &Result<RunOutcome, AppError>) -> i32 {
    match outcome {
        Ok(_) => 0,
        Err(e) => e.code as i32,
    }
}

/// Best-effort session id for error payloads: the validated `--session` value in argv.
pub fn session_hint() -> String {
    session_hint_from(std::env::args_os().skip(1))
}

fn session_hint_from(args: impl IntoIterator<Item = std::ffi::OsString>) -> String {
    let args: Vec<std::ffi::OsString> = args.into_iter().collect();
    let mut i = 0;
    while i < args.len() {
        let raw = args[i].to_string_lossy();
        if raw == "--" {
            break;
        }
        if let Some(value) = raw.strip_prefix("--session=") {
            if crate::session::is_safe_component(value) {
                return value.to_string();
            }
        } else if raw == "--session" {
            if let Some(value) = args.get(i + 1) {
                let value = value.to_string_lossy();
                if crate::session::is_safe_component(&value) {
                    return value.into_owned();
                }
            }
        }
        i += 1;
    }
    SessionId::fresh().id
}

fn has_session_argument(args: &[std::ffi::OsString]) -> bool {
    args.iter()
        .take_while(|argument| *argument != "--")
        .any(|argument| {
            let argument = argument.to_string_lossy();
            argument == "--session" || argument.starts_with("--session=")
        })
}

/// Try-parse the CLI args, turning usage errors into a JSON error object. `--help` and
/// `--version` are protocol exceptions and exit 0 here (Clap prints them).
pub fn parse_args_fallback(session_hint: &str) -> Args {
    use clap::Parser;
    let mut argv: Vec<std::ffi::OsString> = std::env::args_os().collect();
    if !has_session_argument(&argv[1..]) {
        argv.splice(
            1..1,
            [std::ffi::OsString::from("--session"), session_hint.into()],
        );
    }
    match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            use clap::error::ErrorKind;
            if matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
                let _ = e.print();
                std::process::exit(0);
            }
            let message = sanitized_clap_diagnostic(&e);
            print!(
                "{}",
                String::from_utf8_lossy(
                    &envelope(
                        &Err(AppError::new(Code::Usage, "usage", message)),
                        session_hint
                    )
                    .to_line()
                )
            );
            std::process::exit(2);
        }
    }
}

/// Return a stable parsing diagnostic without rendering Clap's user-controlled context.
///
/// Clap's normal rendered error contains supplied values, suggestions, and usage text.  The JSON
/// protocol must not reflect those values (which can be prompts, paths, or credentials), so this
/// deliberately uses only the structured error class plus, when Clap identified one, the
/// **parser-owned** spelling of the option at fault: the reported names come from the command
/// definition itself (see [`recognized_option_spellings`]), never from argv, so echoing one can
/// never disclose a caller-supplied value.  Every argv mistake that Clap can attribute to an
/// option therefore names that option; an argument it cannot attribute stays class-only.
fn sanitized_clap_diagnostic(error: &clap::Error) -> String {
    use clap::error::{ContextKind, ErrorKind};

    let class = match error.kind() {
        ErrorKind::UnknownArgument => "unknown argument",
        ErrorKind::InvalidSubcommand => "invalid subcommand",
        ErrorKind::InvalidValue | ErrorKind::ValueValidation => "invalid value",
        ErrorKind::NoEquals => "option requires equals syntax",
        ErrorKind::TooManyValues | ErrorKind::TooFewValues | ErrorKind::WrongNumberOfValues => {
            "wrong number of values"
        }
        ErrorKind::ArgumentConflict => "conflicting options",
        ErrorKind::MissingRequiredArgument => "missing required argument",
        ErrorKind::MissingSubcommand => "missing subcommand",
        ErrorKind::InvalidUtf8 => "invalid UTF-8 argument",
        ErrorKind::Io => "argument I/O error",
        ErrorKind::Format => "argument format error",
        ErrorKind::DisplayHelp
        | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        | ErrorKind::DisplayVersion => "invalid arguments",
        _ => "invalid arguments",
    };
    let known = recognized_option_spellings();
    let option = error
        .context()
        .filter(|(kind, _)| matches!(kind, ContextKind::InvalidArg | ContextKind::PriorArg))
        .find_map(|(_, value)| {
            let text = value.to_string();
            let name = text.split_whitespace().next()?;
            known.contains(name).then(|| name.to_string())
        });
    match option {
        Some(option) => format!("{class} for {option}"),
        None => class.to_string(),
    }
}

/// Every option spelling this parser owns: long and short, for the top-level command and each
/// of its subcommands.  The strings come from the command definition, so a match against one is
/// always a parser-owned name and never a caller-supplied argument value.
fn recognized_option_spellings() -> std::collections::BTreeSet<String> {
    fn collect(command: &clap::Command, out: &mut std::collections::BTreeSet<String>) {
        for argument in command.get_arguments() {
            if let Some(long) = argument.get_long() {
                out.insert(format!("--{long}"));
            }
            if let Some(short) = argument.get_short() {
                out.insert(format!("-{short}"));
            }
        }
        for subcommand in command.get_subcommands() {
            collect(subcommand, out);
        }
    }

    use clap::CommandFactory;
    let mut out = std::collections::BTreeSet::new();
    collect(&Args::command(), &mut out);
    out
}

/// What a live turn observed before it failed. Held behind one box so `AppError`
/// stays small enough to return by value.
#[derive(Default)]
pub struct FailureObservations {
    pub telemetry: Option<Box<crate::telemetry::Telemetry>>,
    pub retry_attempts: Option<u64>,
}

/// Error payload used by `main`.
pub struct AppError {
    /// Absent before a turn exists.
    pub observations: Option<Box<FailureObservations>>,
    pub code: Code,
    pub key: &'static str,
    pub message: String,
    pub profiling_stage: Option<&'static str>,
    pub session_status: Option<Box<str>>,
    /// The stable envelope `error.code` token. `None` means [`Self::key`] is already the
    /// envelope token. A model transport failure carries its finer `model-<class>`
    /// transport key here (for example `model-quota-exhausted`) while [`Self::key`] stays
    /// `model`, so the process exit code family is unchanged.
    pub envelope_code: Option<&'static str>,
    /// Terminal outcome the run declared for itself (issue 146): a collapsed turn the
    /// caller must be able to distinguish from a finished one.
    pub terminal_outcome: Option<&'static str>,
}

impl AppError {
    pub fn telemetry(&self) -> Option<&crate::telemetry::Telemetry> {
        self.observations.as_deref()?.telemetry.as_deref()
    }

    pub fn retry_attempts(&self) -> Option<u64> {
        self.observations.as_deref()?.retry_attempts
    }

    /// Build an error whose message has passed the **final** scrub-and-UTF8-bound for
    /// user-facing output: every surfaced diagnostic is at most
    /// [`crate::redact::MAX_DIAGNOSTIC_BYTES`] including the marker, so an
    /// oversized persisted scalar interpolated into a message can never blow the stdout
    /// output field.
    pub fn new(code: Code, key: &'static str, message: impl Into<String>) -> Self {
        AppError {
            code,
            key,
            message: crate::redact::scrub_and_bound_diagnostic(&message.into()),
            profiling_stage: None,
            session_status: None,
            envelope_code: None,
            terminal_outcome: None,
            observations: None,
        }
    }

    /// Carry a finer envelope `error.code` token than [`Self::key`], leaving the process
    /// exit code family alone.
    pub fn with_envelope_code(mut self, envelope_code: Option<&'static str>) -> Self {
        self.envelope_code = envelope_code;
        self
    }

    pub fn profiling(error: crate::memory_profile::ProfilingError) -> Self {
        Self::profiling_at(error.stage, error.message)
    }

    pub fn profiling_at(stage: &'static str, message: impl Into<String>) -> Self {
        AppError {
            code: Code::Profiling,
            key: "mem-profile",
            message: crate::redact::scrub_and_bound_diagnostic(&message.into()),
            profiling_stage: Some(stage),
            session_status: Some("ok".into()),
            envelope_code: None,
            terminal_outcome: None,
            observations: None,
        }
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let rendered = format!("{}: {}", self.key, self.message);
        f.write_str(&crate::redact::scrub_and_bound_diagnostic(&rendered))
    }
}

impl std::fmt::Debug for AppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for AppError {}
fn read_stdin_prompt() -> Result<String, AppError> {
    use std::io::Read;
    if std::io::stdin().is_terminal() {
        return Err(AppError::new(
            Code::Usage,
            "missing-prompt",
            "no prompt given; pass -p/--prompt or pipe text on stdin",
        ));
    }
    let mut buf = Vec::with_capacity(MAX_STDIN_BYTES.min(64 * 1024));
    std::io::stdin()
        .take(MAX_STDIN_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| AppError::new(Code::Usage, "stdin", format!("read stdin: {e}")))?;
    if buf.len() > MAX_STDIN_BYTES {
        return Err(AppError::new(
            Code::Usage,
            "stdin-too-large",
            "stdin prompt exceeds the byte limit",
        ));
    }
    match String::from_utf8(buf) {
        Ok(s) => Ok(s),
        Err(_) => Err(AppError::new(
            Code::Usage,
            "stdin",
            "stdin is not valid UTF-8",
        )),
    }
}

/// Load the profile the run executes. Settings resolution loads it too, so the
/// ignored-key warning lives here to print once per run.
pub(crate) fn resolve_run_profile(
    args: &Args,
    config_root: &std::path::Path,
) -> Result<Profile, AppError> {
    let profile = resolve_profile(args, config_root)?;
    warn_ignored_ephemeral_keys(&profile);
    Ok(profile)
}

/// Unrecognized `ephemeralSettings` keys load as inert metadata (profiles are
/// shared with llxprt-code, which has settings this port does not implement).
/// The warning names the keys sorted and never prints values.
fn warn_ignored_ephemeral_keys(profile: &Profile) {
    let mut ignored = profile.ephemeral.unsupported.clone();
    if ignored.is_empty() {
        return;
    }
    ignored.sort();
    ignored.dedup();
    eprintln!(
        "profile {:?}: ignored unrecognized ephemeralSettings key(s): {}",
        profile.name,
        ignored.join(", ")
    );
}

fn resolve_profile(args: &Args, config_root: &std::path::Path) -> Result<Profile, AppError> {
    match &args.profile_load {
        Some(path) => {
            Profile::load_file(path).map_err(|e| AppError::new(Code::Config, "profile-load", e))
        }
        None => {
            let name = args.profile.as_deref().unwrap_or("dsflash-mi300x");
            match ProfileResolver.load_in(name, config_root) {
                Ok(ResolveOutcome::Loaded(p)) => Ok(*p),
                Ok(ResolveOutcome::Missing(name)) => Err(AppError::new(
                    Code::Config,
                    "profile-missing",
                    format!("profile {name:?} not found in the llxprt-code profiles dir"),
                )),
                Err(e) => Err(AppError::new(Code::Config, "profile-load", e.to_string())),
            }
        }
    }
}

#[cfg(test)]
mod turn_time_tests {
    use crate::settings::parse_turn_time;
    use std::time::Duration;

    #[test]
    fn turn_time_accepts_unit_durations() {
        assert_eq!(parse_turn_time("90s"), Ok(Some(Duration::from_secs(90))));
        assert_eq!(parse_turn_time("30m"), Ok(Some(Duration::from_secs(1800))));
        assert_eq!(parse_turn_time("2h"), Ok(Some(Duration::from_secs(7200))));
    }

    #[test]
    fn turn_time_zero_and_absent_disable() {
        assert_eq!(parse_turn_time("0"), Ok(None));
        assert_eq!(parse_turn_time("0s"), Ok(None));
        assert_eq!(parse_turn_time("0h"), Ok(None));
    }

    #[test]
    fn turn_time_rejects_bad_grammar() {
        for raw in ["30", "-5m", "m", "1.5h", "1d", "1x", "", "  "] {
            assert!(parse_turn_time(raw).is_err(), "{raw:?} should be rejected");
        }
    }

    #[test]
    fn turn_time_rejects_overflow() {
        assert!(parse_turn_time((u64::MAX.to_string() + "h").as_str()).is_err());
    }
}

#[cfg(test)]
mod host_settings_tests;

#[cfg(test)]
mod tests {
    use super::{has_session_argument, session_hint_from, Args};
    use clap::Parser as _;
    use std::ffi::OsString;

    #[test]
    fn runtime_projection_preserves_shell_policy_and_independent_deadlines() {
        let value = serde_json::from_str(include_str!(
            "../tests/fixtures/task-profile/astramedium.json"
        ))
        .unwrap();
        let mut profile = crate::profile::parse_profile_value(&value, "astramedium").unwrap();
        let root = tempfile::tempdir().unwrap();
        let settings = crate::settings::resolve(crate::settings::SettingsLayers {
            config_root: root.path().to_path_buf(),
            ..Default::default()
        })
        .unwrap();
        let shell = profile.ephemeral.shell_timeouts;
        super::apply_runtime_settings(&mut profile, &settings).unwrap();
        assert_eq!(profile.ephemeral.shell_timeouts, shell);
        assert_eq!(
            profile.ephemeral.timeout_ms,
            Some(settings.budgets.request_timeout.value.as_millis() as u64)
        );
        assert_eq!(shell.default, Some(std::time::Duration::from_secs(2700)));
        assert_eq!(shell.maximum, None);
    }

    #[test]
    fn omitted_session_gets_a_fresh_valid_hint() {
        let first = session_hint_from(Vec::<OsString>::new());
        let second = session_hint_from(Vec::<OsString>::new());
        assert_ne!(first, second);
        assert!(crate::session::SessionId::parse(&first).is_ok());
        assert!(crate::session::SessionId::parse(&second).is_ok());
    }

    #[test]
    fn explicit_default_is_preserved() {
        let arguments = vec![OsString::from("--session"), OsString::from("default")];
        assert_eq!(session_hint_from(arguments.clone()), "default");
        assert!(has_session_argument(&arguments));

        let args = Args::try_parse_from(["llxprt-code-rs", "--session", "default"]).unwrap();
        assert_eq!(args.session, "default");
    }

    #[test]
    fn session_arguments_after_end_of_options_are_not_options() {
        for arguments in [
            vec![
                OsString::from("--"),
                OsString::from("--session"),
                OsString::from("named"),
            ],
            vec![OsString::from("--"), OsString::from("--session=named")],
        ] {
            assert!(!has_session_argument(&arguments));
        }
    }

    #[test]
    fn invalid_explicit_session_does_not_leak_into_error_envelope_hint() {
        let arguments = vec![OsString::from("--session=../escape")];
        let hint = session_hint_from(arguments);
        assert_ne!(hint, "../escape");
        assert!(crate::session::SessionId::parse(&hint).is_ok());
    }

    #[test]
    fn print_config_parses_the_output_cap_flags() {
        let args = Args::try_parse_from([
            "llxprt-code-rs",
            "--print-config",
            "--max-shell-output",
            "1048576",
            "--max-tool-output",
            "1048576",
            "--max-turn-output",
            "20971520",
        ])
        .unwrap();
        assert!(
            args.print_config,
            "main dispatches this flag before profiler/backend setup"
        );
        assert_eq!(args.max_shell_output, Some(1048576));
        assert_eq!(args.max_tool_output, Some(1048576));
        assert_eq!(args.max_turn_output, Some(20971520));
    }

    #[test]
    fn print_config_resolves_and_exits_before_backend() {
        let args = Args::try_parse_from(["llxprt-code-rs", "--print-config"]).unwrap();
        assert!(
            args.print_config,
            "main dispatches this flag before profiler/backend setup"
        );
    }
    #[test]
    fn max_tool_calls_accepts_unlimited_with_or_without_equals() {
        for (arguments, expected) in [
            (vec!["llxprt-code-rs", "--max-tool-calls", "-1"], -1),
            (vec!["llxprt-code-rs", "--max-tool-calls=-1"], -1),
            (vec!["llxprt-code-rs", "--max-tool-calls", "17"], 17),
            (vec!["llxprt-code-rs", "--max-tool-calls=17"], 17),
        ] {
            let args = Args::try_parse_from(arguments).unwrap();
            assert_eq!(args.max_tool_calls, Some(expected));
        }
    }

    /// Issue 272: the diagnostic's option set is derived from the command definition, so it
    /// is complete without a hand-maintained list, and it can only ever name parser-owned
    /// spellings. Unknown arguments are never echoed.
    #[test]
    fn sanitized_diagnostics_cover_the_whole_command_and_never_echo_argv() {
        use super::{recognized_option_spellings, sanitized_clap_diagnostic};

        let spellings = recognized_option_spellings();
        for expected in [
            "--emit",
            "--max-tool-calls",
            "--model-params-mode",
            "--print-config",
            "--session",
            "--turn",
        ] {
            assert!(spellings.contains(expected), "missing {expected}");
        }
        assert!(!spellings.contains("--SECRET_SENTINEL"));
        assert!(!spellings.contains("-1"));

        let named = Args::try_parse_from(["llxprt-code-rs", "--emit", "not-a-phase"]).unwrap_err();
        let message = sanitized_clap_diagnostic(&named);
        assert!(message.contains("--emit"), "{message:?}");

        let unknown = Args::try_parse_from(["llxprt-code-rs", "--SECRET_SENTINEL"]).unwrap_err();
        assert_eq!(sanitized_clap_diagnostic(&unknown), "unknown argument");
    }

    #[test]
    fn print_config_parses_the_digest_size_floor_flag() {
        let args = Args::try_parse_from([
            "llxprt-code-rs",
            "--print-config",
            "--digest-size-floor",
            "4096",
        ])
        .unwrap();
        assert_eq!(args.digest_size_floor, Some(4096));
    }
}
