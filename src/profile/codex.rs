use serde_json::{Map, Value};

use super::chat::btree;
use super::provider_settings::CodexResponsesSettings;
use super::{EphemeralSettings, MaxToolCalls, ModelParams};

const CODEX_PROFILE_ENDPOINT: &str = "https://chatgpt.com/backend-api/codex";

pub(super) struct ParsedCodexSettings {
    pub(super) ephemeral: EphemeralSettings,
    pub(super) model_params: ModelParams,
    pub(super) settings: CodexResponsesSettings,
}

pub(super) fn parse(obj: &Map<String, Value>, name: &str) -> Result<ParsedCodexSettings, String> {
    let ephemeral = object_field(obj, "ephemeralSettings", name)?;
    let model_params = object_field(obj, "modelParams", name)?;
    let mut settings = EphemeralSettings {
        prompt_caching: Some(
            super::provider_settings::PromptCachingSetting::openai_responses(optional_string(
                &ephemeral,
                "prompt-caching",
                name,
            )?)
            .map_err(|error| format!("profile {name:?}: 'prompt-caching' {error}"))?,
        ),
        ..Default::default()
    };

    parse_endpoint(&ephemeral, name, &mut settings)?;
    parse_common(&ephemeral, name, &mut settings)?;
    settings.shell_timeouts = parse_shell_timeouts(&ephemeral, name)?;
    settings.host_image_resize = super::HostImageResizeSettings {
        max_long_edge: host_number(&ephemeral, "image-resize.maxLongEdge", name)?,
        max_short_edge: host_number(&ephemeral, "image-resize.maxShortEdge", name)?,
        max_pixels: host_number(&ephemeral, "image-resize.maxPixels", name)?,
    };
    let reasoning_effort = parse_reasoning(&ephemeral, name)?;
    validate_provider_constraints(&ephemeral, name)?;
    // The removed `disabled-tools` spelling and every other unrecognized key
    // load as inert; the warning at the parse boundary names them.
    settings.unsupported = ignored_ephemeral(&ephemeral);
    let model_params = parse_model_params(&model_params, name, &mut settings)?;

    Ok(ParsedCodexSettings {
        ephemeral: settings,
        model_params,
        settings: CodexResponsesSettings { reasoning_effort },
    })
}

fn object_field(
    obj: &Map<String, Value>,
    key: &str,
    name: &str,
) -> Result<Map<String, Value>, String> {
    match obj.get(key) {
        None => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err(format!("profile {name:?}: '{key}' must be an object")),
    }
}

fn parse_endpoint(
    map: &Map<String, Value>,
    name: &str,
    settings: &mut EphemeralSettings,
) -> Result<(), String> {
    let endpoint = optional_string(map, "base-url", name)?.unwrap_or(CODEX_PROFILE_ENDPOINT);
    if endpoint != CODEX_PROFILE_ENDPOINT {
        return Err(format!(
            "profile {name:?}: Codex 'base-url' must use the fixed production endpoint"
        ));
    }
    settings.base_url = Some(super::parse_url(endpoint)?);
    Ok(())
}

fn parse_common(
    map: &Map<String, Value>,
    name: &str,
    settings: &mut EphemeralSettings,
) -> Result<(), String> {
    let context_limit = required_u64(map, "context-limit", name)?;
    if context_limit == 0 {
        return Err(format!(
            "profile {name:?}: Codex 'context-limit' must be a positive integer"
        ));
    }
    settings.context_limit = Some(context_limit);

    if let Some(value) = map.get("maxTurnsPerPrompt") {
        let max_turns = value
            .as_i64()
            .ok_or_else(|| format!("profile {name:?}: 'maxTurnsPerPrompt' must be an integer"))?;
        if max_turns != -1 && max_turns < 1 {
            return Err(format!(
                "profile {name:?}: 'maxTurnsPerPrompt' must be -1 (unlimited) or a positive integer"
            ));
        }
        settings.max_turns_per_prompt = Some(max_turns);
    }
    settings.max_tool_calls_per_prompt = match map.get("maxToolCallsPerPrompt") {
        Some(value) => MaxToolCalls::parse(value, name)?,
        None => MaxToolCalls::Unset,
    };
    if let Some(value) = map.get("loopDetectionEnabled") {
        let loop_detection = value
            .as_bool()
            .ok_or_else(|| format!("profile {name:?}: 'loopDetectionEnabled' must be a boolean"))?;
        if loop_detection {
            return Err(format!(
                "profile {name:?}: Codex loop detection is not supported by this runtime"
            ));
        }
        settings.loop_detection_enabled = Some(false);
    }

    require_exact_string(map, "emojifilter", "auto", name)?;
    settings.disabled_tools = parse_disabled_tools(map, name)?;
    parse_allowed_tools(map, name)?;
    Ok(())
}

