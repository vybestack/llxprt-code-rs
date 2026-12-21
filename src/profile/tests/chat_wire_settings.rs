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
