use super::provider_settings::{AnthropicSettings, PromptCachingSetting};
use super::{chat::parse_chat, EphemeralSettings, ModelParams};

#[derive(Debug)]
pub(super) struct Parsed {
    pub(super) ephemeral: EphemeralSettings,
    pub(super) model_params: ModelParams,
    pub(super) chat_missing_discriminator: Option<String>,
    pub(super) settings: AnthropicSettings,
}

pub(super) fn parse(
    obj: &serde_json::Map<String, serde_json::Value>,
    name: &str,
) -> Result<Parsed, String> {
    let mut cleaned = obj.clone();
    let mut ephemeral = match cleaned.get("ephemeralSettings") {
        None => serde_json::Map::new(),
        Some(value) => value.as_object().cloned().ok_or_else(|| {
            format!("profile {name:?}: 'ephemeralSettings' must be a JSON object")
        })?,
    };
    let prompt_caching = match ephemeral.remove("prompt-caching") {
        None => None,
        Some(serde_json::Value::String(value)) => Some(
            PromptCachingSetting::anthropic(Some(value.as_str())).map_err(|_| {
                format!("profile \"{name}\": 'ephemeralSettings.prompt-caching' must be 'off'")
            })?,
        ),
        Some(_) => {
            return Err(format!(
                "profile {name:?}: 'ephemeralSettings.prompt-caching' must be 'off'"
            ))
        }
    };
    if cleaned.contains_key("ephemeralSettings") {
        cleaned.insert(
            "ephemeralSettings".into(),
            serde_json::Value::Object(ephemeral),
        );
    }
    let (ephemeral, mut model_params, chat_missing_discriminator) = parse_chat(&cleaned, name)?;
    // Anthropic keeps the typed `top_k` constructor field: the shared Chat
    // parser no longer types it, so the verbatim copy is re-typed here and
    // removed from the forwarded map (the Anthropic wire carries it once).
    if let Some(value) = model_params.forwarded.remove("top_k") {
        model_params.top_k =
            Some(value.as_u64().ok_or_else(|| {
                format!("profile {name:?}: 'top_k' must be a non-negative integer")
            })?);
    }
    Ok(Parsed {
        ephemeral,
        model_params,
        chat_missing_discriminator,
        settings: AnthropicSettings { prompt_caching },
    })
}

#[cfg(test)]
mod issue81_parser_tests {
    use crate::profile::parse_profile_value;

    #[test]
    fn openai_profile_resolution_binds_prompt_caching_setting() {
        let json = r#"{
            "provider": "openai",
            "model": "gpt-loopback",
            "ephemeralSettings": {
                "base-url": "http://127.0.0.1:1",
                "auth-key": "loopback-key",
                "prompt-caching": "off"
            }
        }"#;

        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let profile = parse_profile_value(&value, "ordinary-openai").unwrap();
        assert_eq!(
            profile.ephemeral.prompt_caching,
            Some(super::super::provider_settings::PromptCachingSetting::Off)
        );
        assert!(!profile
            .ephemeral
            .unsupported
            .iter()
            .any(|setting| setting == "prompt-caching"));

        let config_root = tempfile::tempdir().unwrap();
        crate::model::ModelConfig::from_profile_in(&profile, false, true, config_root.path())
            .expect("issue 79 binds OpenAI Chat prompt caching");
    }

    #[test]
    fn anthropic_profile_resolution_preserves_dsflash_marker() {
        let json = r#"{
            "provider": "anthropic",
            "model": "claude-loopback",
            "ephemeralSettings": {
                "base-url": "http://127.0.0.1:1",
                "auth-key": "loopback-key",
                "shell-replacement": true
            }
        }"#;

        let value: serde_json::Value = serde_json::from_str(json).unwrap();
        let profile = parse_profile_value(&value, "anthropic-marker").unwrap();
        assert_eq!(
            profile.chat_missing_discriminator(),
            Some("ephemeralSettings.shell-replacement")
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn caching_defaults_on_and_off_is_accepted() {
        let on = parse(json!({}).as_object().unwrap(), "a").unwrap();
        assert_eq!(on.settings.prompt_caching, None);
        let off = parse(
            json!({"ephemeralSettings":{"prompt-caching":"off"}})
                .as_object()
                .unwrap(),
            "a",
        )
        .unwrap();
        assert_eq!(off.settings.prompt_caching, Some(PromptCachingSetting::Off));
    }

    #[test]
    fn invalid_caching_is_rejected() {
        let error = parse(
            json!({"ephemeralSettings":{"prompt-caching":"1h"}})
                .as_object()
                .unwrap(),
            "a",
        )
        .unwrap_err();
        assert_eq!(
            error,
            "profile \"a\": 'ephemeralSettings.prompt-caching' must be 'off'"
        );
    }

    #[test]
    fn preserves_dsflash_marker_without_discriminator() {
        let parsed = parse(
            json!({"ephemeralSettings":{"shell-replacement":true}})
                .as_object()
                .unwrap(),
            "anthropic-marker",
        )
        .unwrap();
        assert_eq!(
            parsed.chat_missing_discriminator.as_deref(),
            Some("ephemeralSettings.shell-replacement")
        );
    }

    #[test]
    fn rejects_conflicting_dsflash_reasoning_effort() {
        let error = parse(
            json!({
                "ephemeralSettings": {"reasoning.effort": "low"},
                "modelParams": {"chat_template_kwargs": {
                    "enable_thinking": true,
                    "reasoning_effort": "high"
                }}
            })
            .as_object()
            .unwrap(),
            "anthropic-conflict",
        )
        .unwrap_err();
        assert_eq!(
            error,
            "profile \"anthropic-conflict\": 'reasoning.effort' must agree with 'chat_template_kwargs.reasoning_effort'"
        );
    }
}
