use crate::adapter::{make_adapter, ChatBackend};
use crate::model::ModelConfig;
use crate::profile::Profile;
use crate::settings::DEFAULT_REQUEST_TIMEOUT;
use serdes_ai_responses::client::OpenResponsesModel;

use super::anthropic_backend::AnthropicBackend;
use super::credentials::CredentialPool;
use super::dependencies::{ConstructorKind, RuntimeDependencies};
use super::model_params::apply_model_params_policy;
use super::responses_backend::ResponsesBackend;

const CODEX_RESPONSES_BETA: &str = "responses=experimental";
const ORIGINATOR: &str = "llxprt-code";

pub(crate) struct ConstructedBackend {
    pub(crate) backend: Box<dyn ChatBackend>,
    pub(crate) secret_values: Vec<String>,
    pub(crate) context_limit: Option<u64>,
    pub(crate) max_rounds: usize,
}

pub(crate) fn construct_backend(
    profile: &Profile,
    session_id: &crate::session::SessionId,
    dependencies: &RuntimeDependencies,
    profile_from_file: bool,
    allow_insecure_http: bool,
    model_params_mode: crate::settings::ModelParamsMode,
) -> Result<ConstructedBackend, String> {
    // The provider-layer seam: interpret the neutral parsed profile once, then
    // select the registration row for the resolved target.
    let resolved = crate::model_api::interpret::ResolvedProfile::interpret(profile)?;
    // The acceptance policy runs after the target resolves: `strict` and
    // `known-model` refuse unowned keys at load, before credentials are read;
    // `loose` (default) forwards unrecognized keys where the wire supports them.
    apply_model_params_policy(profile, &resolved, model_params_mode)?;
    let registration = dependencies
        .registrations()
        .iter()
        .find(|registration| registration.target == resolved.target)
        .ok_or_else(|| "selected model API is not registered".to_string())?;
    let mut constructed = match registration.constructor {
        ConstructorKind::OpenAiChat => construct_chat(
            profile,
            session_id,
            dependencies,
            profile_from_file,
            allow_insecure_http,
        ),
        ConstructorKind::OpenAiResponses => construct_openai_responses(
            profile,
            &resolved,
            session_id,
            dependencies,
            profile_from_file,
            allow_insecure_http,
        ),
        ConstructorKind::AnthropicMessages => construct_anthropic(
            profile,
            &resolved,
            dependencies,
            profile_from_file,
            allow_insecure_http,
        ),
        ConstructorKind::CodexResponses => {
            construct_codex(profile, &resolved, session_id, dependencies)
        }
    }?;
    let accounting = input_accounting(registration.constructor);
    constructed.backend = Box::new(super::cache_observation::ObservedBackend::new(
        Box::new(super::reasoning::BoundBackend::new(
            constructed.backend,
            profile,
        )),
        accounting,
    ));
    Ok(constructed)
}

fn input_accounting(constructor: ConstructorKind) -> super::cache_observation::InputAccounting {
    if matches!(constructor, ConstructorKind::AnthropicMessages) {
        super::cache_observation::InputAccounting::Anthropic
    } else {
        super::cache_observation::InputAccounting::Inclusive
    }
}

/// What [`construct_backend`] would send under, without building a backend: no
/// credential is read and nothing is opened.
pub(crate) fn describe_route(
    profile: &Profile,
    dependencies: &RuntimeDependencies,
    model_params_mode: crate::settings::ModelParamsMode,
) -> Result<
    (
        crate::request_source::ReplayTarget,
        crate::telemetry::bounds::RequestContract,
    ),
    String,
> {
    let resolved = crate::model_api::interpret::ResolvedProfile::interpret(profile)?;
    apply_model_params_policy(profile, &resolved, model_params_mode)?;
    let registration = dependencies
        .registrations()
        .iter()
        .find(|registration| registration.target == resolved.target)
        .ok_or_else(|| "selected model API is not registered".to_string())?;
    let (target, mut contract) = super::reasoning::route(profile);
    contract.input_accounting = input_accounting(registration.constructor)
        .contract_name()
        .into();
    Ok((target, contract))
}

/// The single request-timeout policy consumed at backend construction. The settings
/// resolver writes the resolved value onto the profile as provider data
/// (`ephemeral.timeout_ms`); this helper is the only timeout read in provider code and
/// falls back to the resolver's `DEFAULT_REQUEST_TIMEOUT` when no layer set one (kept
/// for direct construction paths such as tests).
fn resolved_timeout(profile: &Profile) -> std::time::Duration {
    std::time::Duration::from_millis(
        profile
            .ephemeral
            .timeout_ms
            .unwrap_or(DEFAULT_REQUEST_TIMEOUT.as_millis() as u64),
    )
}

