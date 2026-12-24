//! llxprt profile model and parsing.
//!
//! Mirrors the on-disk shape used by llxprt-code: a standard profile carries
//! `provider`, `model`, `modelParams`, and `ephemeralSettings` (which holds
//! base-url, auth-keyfile, limits, and dotted reasoning keys).
//!
//! Parsing is strict for the fields we bind: `ephemeralSettings` and `modelParams`
//! must be JSON objects when present, and every known field must have the right scalar
//! type. A wrong-typed or non-object value is a parsing error, never a silent ignore.

/// Keys that change the response shape this client cannot parse (a multi-choice
/// body). They are recognized-but-unapplied: refused with the shape as the why
/// on every Chat-family target and in every acceptance mode. Everything else
/// the parser does not type travels verbatim.
pub(crate) const RESPONSE_SHAPE_KEYS: &[&str] = &["n", "best_of"];

mod anthropic;
mod chat;
mod codex;
mod compression;
pub use compression::CompressionSettings;
mod host;
mod openai_responses;
mod parsing;
pub(crate) use parsing::{validate_bucket_name, OAuthPolicy};
/// Provider-neutral settings carriers: read by `model_api` when it interprets a
/// parsed profile, so the types are visible at the crate boundary but the parse
/// itself stays private.
pub mod provider_settings;
mod selection;
use std::collections::BTreeMap;
use std::path::Path;

/// Re-export: std_profile_dir stays published from profile for existing consumers.
pub use crate::config::std_profile_dir;

/// Parsed profile.
#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub provider: String,
    pub model: String,
    pub model_params: ModelParams,
    pub ephemeral: EphemeralSettings,
    /// Provider identity as documented on disk, plus the optional `api`/`transport`
    /// selectors. This is *what the operator wrote*, not a resolved backend target:
    /// `model_api` owns resolution and compatibility.
    pub provider_selection: crate::target::ProviderId,
    pub api_selection: Option<crate::target::ApiSelector>,
    pub(crate) auth: Option<OAuthPolicy>,
    /// Provider-scoped settings carried neutrally; `model_api` interprets these
    /// into backend drafts.
    pub(crate) anthropic_settings: Option<provider_settings::AnthropicSettings>,
    pub(crate) codex_settings: Option<provider_settings::CodexResponsesSettings>,
    pub(crate) openai_responses_settings: Option<provider_settings::OpenAiResponsesSettings>,
    /// Chat targets only: a dsflash marker is present without the
    /// `modelParams.chat_template_kwargs` discriminator.
    pub(crate) chat_missing_discriminator: Option<String>,
}

/// Parsed model parameters. Applicability is checked for the resolved provider/API
/// before construction; parsing a typed value does not promise every wire supports it.
#[derive(Debug, Clone, Default)]
pub struct ModelParams {
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    /// Anthropic Messages constructor field only. Chat does not type it: a Chat
    /// `top_k`/`topK` travels through `forwarded` like any other key.
    pub top_k: Option<u64>,
    pub seed: Option<u64>,
    /// The max-output family declared inside `modelParams`: an alias of the
    /// `ephemeralSettings` max-output spellings, folded into the single resolved
    /// cap by the Chat parse (disagreeing values reject).
    pub max_output_tokens: Option<u64>,
    /// The structural dsflash discriminator: a bounded kwargs object. Presence
    /// selects the dsflash Chat settings variant regardless of the profile name.
    pub chat_template_kwargs: Option<ChatTemplateKwargsSpec>,
    /// `modelParams` keys this parser does not itself type, carried verbatim with
    /// their JSON values. The profile stays lossless here; `model_api` owns whether
    /// they are forwarded on the provider wire, checked against the model registry,
    /// or refused.
    pub forwarded: BTreeMap<String, serde_json::Value>,
    /// Recognized keys this build does not serialize. Recorded, never silently
    /// dropped: every name reaches
    /// the operator through the acceptance policy on the `model_api` side.
    pub unsupported: Vec<String>,
}