fn parse_reasoning(map: &Map<String, Value>, name: &str) -> Result<Option<String>, String> {
    let Some(enabled) = map.get("reasoning.enabled") else {
        if map.contains_key("reasoning.effort") || map.contains_key("reasoning.summary") {
            return Err(format!(
                "profile {name:?}: reasoning effort or summary requires 'reasoning.enabled'"
            ));
        }
        return Ok(None);
    };
    let enabled = enabled
        .as_bool()
        .ok_or_else(|| format!("profile {name:?}: 'reasoning.enabled' must be a boolean"))?;
    if !enabled {
        if map.contains_key("reasoning.effort") || map.contains_key("reasoning.summary") {
            return Err(format!(
                "profile {name:?}: disabled Codex reasoning must omit effort and summary"
            ));
        }
        return Ok(None);
    }
    let effort = required_string(map, "reasoning.effort", name)?;
    if !super::OPENAI_REASONING_EFFORTS.contains(&effort) {
        return Err(format!(
            "profile {name:?}: 'reasoning.effort' must be one of {}",
            super::OPENAI_REASONING_EFFORTS.join(", ")
        ));
    }
    require_exact_string(map, "reasoning.summary", "auto", name)?;
    Ok(Some(effort.to_owned()))
}

fn validate_provider_constraints(map: &Map<String, Value>, name: &str) -> Result<(), String> {
    require_exact_bool(map, "reasoning.adaptiveThinking", true, name)?;
    require_exact_bool(map, "reasoning.includeInResponse", true, name)?;
    require_exact_bool(map, "reasoning.includeInContext", true, name)?;
    require_exact_string(map, "reasoning.stripFromContext", "none", name)?;
    require_exact_string(map, "text.verbosity", "medium", name)?;
    optional_exact_u64(map, "stream-idle-timeout-ms", 0, name)?;
    validate_inert_settings(map, name)?;

    match optional_string(map, "prompt-caching", name)? {
        None | Some("off" | "1h" | "24h") => Ok(()),
        Some(_) => Err(format!(
            "profile {name:?}: 'prompt-caching' must be 'off', '1h', or '24h'"
        )),
    }
}

fn parse_model_params(
    map: &Map<String, Value>,
    name: &str,
    settings: &mut EphemeralSettings,
) -> Result<ModelParams, String> {
    for key in map.keys() {
        if key != "maxOutputTokens" && key != "maxOutput" && key != "max-output" {
            return Err(format!(
                "profile {name:?}: unsupported Codex model setting '{key}'"
            ));
        }
    }
    let mut values = Vec::new();
    for key in ["maxOutputTokens", "maxOutput", "max-output"] {
        if let Some(value) = map.get(key) {
            let value = value
                .as_u64()
                .filter(|value| *value > 0)
                .ok_or_else(|| format!("profile {name:?}: '{key}' must be a positive integer"))?;
            values.push((key, value));
        }
    }
    if values.windows(2).any(|pair| pair[0].1 != pair[1].1) {
        return Err(format!(
            "profile {name:?}: max-output aliases must have equal values"
        ));
    }
    settings.max_output_tokens = values.first().map(|(_, value)| *value);
    Ok(ModelParams::default())
}

