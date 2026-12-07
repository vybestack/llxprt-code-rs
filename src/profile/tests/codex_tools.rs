use super::*;

#[test]
fn codex_disabled_tools_preserve_current_tool_policy() {
    let base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();

    // The fixture's host-side entries parse and are stored.
    let parsed = parse_profile_value(&base, "gpt56solhigh").unwrap();
    assert_eq!(
        parsed.ephemeral.disabled_tools,
        vec![
            "google_web_fetch".to_string(),
            "google_web_search".to_string()
        ]
    );

    // Registered Rust tools cannot be disabled by profile.
    for tool in crate::tools::TOOL_CATALOGUE {
        let mut registered = base.clone();
        registered["ephemeralSettings"]["tools.disabled"] = json!([tool]);
        assert_eq!(
            parse_profile_value(&registered, "gpt56solhigh").unwrap_err(),
            format!(
                "profile \"gpt56solhigh\": 'tools.disabled' cannot disable the registered Rust tool '{tool}'"
            )
        );
    }

    // An empty allowlist is no policy; a nonempty allowlist rejects with the
    // fixed unsupported-tool-policy message.
    let mut allowed_empty = base.clone();
    allowed_empty["ephemeralSettings"]["tools.allowed"] = json!([]);
    assert!(parse_profile_value(&allowed_empty, "gpt56solhigh").is_ok());
    let mut allowed_full = base.clone();
    allowed_full["ephemeralSettings"]["tools.allowed"] = json!(["google_web_fetch"]);
    assert_eq!(
        parse_profile_value(&allowed_full, "gpt56solhigh").unwrap_err(),
        "unsupported tool policy: 'tools.allowed' must be empty; nonempty allowlists are not implemented"
    );
}

#[test]
fn openai_responses_rejects_dsflash_only_settings_under_any_name() {
    let base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/profiles/openai-responses-live.json"
    ))
    .unwrap();

    // A clean Responses profile still parses; no flag or prompt-note survives.
    let parsed = parse_profile_value(&base, "responses").unwrap();
    assert!(parsed.ephemeral.flags.is_empty());
    assert!(parsed.ephemeral.prompt_notes.is_empty());

    let mut with_dsflash_key = base.clone();
    with_dsflash_key["ephemeralSettings"]["reasoning.maxTokens"] = json!(2048);

    // The old name carve-out is gone: reasoning.maxTokens is not a key this
    // build recognizes, so under the generic pass-through contract it loads as
    // inert metadata on Responses (named by the single stderr warning) instead
    // of refusing the profile. The dsflash inert gate still refuses the typed
    // marker spellings below.
    parse_profile_value(&with_dsflash_key, "dsflash").unwrap();
    parse_profile_value(&with_dsflash_key, "responses").unwrap();

    // Typed dsflash markers reach the inert gate (they are valid syntax) and are
    // named once each, in sorted order, under any profile name.
    let mut with_markers = base.clone();
    with_markers["ephemeralSettings"]["shell-replacement"] = json!(true);
    with_markers["ephemeralSettings"]["stream-idle-timeout-ms"] = json!(0);
    for name in ["dsflash", "responses"] {
        assert_eq!(
            parse_profile_value(&with_markers, name).unwrap_err(),
            format!(
                "profile \"{name}\": behavior-only setting(s) \
                 ephemeralSettings.shell-replacement, \
                 ephemeralSettings.stream-idle-timeout-ms are unsupported for \
                 OpenAI Responses"
            )
        );
    }

    // The exact Chat metadata keys stay inert-refused on Responses too: even the
    // accepted spellings (`false`, `enabled`) would be silently ignored here, so
    // the Responses path names both keys instead of accepting them.
    let mut with_chat_only = base.clone();
    with_chat_only["ephemeralSettings"]["loopDetectionEnabled"] = json!(false);
    with_chat_only["ephemeralSettings"]["streaming"] = json!("enabled");
    for name in ["dsflash", "responses"] {
        assert_eq!(
            parse_profile_value(&with_chat_only, name).unwrap_err(),
            format!(
                "profile \"{name}\": behavior-only setting(s) \
                 ephemeralSettings.loopDetectionEnabled, \
                 ephemeralSettings.streaming are unsupported for \
                 OpenAI Responses"
            )
        );
    }

    // Common exact metadata (`emojifilter: auto`) stays accepted on Responses.
    let mut with_emoji = base.clone();
    with_emoji["ephemeralSettings"]["emojifilter"] = json!("auto");
    parse_profile_value(&with_emoji, "responses").unwrap();
}