fn construct_chat(
    profile: &Profile,
    session_id: &crate::session::SessionId,
    dependencies: &RuntimeDependencies,
    profile_from_file: bool,
    allow_insecure_http: bool,
) -> Result<ConstructedBackend, String> {
    let mut config = ModelConfig::from_profile_in(
        profile,
        profile_from_file,
        allow_insecure_http,
        dependencies.config_home().as_path(),
    )
        .map_err(|error| {
            if crate::model::insecure_http_error(&error) {
                "a plaintext http:// endpoint requires --allow-insecure-http; pass it explicitly to use a remote clear-text endpoint".to_string()
            } else {
                error.to_string()
            }
        })?;
    crate::limits::validate_timeout(config.timeout)?;
    let secret_values = config.secret_values();
    let context_limit = config.context_limit;
    let forwarded = &mut config
        .model_params
        .get_or_insert_with(Default::default)
        .forwarded;
    // The session owns this routing field, not arbitrary model parameters.
    // A Chat `top_k` is already in `forwarded` like any other untyped key.
    forwarded.remove("prompt_cache_key");
    if profile.ephemeral.chat_reasoning_effort_on_wire {
        let effort = profile
            .ephemeral
            .reasoning_effort
            .clone()
            .expect("the Chat parse requires reasoning.effort for the wire format");
        forwarded.insert("reasoning_effort".to_string(), serde_json::json!(effort));
    }
    if let Some(reasoning) = profile.ephemeral.chat_reasoning.clone() {
        forwarded.insert("reasoning".to_string(), reasoning.into());
    }
    if profile.ephemeral.prompt_caching
        != Some(crate::profile::provider_settings::PromptCachingSetting::Off)
    {
        forwarded.insert(
            "prompt_cache_key".to_string(),
            serde_json::json!(session_id.id),
        );
    }
    let backend = make_adapter(&config).map_err(|error| error.to_string())?;
    let max_rounds = resolve_max_rounds(profile)?;
    Ok(ConstructedBackend {
        backend: Box::new(backend),
        secret_values,
        context_limit,
        max_rounds,
    })
}

/// `maxTurnsPerPrompt`: `-1` (and an absent knob, matching the TS ephemerals contract)
/// is unlimited — no round cap; the run still ends on the model's own completion, the
/// tool-call budget, the turn-time budget, and byte/output caps. A positive integer is
/// the cap.
fn resolve_max_rounds(profile: &Profile) -> Result<usize, String> {
    match profile.ephemeral.max_turns_per_prompt {
        None | Some(-1) => Ok(usize::MAX),
        Some(value) if value > 0 => {
            usize::try_from(value).map_err(|_| "resolved maximum turn count is invalid".to_string())
        }
        Some(_) => Err("resolved maximum turn count is invalid".to_string()),
    }
}

fn construct_openai_responses(
    profile: &Profile,
    resolved: &crate::model_api::interpret::ResolvedProfile,
    session_id: &crate::session::SessionId,
    dependencies: &RuntimeDependencies,
    profile_from_file: bool,
    allow_insecure_http: bool,
) -> Result<ConstructedBackend, String> {
    let endpoint = normalize_responses_endpoint(
        profile
            .ephemeral
            .base_url
            .as_ref()
            .map(crate::profile::RedactedUrl::full)
            .unwrap_or("https://api.openai.com/v1"),
    )?;
    crate::model::check_http_policy(endpoint.full(), allow_insecure_http).map_err(|error| {
        if crate::model::insecure_http_error(&error) {
            "a plaintext http:// endpoint requires --allow-insecure-http; pass it explicitly to use a remote clear-text endpoint".to_string()
        } else {
            error.to_string()
        }
    })?;
    let draft = resolved
        .openai_responses
        .as_ref()
        .ok_or_else(|| "OpenAI Responses settings were not resolved".to_string())?;

    // Credential policy after endpoint validation: a named provider key resolves
    // through the credential env selector then the secure store. The name is a
    // credential surface; the fixed value-free refusal is all that travels.
    let named_key = profile
        .ephemeral
        .auth_key_name
        .as_deref()
        .map(crate::provider_keys::resolve_named_key)
        .transpose()
        .map_err(|error| error.to_string())?;

    let api_key = match named_key {
        Some(key) => key,
        None => crate::model::resolve_api_key(
            profile,
            profile_from_file,
            dependencies.config_home().as_path(),
        )
        .map_err(|error| error.to_string())?,
    };
    let keyfile_path = profile.ephemeral.auth_keyfile_orig.clone();
    let secret_config = ModelConfig {
        model: profile.model.clone(),
        base_url: endpoint.clone(),
        api_key: api_key.clone(),
        keyfile_path,
        max_output_tokens: profile.ephemeral.max_output_tokens,
        timeout: Some(resolved_timeout(profile)),
        model_params: Some(profile.model_params.clone()),
        context_limit: profile.ephemeral.context_limit,
        streaming_enabled: false,
    };
    let secret_values = secret_config.secret_values();
    let model = serdes_ai::models::openai::OpenAIResponsesModel::new(&profile.model, api_key)
        .with_base_url(responses_transport_base(&endpoint))
        .with_settings(draft.finalize(session_id))
        .with_timeout(resolved_timeout(profile));
    let model_settings = serdes_ai::ModelSettings {
        max_tokens: profile.ephemeral.max_output_tokens,
        temperature: profile.model_params.temperature,
        top_p: profile.model_params.top_p,
        timeout: Some(resolved_timeout(profile)),
        ..Default::default()
    };
    crate::limits::validate_timeout(model_settings.timeout)?;
    let max_rounds = resolve_max_rounds(profile)?;
    Ok(ConstructedBackend {
        backend: Box::new(
            ResponsesBackend::new_openai(model, model_settings).with_secrets(secret_values.clone()),
        ),
        secret_values,
        context_limit: profile.ephemeral.context_limit,
        max_rounds,
    })
}

