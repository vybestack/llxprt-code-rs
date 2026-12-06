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
    let error = chat(json!({"socket-timeout": 600000, "stream-first-response-timeout-ms": 30000}))
        .unwrap_err();
    assert!(error.contains("must agree"), "{error}");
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
fn chat_penalties_are_typed_and_refused_off_the_chat_wire() {
    let profile = parse_profile_value(
        &json!({"provider": "openai", "model": "m",
                "modelParams": {"presence_penalty": 0.5, "frequency_penalty": -0.25},
                "ephemeralSettings": {"base-url": "http://127.0.0.1:1/v1", "auth-key": "k"}}),
        "local",
    )
    .unwrap();
    assert_eq!(profile.model_params.presence_penalty, Some(0.5));
    assert_eq!(profile.model_params.frequency_penalty, Some(-0.25));
    assert!(profile.model_params.unsupported.is_empty());
    assert!(profile.model_params.forwarded.is_empty());

    let error = parse_profile_value(
        &json!({"provider": "openai", "model": "m", "modelParams": {"presence_penalty": "high"},
                "ephemeralSettings": {"base-url": "http://127.0.0.1:1/v1", "auth-key": "k"}}),
        "local",
    )
    .unwrap_err();
    assert!(
        error.contains("'presence_penalty' must be a number"),
        "{error}"
    );
}
