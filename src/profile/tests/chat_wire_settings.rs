//! Local-server Chat settings: effort wire format, socket timeout, penalties.
use super::*;

#[test]
fn chat_effort_wire_format_and_socket_timeout_parse_strictly() {
    let chat = |settings: serde_json::Value| {
        let mut ephemeral = json!({"base-url": "http://127.0.0.1:1/v1", "auth-key": "k"});
        for (key, value) in settings.as_object().unwrap() {
            ephemeral[key] = value.clone();
        }
        parse_profile_value(
            &json!({"provider": "openai", "model": "m", "ephemeralSettings": ephemeral}),
            "local",
        )
    };

    let profile =
        chat(json!({"reasoning.effort": "high", "reasoning.effortWireFormat": "openai"})).unwrap();
    assert!(profile.ephemeral.chat_reasoning_effort_on_wire);
    assert!(profile.ephemeral.unsupported.is_empty());
    assert!(!profile
        .ephemeral
        .prompt_notes
        .contains_key("reasoning:reasoning.effort"));

    let error = chat(json!({"reasoning.effortWireFormat": "openai"})).unwrap_err();
    assert!(error.contains("requires 'reasoning.effort'"), "{error}");
    let error = chat(json!({"reasoning.effort": "turbo", "reasoning.effortWireFormat": "openai"}))
        .unwrap_err();
    assert!(error.contains("to go on the wire"), "{error}");

    let profile =
        chat(json!({"socket-timeout": 600000, "stream-first-response-timeout-ms": 600000}))
            .unwrap();
    assert_eq!(profile.ephemeral.timeout_ms, Some(600000));
    // Stock profiles set both with different values: the socket timeout of the
    // original CLI and its first-response watchdog. The single request timeout
    // follows the first-response value when it is armed, else the socket value.
    let profile =
        chat(json!({"socket-timeout": 600000, "stream-first-response-timeout-ms": 1800000}))
            .unwrap();
    assert_eq!(profile.ephemeral.timeout_ms, Some(1800000));
    let profile =
        chat(json!({"socket-timeout": 600000, "stream-first-response-timeout-ms": 30000})).unwrap();
    assert_eq!(profile.ephemeral.timeout_ms, Some(30000));
    for disabled in [-1, 0] {
        let profile =
            chat(json!({"socket-timeout": 600000, "stream-first-response-timeout-ms": disabled}))
                .unwrap();
        assert_eq!(profile.ephemeral.timeout_ms, Some(600000), "{disabled}");
    }
    let profile = chat(json!({"socket-timeout": 600000})).unwrap();
    assert_eq!(profile.ephemeral.timeout_ms, Some(600000));
    let profile = chat(json!({"stream-first-response-timeout-ms": -1})).unwrap();
    assert_eq!(profile.ephemeral.timeout_ms, None);
    let error = chat(json!({"socket-timeout": 0})).unwrap_err();
    assert!(error.contains("positive integer"), "{error}");

    let responses = parse_profile_value(
        &json!({"provider": "openai-responses", "model": "m", "ephemeralSettings": {
            "base-url": "http://127.0.0.1:1/v1", "auth-key": "k",
            "reasoning.effort": "high", "reasoning.effortWireFormat": "openai"}}),
        "responses",
    );
    assert!(
        responses.is_err(),
        "the Chat-only key must stay unsupported on Responses"
    );
}

#[test]
fn chat_penalties_travel_verbatim_without_typed_fields() {
    // The penalties are no longer typed Chat fields: they travel verbatim like
    // any untyped key, so the parser accepts any JSON value for them and the
    // wire decides. Off-Chat refusal is the acceptance policy's job (see the
    // model_api registry tests), not the parser's.
    let profile = parse_profile_value(
        &json!({"provider": "openai", "model": "m",
                "modelParams": {"presence_penalty": 0.5, "frequency_penalty": "high"},
                "ephemeralSettings": {"base-url": "http://127.0.0.1:1/v1", "auth-key": "k"}}),
        "local",
    )
    .unwrap();
    assert_eq!(
        profile.model_params.forwarded["presence_penalty"],
        json!(0.5)
    );
    assert_eq!(
        profile.model_params.forwarded["frequency_penalty"],
        json!("high")
    );
    assert!(profile.model_params.unsupported.is_empty());

    // The same keys on an Anthropic profile parse the same way; the Messages
    // acceptance policy refuses them where its wire cannot apply them.
    let anthropic = parse_profile_value(
        &json!({"provider": "anthropic", "model": "claude-test",
                "modelParams": {"presence_penalty": 0.5, "frequency_penalty": -0.25},
                "ephemeralSettings": {"base-url": "https://api.anthropic.com", "auth-key": "k"}}),
        "anthropic",
    )
    .unwrap();
    assert!(anthropic
        .model_params
        .forwarded
        .contains_key("presence_penalty"));
    assert!(anthropic
        .model_params
        .forwarded
        .contains_key("frequency_penalty"));
    assert!(anthropic.model_params.unsupported.is_empty());
}