/// Host-side mirror of the vendored `chat_template_kwargs` wire object: validated
/// values only, never raw profile strings.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTemplateKwargsSpec {
    pub enable_thinking: bool,
    pub reasoning_effort: Option<DsflashEffort>,
}

/// The dsflash six-value wire effort enum (`reasoning.effort` must agree with the
/// kwargs `reasoning_effort` when both are present).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DsflashEffort {
    Minimal,
    Low,
    Medium,
    High,
    Xhigh,
    Max,
}

impl DsflashEffort {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_wire_str(&self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }
}

/// One round of assistant/tool history.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ToolCallRecord {
    pub name: String,
    pub args: String,
    pub ok: bool,
    pub result: String,
}

/// The endpoint base URL after validation.
///
/// The **full** URL is kept verbatim for the transport and strict validation. Its path may
/// be empty, `/`, `/v1`, `/chat/completions`, or any nested prefix of the final
/// chat-completions route (for example `/api/paas/v4` or `/serverless/v1`); it carries no
/// userinfo, query, or fragment. Every rendering for
/// `Debug`/`Display`/errors goes through the redacted
/// `scheme://host:port` form, which never carries userinfo, query, fragment, or the
/// path.
#[derive(Clone)]
pub struct RedactedUrl {
    /// Full normalized URL, used only for transport and validation, never rendered.
    full: String,
    /// Redacted `scheme://host:port` form for `Debug`/`Display`/errors.
    display: String,
}

impl std::fmt::Debug for RedactedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RedactedUrl").field(&self.display).finish()
    }
}

impl RedactedUrl {
    /// Parse and validate an endpoint URL. It must be absolute HTTP(S), have a host, and carry
    /// no userinfo, query, or fragment. Errors never include the supplied value.
    pub fn parse(raw: &str) -> Result<RedactedUrl, String> {
        parse_url(raw)
    }

    /// Construct the redacted transport value before validation. This remains crate-private so
    /// public callers cannot create an invalid endpoint value; model construction still validates
    /// it again at the transport boundary.
    pub(crate) fn from_unvalidated(raw: &str) -> RedactedUrl {
        let trimmed = raw.trim();
        RedactedUrl {
            display: crate::redact::redact_url(trimmed),
            full: trimmed.to_string(),
        }
    }

    /// The redacted rendering: scheme + host + port only, never path/query/fragment or
    /// userinfo.
    pub fn as_display(&self) -> &str {
        &self.display
    }

    /// The full URL (with its path prefix) for the transport only. Never render this.
    pub(crate) fn full(&self) -> &str {
        &self.full
    }
}

impl std::fmt::Display for RedactedUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.display)
    }
}

/// Parse a URL strictly: it must be an absolute `http://` or `https://` URL with a
/// host, carrying no userinfo, no query, and no fragment. The normalized URL is
/// returned in redacted (scheme://host:port) form.
pub(crate) fn parse_url(raw: &str) -> Result<RedactedUrl, String> {
    let trimmed = raw.trim();
    let u = url::Url::parse(trimmed)
        .map_err(|_| "must be an absolute http:// or https:// URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("must use http:// or https://".to_string());
    }
    // Reject any userinfo, including a password-only `:password@host` form where the
    // username is empty but a password is present.
    if !u.username().is_empty() {
        return Err("URL must not carry credentials (user@host)".to_string());
    }
    if u.password().is_some() {
        return Err("URL must not carry credentials (:password@host)".to_string());
    }
    if u.query().is_some() {
        return Err("URL must not carry a query".to_string());
    }
    if u.fragment().is_some() {
        return Err("URL must not carry a fragment".to_string());
    }
    if u.host_str().is_none() || u.host_str().unwrap_or("").is_empty() {
        return Err("URL must have a host".to_string());
    }
    Ok(RedactedUrl::from_unvalidated(trimmed))
}

