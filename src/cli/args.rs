use clap::Parser;
use std::path::PathBuf;

/// CLI arguments. Doc comments surface in `--help`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "llxprt-code-rs",
    version,
    about = "Headless coding agent. One JSON result by default; --jsonl opts into streaming.",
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
    /// Exact conversation name here, or session ID: a safe identifier of [A-Za-z0-9_-]; no '/', '.', '..'.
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

    /// Select a named prompt directory under prompts/ (default: default).
    #[arg(long, value_name = "NAME")]
    pub promptset: Option<String>,
    #[arg(skip)]
    pub avoid_emoji: bool,

    /// Use filesystem OAuth storage (0700 directory, 0600 files), never Keychain.
    #[arg(long, alias = "local-auth")]
    pub localoauth: bool,

    /// Run agent tools in the named persistent container environment
    /// (`llxprt-env attach`). Local sessions omit this flag.
    #[arg(long, value_name = "NAME")]
    pub container: Option<String>,

    /// Sign in using device authorization and exit. Saves to the macOS keychain
    /// by default, or to filesystem storage with --localoauth.
    #[arg(long, conflicts_with_all = ["prompt", "print_config", "mem_profile"])]
    pub oauth_login: bool,

    /// Bucket to sign in to with --oauth-login. Defaults to 'default'. The
    /// filesystem store supports only 'default'; the keychain supports any
    /// valid bucket name.
    #[arg(
        long,
        value_name = "NAME",
        requires = "oauth_login",
        default_value = "default"
    )]
    pub oauth_bucket: String,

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
