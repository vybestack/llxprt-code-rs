use super::*;

fn astra() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../tests/fixtures/task-profile/astramedium.json"
    ))
    .unwrap()
}

#[test]
fn codex_profile_omissions_keep_runtime_defaults_without_inventing_policy() {
    let mut value = astra();
    let ephemeral = value["ephemeralSettings"].as_object_mut().unwrap();
    for key in [
        "base-url",
        "reasoning.enabled",
        "reasoning.effort",
        "reasoning.adaptiveThinking",
        "reasoning.includeInResponse",
        "reasoning.includeInContext",
        "reasoning.stripFromContext",
        "reasoning.summary",
        "text.verbosity",
        "maxTurnsPerPrompt",
        "loopDetectionEnabled",
        "prompt-caching",
        "tools.disabled",
        "shell-default-timeout-seconds",
        "shell-max-timeout-seconds",
        "stream-first-response-timeout-ms",
    ] {
        ephemeral.remove(key);
    }
    value["modelParams"] = json!({});

    let profile = parse_profile_value(&value, "stock-codex").unwrap();
    assert_eq!(profile.ephemeral.context_limit, Some(300000));
    assert_eq!(profile.ephemeral.max_turns_per_prompt, None);
    assert_eq!(profile.ephemeral.loop_detection_enabled, None);
    assert!(profile.ephemeral.base_url.is_some());
    assert_eq!(profile.codex_settings.unwrap().reasoning_effort, None);
    assert_eq!(profile.ephemeral.max_output_tokens, None);
}

#[test]
fn codex_omitted_setting_defaults_do_not_weaken_explicit_validation() {
    for (key, invalid) in [
        ("base-url", json!("https://example.com/v1")),
        ("reasoning.enabled", json!("true")),
        ("reasoning.adaptiveThinking", json!(false)),
        ("reasoning.includeInResponse", json!(false)),
        ("reasoning.includeInContext", json!(false)),
        ("reasoning.stripFromContext", json!("all")),
        ("text.verbosity", json!("low")),
        ("maxTurnsPerPrompt", json!(0)),
        ("loopDetectionEnabled", json!(true)),
    ] {
        let mut value = astra();
        value["ephemeralSettings"][key] = invalid;
        assert!(
            parse_profile_value(&value, "explicit-invalid").is_err(),
            "{key}"
        );
    }

    let mut reasoning_without_enablement = astra();
    let settings = reasoning_without_enablement["ephemeralSettings"]
        .as_object_mut()
        .unwrap();
    settings.remove("reasoning.enabled");
    assert!(parse_profile_value(
        &reasoning_without_enablement,
        "reasoning-without-enablement"
    )
    .is_err());
}

#[test]
fn configured_codex_context_budgets_are_preserved() {
    for limit in [1, 262_143, 262_144, 300_000, 1_000_000, u64::MAX] {
        let mut value = astra();
        value["ephemeralSettings"]["context-limit"] = json!(limit);
        let profile = parse_profile_value(&value, "astramedium").unwrap();
        assert_eq!(profile.ephemeral.context_limit, Some(limit));
    }
}

#[test]
fn codex_context_budget_rejects_zero_and_wrong_types() {
    for invalid in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!("300000"),
        json!(true),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let mut value = astra();
        value["ephemeralSettings"]["context-limit"] = invalid;
        let error = parse_profile_value(&value, "astramedium").unwrap_err();
        assert!(error.contains("context-limit"), "{error}");
    }
}

#[test]
fn codex_reasoning_preserves_valid_efforts_and_rejects_invalid_values() {
    for effort in crate::profile::OPENAI_REASONING_EFFORTS {
        let mut value = astra();
        value["ephemeralSettings"]["reasoning.effort"] = json!(effort);
        let profile = parse_profile_value(&value, "astramedium").unwrap();
        assert_eq!(
            profile.codex_settings.unwrap().reasoning_effort.as_deref(),
            Some(effort)
        );
    }
    for invalid in [
        json!("automatic"),
        json!("ultra"),
        json!("XHIGH"),
        json!(""),
        json!(1),
        json!(true),
        json!(null),
        json!([]),
        json!({}),
    ] {
        let mut value = astra();
        value["ephemeralSettings"]["reasoning.effort"] = invalid;
        assert!(parse_profile_value(&value, "astramedium")
            .unwrap_err()
            .contains("reasoning.effort"));
    }
    let mut value = astra();
    value["ephemeralSettings"]["reasoning.enabled"] = json!(false);
    assert!(parse_profile_value(&value, "astramedium").is_err());
    let settings = value["ephemeralSettings"].as_object_mut().unwrap();
    settings.remove("reasoning.effort");
    settings.remove("reasoning.summary");
    assert_eq!(
        parse_profile_value(&value, "astramedium")
            .unwrap()
            .codex_settings
            .unwrap()
            .reasoning_effort,
        None
    );
}