/// The declared per-prompt tool-call budget parsed from
/// `ephemeralSettings.maxToolCallsPerPrompt`.
///
/// Accepted on all provider targets: `-1` maps to `Unlimited`, an integer
/// from 1 through 512 maps to `Limited`, and an absent key stays `Unset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MaxToolCalls {
    /// The `maxToolCallsPerPrompt` key was absent from `ephemeralSettings`.
    #[default]
    Unset,
    /// A bounded budget of `n` tool calls per prompt (`1..=512`).
    Limited(usize),
    /// `-1`: no tool-call budget; the turn is capped by the other limits only.
    Unlimited,
}

/// The default per-prompt tool-call budget: applied when neither the CLI flag
/// nor the profile field declares one (the historical hardcoded 16).
pub const DEFAULT_CALLS: usize = 16;

/// Default and hard ceiling for a single shell command. The two-hour ceiling matches
/// the profile task-timeout policy, while keeping every command finite even when a
/// turn has no wall-clock budget.
pub const DEFAULT_SHELL_TIMEOUT_SECONDS: u64 = 120;
pub const MAX_SHELL_TIMEOUT_SECONDS: u64 = 7_200;

/// Every `reasoning.effort` value OpenAI documents for the Responses API. Which
/// values a model accepts is model-dependent; the provider rejects unsupported ones.
pub(crate) const OPENAI_REASONING_EFFORTS: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

impl MaxToolCalls {
    /// Strict parse in the file's sibling-key error style: only a JSON
    /// integer is accepted; 0, out-of-range values, strings, floats, and
    /// objects are profile-load errors.
    pub fn parse(value: &serde_json::Value, name: &str) -> Result<Self, String> {
        let n = value.as_i64().ok_or_else(|| {
            format!("profile {name:?}: 'maxToolCallsPerPrompt' must be an integer")
        })?;
        if n == -1 {
            Ok(Self::Unlimited)
        } else if (1..=512).contains(&n) {
            Ok(Self::Limited(n as usize))
        } else {
            Err(format!(
                "profile {name:?}: 'maxToolCallsPerPrompt' must be -1 or an integer from 1 through 512"
            ))
        }
    }
}

/// Resolve the effective per-prompt tool-call budget: the CLI
/// `--max-tool-calls` flag wins over the profile `maxToolCallsPerPrompt`
/// field, and an absent profile field falls back to [`DEFAULT_CALLS`].
///
/// Returns `None` for an unlimited budget (`-1`) and `Some(n)` for a bounded
/// one. Out-of-range CLI values (`0` or above 512) are rejected upstream as
/// CLI usage errors; treated defensively as absent here.
pub fn resolve_max_tool_calls(cli: Option<i64>, profile: MaxToolCalls) -> Option<usize> {
    match cli {
        Some(-1) => None,
        Some(n) if (1..=512).contains(&n) => Some(n as usize),
        _ => match profile {
            MaxToolCalls::Unlimited => None,
            MaxToolCalls::Limited(n) => Some(n),
            MaxToolCalls::Unset => Some(DEFAULT_CALLS),
        },
    }
}

/// Image preprocessing is owned by the external host: this runtime accepts text/tool
/// prompts and neither loads images nor resizes them. Preserve the numeric host policy
/// without projecting it into provider requests or shell execution.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostImageResizeSettings {
    pub max_long_edge: Option<serde_json::Number>,
    pub max_short_edge: Option<serde_json::Number>,
    pub max_pixels: Option<serde_json::Number>,
}

