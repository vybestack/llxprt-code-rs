//! Profile resolution and model configuration.
//!
//! Key precedence (matching llxprt-code for *named* profiles): a named profile's
//! `auth-keyfile`/`auth-key` wins over `settings.json` `providerKeyfiles` defaults.
//! A *file* profile (`--profile-load`) must carry its own `auth-key`/`auth-keyfile`; it
//! never falls back to ambient `settings.json` credentials when both are absent.
//!
//! `dsflash-mi300x` uses a remote plaintext HTTP endpoint on purpose. Named *or* file
//! profiles must pass the documented `--allow-insecure-http` opt-in to use any `http://`
//! URL that is not a loopback address; HTTPS (any host) and loopback HTTP stay allowed,
//! and remote `http://` is rejected without the opt-in.
//!
//! Credential-less mode: a profile whose base URL is loopback and that carries no
//! `auth-key`/`auth-keyfile` resolves to the empty key. Local OpenAI-compatible servers
//! (LM Studio, ollama, llama.cpp server) accept any or no key, so neither the file-profile
//! refusal nor an ambient `settings.json` read applies to them.
//!
//! Keys are only ever held inside [`ModelConfig`] and are never logged or persisted.

use crate::profile::{std_profile_dir, ModelParams, Profile};
use thiserror::Error;

/// Error type for profile/settings resolution and model construction.
#[derive(Debug, Error)]
pub enum ModelError {
    #[error("profile resolution failed: {0}")]
    Resolve(String),
    #[error("settings.json read failed: {0}")]
    SettingsRead(String),
    #[error("auth keyfile path not set")]
    NoKeyfile,
    #[error("auth keyfile not readable: {0}")]
    KeyfileUnreadable(String),
    #[error("auth key missing or empty")]
    NoAuth,
    #[error("{0}")]
    CredentialRejected(String),
    #[error("base-url missing in profile ephemeral settings")]
    NoBaseUrl,
    #[error("unsupported or invalid endpoint: {0}")]
    InvalidEndpoint(String),
    #[error(
        "provider {0} selects a non-chat-completions API; this path supports chat completions only"
    )]
    UnsupportedApiSelection(String),
    #[error("insecure http base-url requires --allow-insecure-http")]
    InsecureHttp,
    #[error("file profile cannot fall back to settings.json credentials")]
    NoProfileAuth,
    #[error("unsupported profile setting(s): {0}")]
    UnsupportedSetting(String),
    #[error("{0}")]
    RefusedSetting(String),
}

/// Outcome of resolving a named profile.
#[derive(Debug)]
pub enum ResolveOutcome {
    Loaded(Box<Profile>),
    Missing(String),
}

/// Resolver for named profiles from the llxprt-code profiles directory.
pub struct ProfileResolver;

fn profile_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

impl ProfileResolver {
    /// Load a named profile from `<config>/profiles/<name>.json`.
    pub fn load(&self, name: &str) -> Result<ResolveOutcome, ModelError> {
        // The name-validity check is pure: an invalid name is Missing regardless of
        // whether the configuration root can be resolved.
        if !profile_name_is_valid(name) {
            return Ok(ResolveOutcome::Missing(name.to_string()));
        }
        let config_root = std_profile_dir().map_err(ModelError::Resolve)?;
        self.load_in(name, &config_root)
    }

    pub(crate) fn load_in(
        &self,
        name: &str,
        config_root: &std::path::Path,
    ) -> Result<ResolveOutcome, ModelError> {
        if !profile_name_is_valid(name) {
            return Ok(ResolveOutcome::Missing(name.to_string()));
        }
        let path = config_root.join("profiles").join(format!("{name}.json"));
        if !path.exists() {
            return Ok(ResolveOutcome::Missing(name.to_string()));
        }
        let mut profile = Profile::load_file(&path).map_err(ModelError::Resolve)?;
        profile.name = name.to_string();
        Ok(ResolveOutcome::Loaded(Box::new(profile)))
    }
}

/// Expand a leading `~/` to the user's home directory; leaves other paths untouched.
pub fn tilde_expand(p: &str) -> String {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
            return std::path::PathBuf::from(home)
                .join(rest)
                .display()
                .to_string();
        }
    }
    p.to_string()
}