#[test]
fn codex_disabled_tools_reject_malformed_lists() {
    let base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();

    let mut malformed = base.clone();
    malformed["ephemeralSettings"]["tools.disabled"] = json!("not-an-array");
    assert!(parse_profile_value(&malformed, "gpt56solhigh")
        .unwrap_err()
        .contains("'tools.disabled' must be an array"));

    let mut non_string = base.clone();
    non_string["ephemeralSettings"]["tools.disabled"] = json!([3]);
    assert!(parse_profile_value(&non_string, "gpt56solhigh")
        .unwrap_err()
        .contains("'tools.disabled' entries must be strings"));

    for tool in ["".to_string(), "x".repeat(65), "control\nname".to_string()] {
        let mut unbounded = base.clone();
        unbounded["ephemeralSettings"]["tools.disabled"] = json!([tool]);
        assert!(parse_profile_value(&unbounded, "gpt56solhigh")
            .unwrap_err()
            .contains("bounded tool names"));
    }

    for (tools, expected) in [
        (None, Vec::<String>::new()),
        (Some(json!([])), vec![]),
        (Some(json!(["x".repeat(64)])), vec!["x".repeat(64)]),
    ] {
        let mut valid = base.clone();
        valid["ephemeralSettings"]
            .as_object_mut()
            .unwrap()
            .remove("tools.disabled");
        if let Some(tools) = tools {
            valid["ephemeralSettings"]["tools.disabled"] = tools;
        }
        let parsed = parse_profile_value(&valid, "gpt56solhigh").unwrap();
        assert_eq!(parsed.ephemeral.disabled_tools, expected);
    }
}

#[test]
fn codex_removed_tool_spelling_loads_as_an_ignored_key() {
    let base: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();
    for current in [None, Some(json!([])), Some(json!(["google_web_fetch"]))] {
        for removed in [
            json!([]),
            json!(["google_web_fetch"]),
            json!(["read_file"]),
            json!([3]),
            json!(false),
        ] {
            let mut value = base.clone();
            let settings = value["ephemeralSettings"].as_object_mut().unwrap();
            settings.remove("tools.disabled");
            if let Some(current) = &current {
                settings.insert("tools.disabled".to_string(), current.clone());
            }
            settings.insert("disabled-tools".to_string(), removed);
            // The removed spelling is an unrecognized key: it loads as inert
            // metadata (named by the single stderr warning) and never becomes a
            // disabled tool. Only the recognized `tools.disabled` applies.
            let parsed = parse_profile_value(&value, "gpt56solhigh").unwrap();
            assert_eq!(
                parsed.ephemeral.unsupported,
                vec!["disabled-tools".to_string()]
            );
            let expected = if current == Some(json!(["google_web_fetch"])) {
                vec!["google_web_fetch".to_string()]
            } else {
                Vec::new()
            };
            assert_eq!(parsed.ephemeral.disabled_tools, expected);
        }
    }
}

#[test]
fn removed_tool_spelling_follows_each_non_codex_parser() {
    for key in ["disabled-tools", "unowned-tool-setting", "tools.disabled"] {
        for value in [json!([]), json!(["read_file"]), json!(false)] {
            for provider in ["openai", "anthropic"] {
                for discriminator in [
                    json!({}),
                    json!({"chat_template_kwargs": {"enable_thinking": true}}),
                ] {
                    let profile = json!({
                        "provider": provider,
                        "model": "fixture-model",
                        "modelParams": discriminator,
                        "ephemeralSettings": {key: value.clone()}
                    });
                    let parsed = parse_profile_value(&profile, "unknown").unwrap();
                    assert_eq!(parsed.ephemeral.unsupported, vec![key.to_string()]);
                    assert!(parsed.ephemeral.disabled_tools.is_empty());
                }
            }
            // Responses loads an unrecognized key as inert metadata too: the
            // single stderr warning names it, and nothing is applied.
            for selection in [json!({}), json!({"apiMode": "responses"})] {
                let mut settings = selection;
                settings[key] = value.clone();
                let provider = if settings.get("apiMode").is_some() {
                    "openai"
                } else {
                    "openai-responses"
                };
                let parsed = parse_profile_value(&json!({"provider": provider, "model": "fixture-model", "ephemeralSettings": settings}), "unknown").unwrap();
                assert!(parsed.ephemeral.disabled_tools.is_empty());
            }
        }
    }
}