fn parse_reasoning(
    settings: serde_json::Value,
    model_params: serde_json::Value,
) -> Result<Profile, String> {
    let mut ephemeral = json!({"base-url": "http://127.0.0.1:1/v1", "auth-key": "k"});
    for (key, value) in settings.as_object().unwrap() {
        ephemeral[key] = value.clone();
    }
    parse_profile_value(
        &json!({"provider": "OpenRouter", "model": "m", "modelParams": model_params,
            "ephemeralSettings": ephemeral}),
        "local",
    )
}

/// Parses `[effort, enabled, effort format, enabled format]`, null meaning unset,
/// and checks the generated `reasoning` object and whether the effort note stays.
fn assert_reasoning_wire(values: [serde_json::Value; 4], expected: serde_json::Value, note: bool) {
    const KEYS: [&str; 4] = [
        "reasoning.effort",
        "reasoning.enabled",
        "reasoning.effortWireFormat",
        "reasoning.enabledWireFormat",
    ];
    let openai_effort = values[2] == "openai";
    let settings: serde_json::Map<_, _> = KEYS
        .map(str::to_string)
        .into_iter()
        .zip(values)
        .filter(|(_, value)| !value.is_null())
        .collect();
    let settings = serde_json::Value::Object(settings);
    let ephemeral = parse_reasoning(settings.clone(), json!({}))
        .unwrap()
        .ephemeral;
    assert_eq!(json!(ephemeral.chat_reasoning), expected, "{settings}");
    assert_eq!(
        ephemeral.chat_reasoning_effort_on_wire, openai_effort,
        "{settings}"
    );
    let kept = ephemeral
        .prompt_notes
        .contains_key("reasoning:reasoning.effort");
    assert_eq!(kept, note, "{settings}");
    assert!(ephemeral.unsupported.is_empty(), "{settings}");
}

#[test]
fn openrouter_wire_formats_build_one_reasoning_object() {
    let router = || json!("openrouter");
    let unset = || json!(null);
    let high = || json!("high");
    let effort = json!({"effort": "high"});
    let on = json!({"enabled": true});
    let off = json!({"enabled": false});
    assert_reasoning_wire([high(), unset(), router(), unset()], effort.clone(), false);
    assert_reasoning_wire([high(), json!(true), router(), router()], effort, false);
    assert_reasoning_wire([high(), json!(false), router(), router()], off, true);
    assert_reasoning_wire([high(), json!(false), router(), unset()], unset(), true);
    assert_reasoning_wire(
        [unset(), json!(true), router(), router()],
        on.clone(),
        false,
    );
    assert_reasoning_wire([unset(), unset(), router(), router()], unset(), false);
    assert_reasoning_wire([high(), json!(true), unset(), router()], on, true);
}

#[test]
fn openai_effort_combines_with_the_openrouter_enabled_format() {
    let values = |enabled: bool| {
        [
            json!("high"),
            json!(enabled),
            json!("openai"),
            json!("openrouter"),
        ]
    };
    assert_reasoning_wire(values(true), json!(null), false);
    assert_reasoning_wire(values(false), json!({"enabled": false}), false);
}

#[test]
fn openrouter_wire_formats_refuse_conflicts_and_ignore_other_values() {
    let effort = json!({"reasoning.effort": "high", "reasoning.effortWireFormat": "openrouter"});
    let enabled = json!({"reasoning.enabled": true, "reasoning.enabledWireFormat": "openrouter"});
    for settings in [&effort, &enabled] {
        let error = parse_reasoning(settings.clone(), json!({"reasoning": {"max_tokens": 731}}))
            .unwrap_err();
        assert!(error.contains("modelParams.reasoning"), "{error}");
        assert!(!error.contains("731"), "{error}");
        let kwargs = json!({"chat_template_kwargs": {"enable_thinking": true}});
        let error = parse_reasoning(settings.clone(), kwargs).unwrap_err();
        assert!(error.contains("chat_template_kwargs"), "{error}");
    }
    // Nothing is generated, so the profile's own object passes through.
    let own = json!({"reasoning": {"max_tokens": 731}});
    let profile = parse_reasoning(
        json!({"reasoning.effortWireFormat": "openrouter"}),
        own.clone(),
    )
    .unwrap();
    assert_eq!(
        profile.model_params.forwarded["reasoning"],
        own["reasoning"]
    );

    let error = parse_reasoning(
        json!({"reasoning.effort": "turbo", "reasoning.effortWireFormat": "openrouter"}),
        json!({}),
    )
    .unwrap_err();
    assert!(error.contains("to go on the wire"), "{error}");

    let other = json!({"reasoning.enabled": true, "reasoning.effortWireFormat": "auto",
        "reasoning.enabledWireFormat": "thinking"});
    let ephemeral = parse_reasoning(other, json!({})).unwrap().ephemeral;
    assert!(ephemeral.chat_reasoning.is_none());
    for key in ["reasoning.effortWireFormat", "reasoning.enabledWireFormat"] {
        assert!(ephemeral.unsupported.iter().any(|k| k == key), "{key}");
    }
}