/// Validate `tools.disabled` as bounded tool names. Registered Rust tools cannot
/// be disabled until a tool policy is implemented; names absent from the
/// registry remain host-side no-ops.
fn parse_disabled_tools(map: &Map<String, Value>, name: &str) -> Result<Vec<String>, String> {
    let Some(value) = map.get("tools.disabled") else {
        return Ok(Vec::new());
    };
    let values = value
        .as_array()
        .ok_or_else(|| format!("profile {name:?}: 'tools.disabled' must be an array"))?;
    let mut tools = Vec::with_capacity(values.len());
    for value in values {
        let tool = value
            .as_str()
            .ok_or_else(|| format!("profile {name:?}: 'tools.disabled' entries must be strings"))?;
        if tool.is_empty() || tool.len() > 64 || tool.chars().any(char::is_control) {
            return Err(format!(
                "profile {name:?}: 'tools.disabled' entries must be bounded tool names"
            ));
        }
        if crate::tools::is_known_tool_name(tool) {
            return Err(format!(
                "profile {name:?}: 'tools.disabled' cannot disable the registered Rust tool '{tool}'"
            ));
        }
        tools.push(tool.to_string());
    }
    Ok(tools)
}

/// An empty `tools.allowed` is no policy; applying a nonempty allowlist would be
/// output-affecting and is not implemented, so it rejects with a fixed message.
fn parse_allowed_tools(map: &Map<String, Value>, name: &str) -> Result<(), String> {
    let Some(value) = map.get("tools.allowed") else {
        return Ok(());
    };
    let values = value
        .as_array()
        .ok_or_else(|| format!("profile {name:?}: 'tools.allowed' must be an array"))?;
    if !values.is_empty() {
        return Err(
            "unsupported tool policy: 'tools.allowed' must be empty; nonempty allowlists are not implemented"
                .to_string(),
        );
    }
    Ok(())
}

// Shell timers belong to this runtime, independently of provider/turn deadlines.
fn parse_shell_timeouts(
    map: &Map<String, Value>,
    name: &str,
) -> Result<crate::tools::ShellTimeoutPolicy, String> {
    fn read(
        map: &Map<String, Value>,
        key: &str,
        name: &str,
    ) -> Result<Option<std::time::Duration>, String> {
        match map.get(key) {
            None => Ok(Some(std::time::Duration::from_secs(120))),
            Some(value) if value.as_i64() == Some(-1) => Ok(None),
            Some(value) => {
                let seconds = value
                    .as_u64()
                    .filter(|seconds| *seconds > 0 && *seconds <= u64::from(u32::MAX))
                    .ok_or_else(|| {
                        format!(
                            "profile {name}: {key} must be -1 or an integer from 1 through {}",
                            u32::MAX
                        )
                    })?;
                Ok(Some(std::time::Duration::from_secs(seconds)))
            }
        }
    }
    Ok(crate::tools::ShellTimeoutPolicy {
        default: read(map, "shell-default-timeout-seconds", name)?,
        maximum: read(map, "shell-max-timeout-seconds", name)?,
    })
}

// Image resizing and external task execution belong to the host, not this runtime.
fn validate_inert_settings(map: &Map<String, Value>, name: &str) -> Result<(), String> {
    for key in ["task-default-timeout-seconds", "task-max-timeout-seconds"] {
        validate_host_number(map, key, name)?;
    }
    // There is no separate first-response timer. Only the disabled sentinel is
    // inert; an active phase deadline must not silently become a request timeout.
    if let Some(value) = map.get("stream-first-response-timeout-ms") {
        if value.as_i64() != Some(-1) {
            return Err(format!(
                "profile {name:?}: 'stream-first-response-timeout-ms' must be -1 (disabled)"
            ));
        }
    }
    Ok(())
}

/// The ephemeral keys this parse does not recognize: they load as inert
/// metadata. The one stderr warning at the parse boundary names them; refusing
/// here would block a profile whose extra key belongs to another tool.
fn ignored_ephemeral(map: &Map<String, Value>) -> Vec<String> {
    const ALLOWED: &[&str] = &[
        "apiMode",
        "openaiResponsesEnabled",
        "base-url",
        "auth-key-name",
        "reasoning.enabled",
        "reasoning.effort",
        "reasoning.adaptiveThinking",
        "reasoning.includeInResponse",
        "reasoning.includeInContext",
        "reasoning.stripFromContext",
        "reasoning.summary",
        "text.verbosity",
        "prompt-caching",
        "context-limit",
        "maxTurnsPerPrompt",
        "maxToolCallsPerPrompt",
        "loopDetectionEnabled",
        "emojifilter",
        "tools.disabled",
        "tools.allowed",
        "stream-idle-timeout-ms",
        "task-default-timeout-seconds",
        "task-max-timeout-seconds",
        "shell-default-timeout-seconds",
        "shell-max-timeout-seconds",
        "image-resize.maxLongEdge",
        "image-resize.maxShortEdge",
        "image-resize.maxPixels",
        "stream-first-response-timeout-ms",
    ];
    btree(map)
        .keys()
        .filter(|key| !ALLOWED.contains(&key.as_str()))
        .cloned()
        .collect()
}