/// Transport + request settings from a profile's `ephemeralSettings`.
#[derive(Clone, Default)]
pub struct EphemeralSettings {
    /// Session prompt-cache routing, enabled when absent.
    pub prompt_caching: Option<provider_settings::PromptCachingSetting>,
    pub base_url: Option<RedactedUrl>,
    /// Redacted keyfile rendering (basename only) for `Debug`/errors.
    pub auth_keyfile: Option<String>,
    /// The raw inline `auth-key` bytes, preserved for the transport. Never rendered.
    pub auth_key: Option<String>,
    pub context_limit: Option<u64>,
    pub compression: CompressionSettings,
    pub shell_timeouts: crate::tools::ShellTimeoutPolicy,
    pub host_image_resize: HostImageResizeSettings,
    pub max_output_tokens: Option<u64>,
    /// `ephemeralSettings.maxTurnsPerPrompt`: `-1` = unlimited (no round cap), as is an
    /// absent knob; a positive integer caps the rounds.
    pub max_turns_per_prompt: Option<i64>,
    /// `ephemeralSettings.maxToolCallsPerPrompt`: `-1` = unlimited, else `1..=512`.
    pub max_tool_calls_per_prompt: MaxToolCalls,
    /// `ephemeralSettings.loopDetectionEnabled`: exact `false` is accepted
    /// metadata; `true` and non-boolean values reject, because this runtime's
    /// loop detection is not configurable from a profile.
    pub loop_detection_enabled: Option<bool>,
    pub timeout_ms: Option<u64>,
    /// Non-Codex `shell-default-timeout-seconds`: positive seconds used when a tool call
    /// omits `timeout_seconds`.
    pub shell_default_timeout_seconds: Option<u64>,
    /// Non-Codex `shell-max-timeout-seconds`: positive per-command ceiling. Both shell
    /// timeout settings are bounded by [`MAX_SHELL_TIMEOUT_SECONDS`].
    pub shell_max_timeout_seconds: Option<u64>,
    /// The original keyfile path (redacted for display travel; the parent directory and
    /// final component are never both shown if one of them looks like a key name).
    pub auth_keyfile_orig: Option<String>,
    /// Recognized but intentionally ignored settings (never forwarded to the transport).
    pub flags: BTreeMap<String, bool>,
    /// Recognized request-side notes we keep for the system prompt (reasoning effort,
    /// etc). These are **prompt notes only**; the transport never receives them.
    pub prompt_notes: BTreeMap<String, String>,
    /// Unsupported keys that would change output if ignored.
    pub unsupported: Vec<String>,
    /// `ephemeralSettings.streaming`: the sibling enum member (`enabled` or
    /// `disabled`), accepted as inert metadata. This runtime always sends
    /// non-streaming Chat Completions, so the value is never forwarded and never
    /// selects a transport mode; any other spelling rejects at parse time.
    pub streaming: Option<String>,
    /// Validated `tools.disabled` entries.
    /// Registered Rust tools never appear here (the parser rejects them); the names
    /// that remain refer to host-side tools this runtime does not register.
    pub disabled_tools: Vec<String>,
    /// `auth-key-name`: the named provider key reference (an env selector and a
    /// secure-store account). The name is a credential surface: deferred to
    /// credential-policy resolution so endpoint validation (class 2) reports
    /// first; it is held only for resolution and never rendered (see
    /// [`Profile::auth_key_name`]).
    pub(crate) auth_key_name: Option<String>,
    /// Dsflash marker / ordinary sibling Chat settings, structurally typed:
    /// presence makes the profile a dsflash candidate regardless of its name,
    /// and on a plain Chat target the same fields are recorded as inert
    /// host-side no-ops rather than rejected.
    pub shell_replacement: Option<bool>,
    pub stream_idle_timeout_ms: Option<u64>,
    pub reasoning_enabled: Option<bool>,
    pub reasoning_include_in_response: Option<bool>,
    pub reasoning_include_in_context: Option<bool>,
    pub reasoning_strip_from_context_none: bool,
    /// Raw `reasoning.effort` (bounded); the dsflash variant validates it against
    /// the six-value enum, Standard Chat keeps the legacy effort prompt note.
    pub reasoning_effort: Option<String>,
    /// `reasoning.effortWireFormat: "openai"` on a Standard Chat profile: send
    /// `reasoning.effort` as the top-level Chat Completions `reasoning_effort`
    /// field instead of a prompt note.
    pub chat_reasoning_effort_on_wire: bool,
    /// The Chat body's `reasoning` object, present only when an `"openrouter"`
    /// reasoning wire format has something to send.
    pub chat_reasoning: Option<serde_json::Map<String, serde_json::Value>>,
    /// Raw `tool-format`/`toolFormat` (equal-value aliases); normalized value
    /// `auto`/`openai` is accepted, anything else rejects at target-settings time.
    pub tool_format: Option<String>,
}