fn normalize_responses_endpoint(raw: &str) -> Result<crate::profile::RedactedUrl, String> {
    let mut url =
        url::Url::parse(raw).map_err(|_| "OpenAI Responses endpoint is invalid".to_string())?;
    let normalized_base = match url.path() {
        "" | "/" => "",
        "/v1" | "/v1/" => "/v1",
        "/responses" | "/responses/" => "",
        "/v1/responses" | "/v1/responses/" => "/v1",
        _ => return Err("OpenAI Responses endpoint has an unsupported route".to_string()),
    };
    url.set_path(normalized_base);
    crate::profile::RedactedUrl::parse(url.as_str())
        .map_err(|_| "OpenAI Responses endpoint is invalid".to_string())
}

fn responses_transport_base(endpoint: &crate::profile::RedactedUrl) -> &str {
    endpoint.full().trim_end_matches('/')
}

/// The ChatGPT backend routes its prompt cache by the `session_id` header, as
/// the Codex CLI sends it. With only the body `prompt_cache_key`, a resent
/// prefix gets no cached tokens.
pub(super) fn codex_cache_affinity(cache_key: Option<String>) -> Option<(&'static str, String)> {
    cache_key.map(|key| ("session_id", key))
}

fn construct_anthropic(
    profile: &Profile,
    resolved: &crate::model_api::interpret::ResolvedProfile,
    dependencies: &RuntimeDependencies,
    profile_from_file: bool,
    allow_insecure_http: bool,
) -> Result<ConstructedBackend, String> {
    let base_url = profile
        .ephemeral
        .base_url
        .as_ref()
        .map(crate::profile::RedactedUrl::full)
        .unwrap_or("https://api.anthropic.com");
    crate::model::check_http_policy(base_url, allow_insecure_http).map_err(|error| {
        if crate::model::insecure_http_error(&error) {
            "a plaintext http:// endpoint requires --allow-insecure-http; pass it explicitly to use a remote clear-text endpoint".to_string()
        } else {
            error.to_string()
        }
    })?;
    // Credential policy after endpoint validation: a named provider key resolves
    // through the credential env selector then the secure store. The name is a
    // credential surface; the fixed value-free refusal is all that travels.
    let named_key = profile
        .ephemeral
        .auth_key_name
        .as_deref()
        .map(crate::provider_keys::resolve_named_key)
        .transpose()
        .map_err(|error| error.to_string())?;
    let api_key = match named_key {
        Some(key) => key,
        None => crate::model::resolve_api_key(
            profile,
            profile_from_file,
            dependencies.config_home().as_path(),
        )
        .map_err(|error| error.to_string())?,
    };
    let timeout = resolved_timeout(profile);
    let secret_config = ModelConfig {
        model: profile.model.clone(),
        base_url: crate::profile::RedactedUrl::parse(base_url)?,
        api_key: api_key.clone(),
        keyfile_path: profile.ephemeral.auth_keyfile_orig.clone(),
        max_output_tokens: profile.ephemeral.max_output_tokens,
        timeout: Some(timeout),
        model_params: Some(profile.model_params.clone()),
        context_limit: profile.ephemeral.context_limit,
        streaming_enabled: false,
    };
    let secret_values = secret_config.secret_values();
    let model_settings = anthropic_model_settings(profile, timeout);
    crate::limits::validate_timeout(model_settings.timeout)?;
    let mut model = serdes_ai::models::anthropic::AnthropicModel::new(&profile.model, api_key)
        .with_base_url(base_url.trim_end_matches('/'))
        .with_timeout(timeout);
    // Unrecognized `modelParams` keys travel as a flattened extra map on each
    // Messages request body (issue 64).
    model = model.with_extra(profile.model_params.forwarded.clone());
    let prompt_caching = resolved
        .anthropic
        .as_ref()
        .ok_or_else(|| "Anthropic Messages settings were not resolved".to_string())?
        .prompt_caching;
    let model = if prompt_caching == crate::model_api::settings::PromptCaching::Cached {
        model.with_caching()
    } else {
        model
    };
    let max_rounds = resolve_max_rounds(profile)?;

    Ok(ConstructedBackend {
        backend: Box::new(
            AnthropicBackend::new(model, model_settings).with_secrets(secret_values.clone()),
        ),
        secret_values,
        context_limit: profile.ephemeral.context_limit,
        max_rounds,
    })
}