#[test]
fn astramedium_host_settings_are_typed_inert_values() {
    let value = astra();
    let profile = parse_profile_value(&value, "astramedium").unwrap();
    let mut without_host = value.clone();
    for key in [
        "image-resize.maxLongEdge",
        "image-resize.maxShortEdge",
        "image-resize.maxPixels",
        "stream-first-response-timeout-ms",
    ] {
        without_host["ephemeralSettings"]
            .as_object_mut()
            .unwrap()
            .remove(key);
        for invalid in [
            json!("2048"),
            json!(null),
            json!(false),
            json!([]),
            json!({}),
        ] {
            let mut malformed = value.clone();
            malformed["ephemeralSettings"][key] = invalid;
            assert!(parse_profile_value(&malformed, "astramedium")
                .unwrap_err()
                .contains(key));
        }
    }
    let omitted = parse_profile_value(&without_host, "astramedium").unwrap();
    assert_eq!(
        omitted.ephemeral.host_image_resize,
        super::super::HostImageResizeSettings::default()
    );
    assert_eq!(
        profile.ephemeral.shell_timeouts,
        omitted.ephemeral.shell_timeouts
    );
    assert_eq!(
        profile.ephemeral.context_limit,
        omitted.ephemeral.context_limit
    );
    assert_eq!(
        format!("{:?}", profile.model_params),
        format!("{:?}", omitted.model_params)
    );
    assert_eq!(profile.codex_settings, omitted.codex_settings);
    assert_eq!(profile.ephemeral.timeout_ms, None);
    for active in [0, 1, 30000, -2] {
        let mut invalid = value.clone();
        invalid["ephemeralSettings"]["stream-first-response-timeout-ms"] = json!(active);
        assert!(parse_profile_value(&invalid, "astramedium")
            .unwrap_err()
            .contains("must be -1"));
    }
}

#[test]
fn astramedium_shell_policy_is_preserved_and_validated() {
    use std::time::Duration;
    let value = astra();
    let profile = parse_profile_value(&value, "astramedium").unwrap();
    assert_eq!(
        profile.ephemeral.shell_timeouts.default,
        Some(Duration::from_secs(2700))
    );
    assert_eq!(profile.ephemeral.shell_timeouts.maximum, None);
    assert_eq!(profile.ephemeral.timeout_ms, None);
    for key in ["shell-default-timeout-seconds", "shell-max-timeout-seconds"] {
        for invalid in [
            json!(0),
            json!(-2),
            json!(1.5),
            json!("1"),
            json!(null),
            json!(false),
            json!([]),
            json!({}),
            json!(4294967296u64),
        ] {
            let mut malformed = value.clone();
            malformed["ephemeralSettings"][key] = invalid;
            assert!(parse_profile_value(&malformed, "astramedium")
                .unwrap_err()
                .contains(key));
        }
        for valid in [json!(1), json!(-1), json!(4294967295u64)] {
            let mut changed = value.clone();
            changed["ephemeralSettings"][key] = valid;
            assert!(parse_profile_value(&changed, "astramedium").is_ok());
        }
    }
    let mut omitted = value.clone();
    for key in ["shell-default-timeout-seconds", "shell-max-timeout-seconds"] {
        omitted["ephemeralSettings"]
            .as_object_mut()
            .unwrap()
            .remove(key);
    }
    assert_eq!(
        parse_profile_value(&omitted, "astramedium")
            .unwrap()
            .ephemeral
            .shell_timeouts,
        crate::tools::ShellTimeoutPolicy::default()
    );
}

#[test]
fn image_host_settings_are_retained_without_provider_projection() {
    let value = astra();
    let profile = parse_profile_value(&value, "astramedium").unwrap();
    assert_eq!(
        profile
            .ephemeral
            .host_image_resize
            .max_long_edge
            .as_ref()
            .unwrap(),
        value["ephemeralSettings"]["image-resize.maxLongEdge"]
            .as_number()
            .unwrap()
    );
    assert_eq!(
        profile
            .ephemeral
            .host_image_resize
            .max_short_edge
            .as_ref()
            .unwrap(),
        value["ephemeralSettings"]["image-resize.maxShortEdge"]
            .as_number()
            .unwrap()
    );
    assert_eq!(
        profile
            .ephemeral
            .host_image_resize
            .max_pixels
            .as_ref()
            .unwrap(),
        value["ephemeralSettings"]["image-resize.maxPixels"]
            .as_number()
            .unwrap()
    );
}

#[test]
fn codex_still_requires_an_explicit_context_limit() {
    let mut value = astra();
    value["ephemeralSettings"]
        .as_object_mut()
        .unwrap()
        .remove("context-limit");
    assert_eq!(
        parse_profile_value(&value, "astra").unwrap_err(),
        "profile \"astra\": missing required setting 'context-limit'"
    );
}