fn read_keyfile_bounded(path: &str) -> Result<String, ModelError> {
    // The inline path itself is a credential surface and must never appear in an error.
    if path.as_bytes().contains(&0) {
        return Err(ModelError::NoAuth);
    }
    let expanded = tilde_expand(path);
    // A raw NUL byte in the tilde-expanded path is rejected before open; the
    // expanded path is a credential surface and never appears in an error.
    if expanded.as_bytes().contains(&0) {
        return Err(ModelError::NoAuth);
    }
    if expanded.is_empty() {
        return Err(ModelError::NoAuth);
    }
    // The *expanded* keyfile path carries the full expanded byte count; a path over
    // [`crate::redact::MAX_KEYFILE_PATH_BYTES`] is rejected before opening, with a
    // fixed path-free refusal. The original and expanded path forms are both
    // credential surfaces and never travel.
    if expanded.len() > crate::redact::MAX_KEYFILE_PATH_BYTES {
        return Err(ModelError::CredentialRejected(
            crate::redact::KEY_PATH_CAP_MESSAGE.to_string(),
        ));
    }
    // The keyfile is read bounded (`cap + 1`) **before** any UTF-8/trim. The
    // content is capped at [`crate::redact::MAX_KEY_BYTES`] bytes; 4096 bytes
    // is accepted and exact-replaced by the scrubber. 4097 bytes is rejected with the
    // fixed path-free refusal, before the adapter is constructed.
    let mut bytes = Vec::with_capacity(crate::redact::MAX_KEY_BYTES + 1);
    use std::io::Read as _;
    let file = crate::safe_file::open_regular_nofollow(std::path::Path::new(&expanded))
        .map_err(|_| ModelError::KeyfileUnreadable(UNREADABLE.to_string()))?;
    file.take((crate::redact::MAX_KEY_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ModelError::KeyfileUnreadable(UNREADABLE.to_string()))?;
    if bytes.len() > crate::redact::MAX_KEY_BYTES {
        return Err(ModelError::CredentialRejected(
            crate::redact::KEY_CAP_MESSAGE.to_string(),
        ));
    }
    let content = String::from_utf8(bytes).map_err(|_| ModelError::NoAuth)?;
    let key = content.trim();
    if key.is_empty() {
        return Err(ModelError::NoAuth);
    }
    // The trimmed key never grows, so the 4096 cap still holds on the returned key.
    // The raw content carried a NUL byte.
    if key.as_bytes().contains(&0) {
        return Err(ModelError::NoAuth);
    }
    Ok(key.to_string())
}

/// A fixed, path-free message for an unreadable keyfile. The path value never travels.
const UNREADABLE: &str = "the auth keyfile could not be read; check that it exists and is readable";

/// Resolved model configuration. The API key is only ever held within this struct. It is
/// redacted from `Debug` so the credential can never leak into a log or error message.
#[derive(Clone)]
pub struct ModelConfig {
    pub model: String,
    pub base_url: crate::profile::RedactedUrl,
    /// The resolved API key, used only for the transport. Never logged or persisted.
    pub api_key: String,
    /// The resolved auth keyfile path this config used (a credential surface; never echoed).
    pub keyfile_path: Option<String>,
    pub max_output_tokens: Option<u64>,
    pub timeout: Option<std::time::Duration>,
    pub model_params: Option<ModelParams>,
    pub context_limit: Option<u64>,
    /// Chat Completions SSE is opt-in via `ephemeralSettings.streaming: enabled`.
    pub streaming_enabled: bool,
}

impl ModelConfig {
    /// The secret values this config resolves, used by the agent to scrub provider error
    /// text before it reaches CLI output or session persistence. The values are the
    /// accepted key bytes and the keyfile path (both the original and the
    /// tilde-expanded forms), so provider reflection of either path form is scrubbed.
    /// Values live on this config (and the agent), never in process-global state, so
    /// nothing can leak across requests or tests. Duplicate values are avoided.
    pub fn secret_values(&self) -> Vec<String> {
        let mut v = Vec::new();
        let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        if !self.api_key.is_empty()
            && self.api_key.len() <= 4096
            && !self.api_key.as_bytes().contains(&0)
            && seen.insert(self.api_key.clone())
        {
            v.push(self.api_key.clone());
        }
        if let Some(p) = self.keyfile_path.as_deref() {
            if !p.is_empty()
                && p.len() <= 4096
                && !p.as_bytes().contains(&0)
                && seen.insert(p.to_string())
            {
                v.push(p.to_string());
            }
            let expanded = tilde_expand(p);
            if !expanded.is_empty()
                && expanded.len() <= 4096
                && !expanded.as_bytes().contains(&0)
                && seen.insert(expanded.clone())
            {
                v.push(expanded);
            }
        }
        v
    }
}

impl std::fmt::Debug for ModelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ModelConfig")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("api_key", &"[redacted]")
            .field("keyfile_path", &"[redacted keyfile]")
            .field("max_output_tokens", &self.max_output_tokens)
            .field("timeout", &self.timeout)
            .field("model_params", &self.model_params)
            .field("context_limit", &self.context_limit)
            .finish()
    }
}