fn anthropic_model_settings(
    profile: &Profile,
    timeout: std::time::Duration,
) -> serdes_ai::ModelSettings {
    serdes_ai::ModelSettings {
        max_tokens: profile.ephemeral.max_output_tokens,
        temperature: profile.model_params.temperature,
        top_p: profile.model_params.top_p,
        top_k: profile.model_params.top_k,
        timeout: Some(timeout),
        ..Default::default()
    }
}

fn construct_codex(
    profile: &Profile,
    resolved: &crate::model_api::interpret::ResolvedProfile,
    session_id: &crate::session::SessionId,
    dependencies: &RuntimeDependencies,
) -> Result<ConstructedBackend, String> {
    let draft = resolved
        .codex
        .as_ref()
        .ok_or_else(|| "Codex Responses settings were not resolved".to_string())?;
    let pool = CredentialPool::resolve(dependencies.credential_source(), profile.auth.as_ref())
        .map_err(|error| error.to_string())?;
    // A pool's starting name depends on the reserved branch, unavailable here.
    let mut secret_values = Vec::new();

    let user_agent = format!("llxprt-code-rs/{}", env!("CARGO_PKG_VERSION"));
    let cache_key = (profile.ephemeral.prompt_caching
        != Some(crate::profile::provider_settings::PromptCachingSetting::Off))
    .then(|| session_id.id.clone());
    let mut model = OpenResponsesModel::new(draft.model(), draft.endpoint().responses_url())
        .codex()
        .with_prompt_cache_key(cache_key.clone())
        .header("OpenAI-Beta", CODEX_RESPONSES_BETA)
        .header("originator", ORIGINATOR)
        .header("User-Agent", user_agent);
    if let Some((name, value)) = codex_cache_affinity(cache_key) {
        model = model.header(name, value);
    }
    if let Some(reasoning) = draft.responses_reasoning() {
        model = model.with_reasoning(reasoning);
    }

    let max_rounds = resolve_max_rounds(profile)?;
    // Mirror the OpenAI Responses path: the profile's output-token bound and sampling
    // parameters travel in `ModelSettings`; the vendored Codex client honors none of
    // them on its own.
    let model_settings = codex_model_settings(profile);
    crate::limits::validate_timeout(model_settings.timeout)?;
    let backend = if profile.auth.is_some() {
        ResponsesBackend::new(model, model_settings)
            .with_buckets(dependencies.buckets(pool.into_names()))
    } else {
        let (_, credential) = pool
            .first_usable(dependencies.clock())
            .map_err(|error| error.to_string())?;
        secret_values.extend(credential.secret_values().map(str::to_owned));
        model = model
            .bearer(credential.access_token())
            .header("chatgpt-account-id", credential.account_id());
        ResponsesBackend::new(model, model_settings).with_secrets(secret_values.clone())
    };
    Ok(ConstructedBackend {
        backend: Box::new(backend),
        secret_values,
        context_limit: profile.ephemeral.context_limit,
        max_rounds,
    })
}

fn codex_model_settings(profile: &Profile) -> serdes_ai::ModelSettings {
    serdes_ai::ModelSettings {
        // The ChatGPT codex backend rejects `max_output_tokens` outright, so
        // the output bound stays host-side (context limit + turn budget).
        max_tokens: None,
        temperature: profile.model_params.temperature,
        top_p: profile.model_params.top_p,
        timeout: Some(resolved_timeout(profile)),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests;
