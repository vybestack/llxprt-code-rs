use super::*;

#[test]
fn production_endpoint_identity_is_exact() {
    let draft =
        CodexResponsesSettingsDraft::new("gpt-5.6-sol".to_string(), Some("high".to_owned()));
    assert_eq!(
        draft.endpoint().responses_url(),
        "https://chatgpt.com/backend-api/codex/responses"
    );
    assert_eq!(draft.model(), "gpt-5.6-sol");
}

#[test]
fn enabled_reasoning_maps_to_tested_responses_shape() {
    for effort in crate::profile::OPENAI_REASONING_EFFORTS {
        let draft =
            CodexResponsesSettingsDraft::new("gpt-5.6-sol".to_string(), Some(effort.to_owned()));
        let reasoning = draft.responses_reasoning().unwrap();
        assert_eq!(reasoning.effort.as_deref(), Some(effort));
        assert_eq!(reasoning.summary, Some(serde_json::json!("auto")));
    }
}

#[test]
fn absent_effort_still_requests_readable_summary() {
    let draft = CodexResponsesSettingsDraft::new("gpt-5.6-sol".to_string(), None);
    assert_eq!(
        draft.responses_reasoning().unwrap().summary,
        Some(serde_json::json!("auto"))
    );
}

#[test]
fn openai_responses_cache_settings_are_session_bound_and_stateless() {
    let session = crate::session::SessionId::parse("session_123").unwrap();
    let cached = OpenAiResponsesSettingsDraft {
        reasoning_effort: None,
        reasoning_summary: None,
        text_verbosity: None,
        prompt_caching: PromptCaching::Cached,
    }
    .finalize(&session);
    assert_eq!(cached.prompt_cache_key.as_deref(), Some("session_123"));
    assert_eq!(
        cached.prompt_cache_retention,
        Some(serdes_ai::models::openai::PromptCacheRetention::Hours24)
    );
    assert!(cached.previous_response_id.is_none());
    assert!(!cached.send_reasoning_ids);

    let off = OpenAiResponsesSettingsDraft {
        reasoning_effort: None,
        reasoning_summary: None,
        text_verbosity: None,
        prompt_caching: PromptCaching::Off,
    }
    .finalize(&session);
    assert!(off.prompt_cache_key.is_none());
    assert!(off.prompt_cache_retention.is_none());
}

#[test]
fn codex_profile_effort_reaches_serialized_reasoning() {
    let base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/task-profile/astra-headless.json"
    ))
    .unwrap();
    for effort in crate::profile::OPENAI_REASONING_EFFORTS {
        let mut value = base.clone();
        value["ephemeralSettings"]["reasoning.effort"] = serde_json::json!(effort);
        let profile = crate::profile::parse_profile_value(&value, "astra").unwrap();
        let resolved = crate::model_api::interpret::ResolvedProfile::interpret(&profile).unwrap();
        let reasoning = resolved.codex.unwrap().responses_reasoning().unwrap();
        assert_eq!(
            serde_json::to_value(reasoning).unwrap(),
            serde_json::json!({
                "effort": effort, "summary": "auto"
            })
        );
    }
    for effort in [
        serde_json::json!("invalid"),
        serde_json::json!("ultra"),
        serde_json::json!(42),
        serde_json::json!(null),
    ] {
        let mut value = base.clone();
        value["ephemeralSettings"]["reasoning.effort"] = effort;
        assert!(crate::profile::parse_profile_value(&value, "astra").is_err());
    }
    let mut disabled = base;
    let settings = disabled["ephemeralSettings"].as_object_mut().unwrap();
    settings.insert("reasoning.enabled".into(), serde_json::json!(false));
    settings.remove("reasoning.effort");
    settings.remove("reasoning.summary");
    let profile = crate::profile::parse_profile_value(&disabled, "astra").unwrap();
    let resolved = crate::model_api::interpret::ResolvedProfile::interpret(&profile).unwrap();
    assert_eq!(
        resolved
            .codex
            .unwrap()
            .responses_reasoning()
            .unwrap()
            .summary,
        Some(serde_json::json!("auto"))
    );
}

#[test]
fn openai_responses_profile_effort_reaches_serialized_reasoning() {
    let session = crate::session::SessionId::parse("session_123").unwrap();
    for effort in crate::profile::OPENAI_REASONING_EFFORTS {
        let value = serde_json::json!({
            "provider": "openai",
            "model": "gpt-5.6",
            "ephemeralSettings": {
                "apiMode": "responses",
                "base-url": "http://127.0.0.1:8080/v1/responses",
                "reasoning.enabled": true,
                "reasoning.effort": effort,
                "reasoning.summary": "auto"
            },
            "modelParams": {"apiKey": "test-key"}
        });
        let profile = crate::profile::parse_profile_value(&value, "responses").unwrap();
        let resolved = crate::model_api::interpret::ResolvedProfile::interpret(&profile).unwrap();
        let settings = resolved.openai_responses.unwrap().finalize(&session);
        assert_eq!(
            serde_json::to_value(settings.reasoning_effort.unwrap()).unwrap(),
            serde_json::json!(effort)
        );
    }
}