impl std::fmt::Debug for EphemeralSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let prompt_note_keys = self.prompt_notes.keys().collect::<Vec<_>>();
        f.debug_struct("EphemeralSettings")
            .field("base_url", &self.base_url)
            .field("auth_keyfile", &"[redacted keyfile]")
            .field("auth_key", &"[redacted]")
            .field("auth_keyfile_orig", &"[redacted keyfile]")
            .field("context_limit", &self.context_limit)
            .field("compression", &self.compression)
            .field("shell_timeouts", &self.shell_timeouts)
            .field("host_image_resize", &self.host_image_resize)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("max_turns_per_prompt", &self.max_turns_per_prompt)
            .field("max_tool_calls_per_prompt", &self.max_tool_calls_per_prompt)
            .field("loop_detection_enabled", &self.loop_detection_enabled)
            .field("timeout_ms", &self.timeout_ms)
            .field(
                "shell_default_timeout_seconds",
                &self.shell_default_timeout_seconds,
            )
            .field("shell_max_timeout_seconds", &self.shell_max_timeout_seconds)
            .field("flags", &self.flags)
            .field("prompt_note_keys", &prompt_note_keys)
            .field("unsupported", &self.unsupported)
            .field("streaming", &self.streaming)
            .field("disabled_tools", &self.disabled_tools)
            .field("auth_key_name", &self.auth_key_name.is_some())
            .field("shell_replacement", &self.shell_replacement)
            .field("stream_idle_timeout_ms", &self.stream_idle_timeout_ms)
            .field("reasoning_enabled", &self.reasoning_enabled)
            .field(
                "reasoning_include_in_response",
                &self.reasoning_include_in_response,
            )
            .field(
                "reasoning_include_in_context",
                &self.reasoning_include_in_context,
            )
            .field(
                "reasoning_strip_from_context_none",
                &self.reasoning_strip_from_context_none,
            )
            .field("reasoning_effort", &self.reasoning_effort)
            .field(
                "chat_reasoning_effort_on_wire",
                &self.chat_reasoning_effort_on_wire,
            )
            .field("chat_reasoning", &self.chat_reasoning)
            .field("tool_format", &self.tool_format)
            .finish()
    }
}

impl Profile {
    /// The named provider key reference from `ephemeralSettings.auth-key-name`, if
    /// present. The value names a credential, so it only ever feeds resolution; it is
    /// never rendered, logged, or echoed in an error.
    pub fn auth_key_name(&self) -> Option<&str> {
        self.ephemeral.auth_key_name.as_deref()
    }

    /// Chat targets only: the lexicographically first normalized dsflash marker
    /// path when a marker is present without the `modelParams.chat_template_kwargs`
    /// discriminator. The fixed diagnostic text names the marker, so callers render
    /// it verbatim and never derive it from a profile name.
    pub fn chat_missing_discriminator(&self) -> Option<&str> {
        self.chat_missing_discriminator.as_deref()
    }

    /// Load and parse a profile from a file path.
    pub fn load_file(path: &Path) -> Result<Profile, String> {
        use std::io::Read as _;
        let mut file = crate::safe_file::open_regular_nofollow(path)
            .map_err(|_| "profile file could not be read as a regular file".to_string())?;
        // The profile is read bounded (`cap + 1`) **before** any parse. 4096
        // bytes is the accepted profile cap; a longer file is a config error with a
        // fixed message, never an unbounded read nor an unbounded parse.
        let mut buf = Vec::with_capacity(MAX_PROFILE_FILE_BYTES.min(4096) + 1);
        file.by_ref()
            .take((MAX_PROFILE_FILE_BYTES as u64) + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("profile file could not be read: {e}"))?;
        if buf.len() > MAX_PROFILE_FILE_BYTES {
            return Err(crate::redact::PROFILE_FILE_CAP_MESSAGE.to_string());
        }
        let raw =
            String::from_utf8(buf).map_err(|_| "invalid profile file: not UTF-8".to_string())?;
        let parsed: serde_json::Value =
            serde_json::from_str(&raw).map_err(|e| format!("invalid JSON: {e}"))?;
        parse_profile_value(&parsed, &path.display().to_string())
    }
}