/// The request parameters handed to SerdesAI (kept out of the adapter to keep it thin).
pub struct SerdeAiParams {
    pub tools: std::sync::Arc<Vec<serdes_ai::tools::ToolDefinition>>,
}

impl SerdeAiParams {
    pub fn to_model_request_parameters(&self) -> serdes_ai::models::ModelRequestParameters {
        serdes_ai::models::ModelRequestParameters {
            tools: self.tools.clone(),
            output_schema: None,
            output_mode: Default::default(),
            allow_text_output: true,
            tool_choice: None,
            stream_usage: false,
        }
    }
}

/// The settings handed to SerdesAI derived from a config.
pub struct SerdeAiSettings<'a> {
    pub timeout: Option<std::time::Duration>,
    pub max_tokens: Option<u64>,
    pub model_params: Option<&'a ModelParams>,
}

impl SerdeAiSettings<'_> {
    pub fn into_model_settings(self) -> serde_ai_core_model_settings::ModelSettings {
        let mut s = serde_ai_core_model_settings::ModelSettings::new();
        s.timeout = self.timeout;
        s.max_tokens = self.max_tokens;
        if let Some(mp) = self.model_params {
            if let Some(t) = mp.temperature {
                s.temperature = Some(t);
            }
            if let Some(tp) = mp.top_p {
                s.top_p = Some(tp);
            }
            if let Some(seed) = mp.seed {
                s.seed = Some(seed);
            }
        }
        s
    }
}

mod serde_ai_core_model_settings {
    pub use serdes_ai::core::ModelSettings;
}

/// Parse and validate a base URL for the OpenAI chat-completions path.
///
/// Returns the normalized URL string. The URL must be an absolute `http://` or
/// `https://` URL with a host, no userinfo (including a password-only `:password@host`
/// form), and no query or fragment. The path may be any sequence of nested path segments
/// (empty, `/`, `/v1`, `/api/paas/v4`, `/serverless/v1`, ...): real OpenAI-compatible
/// providers publish versioned and nested bases, so the rule constrains the shape of the
/// path, not a fixed spelling list. A path that carries the `/chat/completions` suffix in
/// anything but the two documented full-route spellings refuses, as does an empty path
/// segment, so the suffix is never doubled or nested; both refusals are
/// [`ModelError::InvalidEndpoint`] and precede any request.
pub fn parse_base_url(raw: &str) -> Result<String, ModelError> {
    if raw.len() > crate::redact::MAX_ENDPOINT_BYTES {
        return Err(ModelError::InvalidEndpoint(ENDPOINT_CAP.to_string()));
    }
    let u = url::Url::parse(raw.trim()).map_err(|_| ModelError::NoBaseUrl)?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err(ModelError::NoBaseUrl);
    }
    // Reject any userinfo, including a password-only userinfo where the username is
    // empty but a password is present, and any query or fragment (a URL carrying
    // credential-bearing parts like `?api-key=…` must never be accepted).
    if !u.username().is_empty() {
        return Err(ModelError::NoBaseUrl);
    }
    if u.password().is_some() {
        return Err(ModelError::NoBaseUrl);
    }
    if u.query().is_some() {
        return Err(ModelError::NoBaseUrl);
    }
    if u.fragment().is_some() {
        return Err(ModelError::NoBaseUrl);
    }
    if u.host_str().is_none() || u.host_str().unwrap_or("").is_empty() {
        return Err(ModelError::NoBaseUrl);
    }
    if u.path().is_empty() || u.path() == "/" {
        return Ok(u.to_string());
    }
    let path = u.path().trim_end_matches('/');
    // The documented full-route spellings are kept verbatim; every other base has the
    // single `/chat/completions` suffix appended by the route joiner.
    if path == "/chat/completions" || path == "/v1/chat/completions" {
        return Ok(u.to_string());
    }
    // A path that carries the API suffix anywhere else (for example
    // `/inference/v1/chat/completions` or `/chat/completions/v1`) never reaches the
    // route joiner, which would nest or double the suffix.
    if path.contains("/chat/completions") {
        return Err(ModelError::InvalidEndpoint(
            "unsupported or invalid endpoint".to_string(),
        ));
    }
    // `path` starts with `/`, so the first split element is always empty and is skipped.
    // `.`/`..` segments never appear here: `url` normalizes them away while parsing.
    if path
        .strip_prefix('/')
        .unwrap_or(path)
        .split('/')
        .any(str::is_empty)
    {
        return Err(ModelError::InvalidEndpoint(
            "unsupported or invalid endpoint".to_string(),
        ));
    }
    Ok(u.to_string())
}