fn required_string<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    name: &str,
) -> Result<&'a str, String> {
    map.get(key)
        .ok_or_else(|| format!("profile {name:?}: missing required setting '{key}'"))?
        .as_str()
        .ok_or_else(|| format!("profile {name:?}: '{key}' must be a string"))
}

fn optional_string<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    name: &str,
) -> Result<Option<&'a str>, String> {
    map.get(key)
        .map(|value| {
            value
                .as_str()
                .ok_or_else(|| format!("profile {name:?}: '{key}' must be a string"))
        })
        .transpose()
}

fn required_u64(map: &Map<String, Value>, key: &str, name: &str) -> Result<u64, String> {
    map.get(key)
        .ok_or_else(|| format!("profile {name:?}: missing required setting '{key}'"))?
        .as_u64()
        .ok_or_else(|| format!("profile {name:?}: '{key}' must be a non-negative integer"))
}

fn require_exact_bool(
    map: &Map<String, Value>,
    key: &str,
    expected: bool,
    name: &str,
) -> Result<(), String> {
    let Some(value) = map.get(key) else {
        return Ok(());
    };
    let value = value
        .as_bool()
        .ok_or_else(|| format!("profile {name:?}: '{key}' must be a boolean"))?;
    if value == expected {
        Ok(())
    } else {
        Err(format!("profile {name:?}: '{key}' must be {expected}"))
    }
}

fn require_exact_string(
    map: &Map<String, Value>,
    key: &str,
    expected: &str,
    name: &str,
) -> Result<(), String> {
    let Some(value) = optional_string(map, key, name)? else {
        return Ok(());
    };
    if value == expected {
        Ok(())
    } else {
        Err(format!("profile {name:?}: '{key}' must be '{expected}'"))
    }
}

/// Validate the persisted registry type for inert host settings. Their values
/// never become Rust runtime limits.
fn host_number(
    map: &Map<String, Value>,
    key: &str,
    name: &str,
) -> Result<Option<serde_json::Number>, String> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Number(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("profile {name:?}: '{key}' must be a number")),
    }
}

fn validate_host_number(map: &Map<String, Value>, key: &str, name: &str) -> Result<(), String> {
    host_number(map, key, name).map(|_| ())
}

fn optional_exact_u64(
    map: &Map<String, Value>,
    key: &str,
    expected: u64,
    name: &str,
) -> Result<(), String> {
    let Some(value) = map.get(key) else {
        return Ok(());
    };
    let value = value
        .as_u64()
        .ok_or_else(|| format!("profile {name:?}: '{key}' must be a non-negative integer"))?;
    if value == expected {
        Ok(())
    } else {
        Err(format!("profile {name:?}: '{key}' must be {expected}"))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value};

    use super::parse_common;
    use crate::profile::EphemeralSettings;

    fn common_settings(context_limit: Value) -> Map<String, Value> {
        Map::from_iter([
            ("context-limit".to_owned(), context_limit),
            ("maxTurnsPerPrompt".to_owned(), Value::from(-1)),
            ("loopDetectionEnabled".to_owned(), Value::from(false)),
            ("emojifilter".to_owned(), Value::from("auto")),
        ])
    }

    #[test]
    fn configured_positive_context_limit_is_preserved() {
        let settings = common_settings(Value::from(300_000_u64));
        let mut parsed = EphemeralSettings::default();

        parse_common(&settings, "astramedium", &mut parsed).unwrap();

        assert_eq!(parsed.context_limit, Some(300_000));
    }

    #[test]
    fn zero_context_limit_is_rejected() {
        let settings = common_settings(Value::from(0_u64));
        let mut parsed = EphemeralSettings::default();

        let error = parse_common(&settings, "zero", &mut parsed).unwrap_err();

        assert_eq!(
            error,
            "profile \"zero\": Codex 'context-limit' must be a positive integer"
        );
    }
}