/// The maximum bytes for a profile model name (`model` string). A model name is a
/// provider-surface value used only for the request; a longer value is rejected with the
/// fixed message [`crate::redact::MODEL_NAME_CAP_MESSAGE`].
pub const MAX_MODEL_NAME_BYTES: usize = 512;

/// The fixed cap (bytes) for one profile JSON file. A file at most 4096 bytes is
/// parsed; a larger file is rejected with the fixed message
/// [`crate::redact::PROFILE_FILE_CAP_MESSAGE`] before the JSON is parsed.
pub const MAX_PROFILE_FILE_BYTES: usize = crate::redact::MAX_PROFILE_FILE_BYTES;

fn validate_model_name(model: &str, name: &str) -> Result<(), String> {
    if model.len() > MAX_MODEL_NAME_BYTES {
        return Err(crate::redact::MODEL_NAME_CAP_MESSAGE.to_string());
    }
    if model.trim().is_empty() {
        return Err(format!(
            "profile {name:?}: 'model' must not be empty or whitespace-only"
        ));
    }
    if model.chars().any(char::is_control) {
        return Err(format!(
            "profile {name:?}: 'model' must not contain control characters"
        ));
    }
    Ok(())
}

pub fn parse_profile_value(value: &serde_json::Value, name: &str) -> Result<Profile, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| format!("profile {name:?} must be a JSON object"))?;
    parsing::validate_top_level(obj, name)?;

    let provider_value = obj
        .get("provider")
        .ok_or_else(|| format!("profile {name:?} missing 'provider'"))?;
    let auth = obj
        .get("auth")
        .map(|value| parsing::parse_auth(value, provider_value))
        .transpose()?;
    let provider_id = crate::target::ProviderId::parse(provider_value, name)?;
    let provider = provider_id.as_str().to_string();

    let model = obj
        .get("model")
        .ok_or_else(|| format!("profile {name:?} missing 'model'"))?;
    let model = model
        .as_str()
        .ok_or_else(|| format!("profile {name:?}: 'model' must be a string"))?;
    validate_model_name(model, name)?;
    let model = model.to_string();

    // The profile stays provider-neutral here: selectors are recorded as written and
    // provider-scoped settings are carried as validated neutral data. `model_api`
    // resolves the backend target and interprets those settings.
    let selection = selection::parse(provider_id, obj.get("ephemeralSettings"), name)?;
    let provider_settings::ParsedProviderSettings {
        mut ephemeral,
        model_params,
        anthropic_settings,
        codex_settings,
        openai_responses_settings,
        chat_missing_discriminator,
    } = provider_settings::parse(obj, name, &selection)?;
    ephemeral.compression = compression::parse(
        obj.get("ephemeralSettings").and_then(|v| v.as_object()),
        name,
    )?;
    ephemeral
        .unsupported
        .retain(|key| !compression::is_key(key));
    let shell_default = ephemeral
        .shell_default_timeout_seconds
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECONDS);
    let shell_max = ephemeral
        .shell_max_timeout_seconds
        .unwrap_or(DEFAULT_SHELL_TIMEOUT_SECONDS);
    if shell_default > shell_max {
        return Err(format!(
            "profile {name}: 'shell-default-timeout-seconds' must not exceed 'shell-max-timeout-seconds'"
        ));
    }

    Ok(Profile {
        name: name.to_string(),
        provider,
        model,
        model_params,
        ephemeral,
        provider_selection: selection.provider,
        api_selection: selection.api,
        auth,
        anthropic_settings,
        codex_settings,
        openai_responses_settings,
        chat_missing_discriminator,
    })
}

/// Is the profile's parsed URL a plaintext HTTP one (used for the opt-in gate)? Only
/// ever consults the redacted stored rendering.
pub fn is_plaintext_url(u: &RedactedUrl) -> bool {
    u.as_display().starts_with("http://")
}

#[cfg(test)]
mod max_tool_calls_tests;
#[cfg(test)]
mod tests;