/// A fixed, path-free message for an over-limit endpoint string. The over-limit value
/// is a provider surface and its bytes never travel.
const ENDPOINT_CAP: &str = "the endpoint URL exceeds the documented byte cap";

/// Whether the base URL's host is a loopback address: `localhost` or the IPv4/IPv6
/// loopback ranges (including bracket-less `::1`).
pub fn classify_loopback(base_url: &str) -> bool {
    let Ok(u) = url::Url::parse(base_url) else {
        return false;
    };
    match u.host() {
        Some(url::Host::Domain(d)) => d.eq_ignore_ascii_case("localhost"),
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// Reject plaintext HTTP unless it is loopback or the explicit opt-in is set.
pub fn check_http_policy(base_url: &str, allow_insecure_http: bool) -> Result<(), ModelError> {
    let u = url::Url::parse(base_url).map_err(|_| ModelError::NoBaseUrl)?;
    if u.scheme() == "http" && !allow_insecure_http && !classify_loopback(base_url) {
        return Err(ModelError::InsecureHttp);
    }
    Ok(())
}

/// Whether an error string is the plaintext-HTTP refusal. This avoids ever echoing the
/// endpoint URL in an error message (the host renders a fixed message instead).
pub fn insecure_http_error(e: &ModelError) -> bool {
    matches!(e, ModelError::InsecureHttp)
}

/// Public strict URL validator (used by the CLI offline gates and tests).
pub fn validate_base_url(base_url: &str) -> Result<(), ModelError> {
    parse_base_url(base_url).map(|_| ())
}

/// The API-kind gate is a pure profile check, so both entry points (`from_profile`
/// and `from_profile_in`) run it before any environment or filesystem access
/// (PLAN.md: configuration errors before provider access). It reads only the
/// provider-neutral selection the parser recorded, via the neutral resolution rule in
/// `crate::target`; the refusal message is unchanged.
fn ensure_chat_api(profile: &Profile) -> Result<(), ModelError> {
    let api = crate::target::resolve_api(profile.provider_selection, profile.api_selection);
    if api != crate::target::ModelApi::ChatCompletions {
        return Err(ModelError::UnsupportedApiSelection(
            profile.provider.clone(),
        ));
    }
    Ok(())
}

impl ModelConfig {
    /// Validate the **full** base URL (including its path prefix) and the plaintext-HTTP
    /// policy. The **display** form hides the path, so it would never exercise the
    /// route rules; the full value is validated and every [`ModelError`] it can return
    /// is already sanitized/value-free.
    pub fn validate_url(&self) -> Result<(), ModelError> {
        validate_base_url(self.base_url.full())
    }

    /// Resolve a full model config from a profile.
    ///
    /// The API-kind gate is a pure profile check, so it runs before this function
    /// resolves the config root: an unsupported API selection is reported without
    /// consulting the environment or the filesystem (PLAN.md: configuration errors
    /// before provider access). `from_profile_in` keeps the same gate for direct
    /// callers that already hold a config root.
    ///
    /// `from_file` marks a `--profile-load` profile: when it carries no
    /// `auth-key`/`auth-keyfile` and its base URL is not loopback it fails rather than
    /// touching `settings.json`.
    pub fn from_profile(
        profile: &Profile,
        from_file: bool,
        allow_insecure_http: bool,
    ) -> Result<ModelConfig, ModelError> {
        ensure_chat_api(profile)?;
        let config_root = std_profile_dir().map_err(ModelError::SettingsRead)?;
        Self::from_profile_in(profile, from_file, allow_insecure_http, &config_root)
    }

    pub(crate) fn from_profile_in(
        profile: &Profile,
        from_file: bool,
        allow_insecure_http: bool,
        config_root: &std::path::Path,
    ) -> Result<ModelConfig, ModelError> {
        ensure_chat_api(profile)?;

        let base_url = profile
            .ephemeral
            .base_url
            .clone()
            .ok_or(ModelError::NoBaseUrl)?;
        if crate::redact::url_has_rejected_parts(base_url.full()) {
            return Err(ModelError::NoBaseUrl);
        }
        let policy_url = base_url.full().to_string();
        validate_base_url(&policy_url)?;
        check_http_policy(&policy_url, allow_insecure_http)?;

        // Credential policy (class 3): a named provider key resolves through the
        // credential env selector then the secure store, after endpoint validation
        // (class 2). The name is a credential surface; the fixed value-free refusal
        // below is the only thing that travels when neither layer holds the key.
        let named_key = profile
            .ephemeral
            .auth_key_name
            .as_deref()
            .map(crate::provider_keys::resolve_named_key)
            .transpose()
            .map_err(|error| ModelError::UnsupportedSetting(error.to_string()))?;

        // Target settings (class 6): a dsflash variant selected on an OpenAI Vercel
        // Chat target, non-`auto`/`openai` tool formats, and the response-shape
        // modelParams keys. Unrecognized ephemeral keys are not refused here: the
        // parser loads them as inert metadata and the single stderr warning at the
        // parse boundary names them.
        let shape: Vec<String> = profile
            .model_params
            .unsupported
            .iter()
            .filter(|key| crate::profile::RESPONSE_SHAPE_KEYS.contains(&key.as_str()))
            .cloned()
            .collect();
        if !shape.is_empty() {
            return Err(ModelError::RefusedSetting(format!(
                "modelParams key(s) {} change the response shape this client cannot parse; it is refused",
                shape.join(", ")
            )));
        }
        if let Some(format) = profile.ephemeral.tool_format.as_deref() {
            if format != "auto" && format != "openai" {
                return Err(ModelError::UnsupportedSetting(format!(
                    "tool-format {format:?} is not one of the accepted values: auto, openai"
                )));
            }
        }

        // Structural dsflash selection (class 6): a dsflash variant selected on an
        // OpenAI Vercel Chat target is an incompatible provider setting; it refuses
        // here, before any settings-file fallback (`resolve_api_key` below). Named-key
        // resolution above may already have run, so this is not "before all credential
        // I/O"; it is before the settings file.
        if !crate::target::dsflash_chat_supported(
            profile.provider_selection,
            crate::target::resolve_api(profile.provider_selection, profile.api_selection),
        ) && profile.model_params.chat_template_kwargs.is_some()
        {
            return Err(ModelError::UnsupportedSetting(
                "dsflash chat settings are not supported on OpenAI Vercel Chat targets".to_string(),
            ));
        }

        let api_key = if let Some(key) = named_key {
            key
        } else {
            resolve_api_key(profile, from_file, config_root)?
        };

        let timeout = profile
            .ephemeral
            .timeout_ms
            .filter(|v| *v > 0)
            .map(std::time::Duration::from_millis);

        // The keyfile path is a credential surface; keep it on the config so the agent can
        // scrub it from provider error text before it reaches CLI output or session
        // persistence. The inline key already carries the key bytes.
        let keyfile_path = profile.ephemeral.auth_keyfile_orig.clone();

        Ok(ModelConfig {
            timeout,
            model: profile.model.clone(),
            base_url,
            api_key,
            keyfile_path,
            max_output_tokens: profile.ephemeral.max_output_tokens,
            context_limit: profile.ephemeral.context_limit,
            model_params: Some(profile.model_params.clone()),
            streaming_enabled: profile.ephemeral.streaming.as_deref() == Some("enabled"),
        })
    }
}

pub(crate) fn resolve_api_key(
    profile: &Profile,
    from_file: bool,
    config_root: &std::path::Path,
) -> Result<String, ModelError> {
    let Some(api_key) = resolve_api_key_opt(profile, from_file, config_root)? else {
        return Ok(String::new());
    };
    if api_key.len() > crate::redact::MAX_KEY_BYTES {
        return Err(ModelError::CredentialRejected(
            crate::redact::KEY_CAP_MESSAGE.to_string(),
        ));
    }
    Ok(api_key)
}

/// Resolve the credential for a profile, or `None` when the profile is credential-less
/// by construction: a loopback endpoint with no `auth-key`/`auth-keyfile` fields. Local
/// OpenAI-compatible servers take any or no key, so the empty key travels (the transport
/// still sends an `Authorization` header only when a key is present).
fn resolve_api_key_opt(
    profile: &Profile,
    from_file: bool,
    config_root: &std::path::Path,
) -> Result<Option<String>, ModelError> {
    let keyfile = profile
        .ephemeral
        .auth_keyfile_orig
        .as_deref()
        .filter(|path| !path.is_empty());
    if keyfile.unwrap_or("").len() > crate::redact::MAX_KEYFILE_PATH_BYTES {
        return Err(ModelError::CredentialRejected(
            crate::redact::KEY_PATH_CAP_MESSAGE.to_string(),
        ));
    }

    let api_key = if let Some(key) = profile.ephemeral.auth_key.as_deref() {
        if key.trim().is_empty() {
            return Err(ModelError::NoAuth);
        }
        Some(key.to_string())
    } else if let Some(path) = keyfile {
        Some(read_credential_path(path)?)
    } else if profile
        .ephemeral
        .base_url
        .as_ref()
        .map(|url| classify_loopback(url.full()))
        .unwrap_or(false)
    {
        None
    } else if from_file {
        return Err(ModelError::NoProfileAuth);
    } else {
        Some(resolve_settings_api_key(&profile.provider, config_root)?)
    };
    Ok(api_key)
}

fn resolve_settings_api_key(
    provider: &str,
    config_root: &std::path::Path,
) -> Result<String, ModelError> {
    let settings = load_settings_json(config_root)?;
    let path = settings
        .provider_keyfiles
        .get(provider)
        .or_else(|| {
            matches!(provider, "openaivercel" | "openai-responses")
                .then(|| settings.provider_keyfiles.get("openai"))
                .flatten()
        })
        .filter(|path| !path.is_empty())
        .ok_or(ModelError::NoKeyfile)?;
    read_credential_path(path)
}

fn read_credential_path(path: &str) -> Result<String, ModelError> {
    if path.as_bytes().contains(&0) {
        return Err(ModelError::KeyfileUnreadable(
            crate::redact::KEY_PATH_CAP_MESSAGE.to_string(),
        ));
    }
    if path.len() > crate::redact::MAX_KEYFILE_PATH_BYTES {
        return Err(ModelError::CredentialRejected(
            crate::redact::KEY_PATH_CAP_MESSAGE.to_string(),
        ));
    }
    read_keyfile_bounded(path)
}

/// Minimal view of `settings.json` used for credential defaults (named profiles only).
#[derive(Debug, Default)]
struct SettingsJson {
    provider_keyfiles: std::collections::BTreeMap<String, String>,
}

fn load_settings_json(config_root: &std::path::Path) -> Result<SettingsJson, ModelError> {
    let path = config_root.join("settings.json");
    // settings.json is read bounded (`cap + 1`) **before** any parse; a larger
    // file is a settings error with a fixed message, never an unbounded read nor an
    // unbounded parse. The over-limit content (which is a credential-default
    // surface) never travels.
    let mut bytes = Vec::with_capacity(crate::redact::MAX_SETTINGS_FILE_BYTES + 1);
    use std::io::Read as _;
    let file = crate::safe_file::open_regular_nofollow(&path)
        .map_err(|_| ModelError::SettingsRead("settings.json could not be read".into()))?;
    file.take((crate::redact::MAX_SETTINGS_FILE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ModelError::SettingsRead("settings.json could not be read".into()))?;
    if bytes.len() > crate::redact::MAX_SETTINGS_FILE_BYTES {
        // A settings file over the documented byte cap is a settings error with a fixed,
        // path-free, value-free message (the over-limit content is a credential-default
        // surface and never travels).
        return Err(ModelError::SettingsRead(
            crate::redact::SETTINGS_FILE_CAP_MESSAGE.to_string(),
        ));
    }
    let raw = String::from_utf8(bytes)
        .map_err(|_| ModelError::SettingsRead("invalid settings.json".into()))?;
    let value: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|_| ModelError::SettingsRead("invalid settings.json".into()))?;
    let map = value
        .get("providerKeyfiles")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let provider_keyfiles = map
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_string())))
        .collect();
    Ok(SettingsJson { provider_keyfiles })
}

#[cfg(test)]
mod tests;
