use super::*;

fn parse(provider: &str, auth: serde_json::Value) -> Result<Profile, String> {
    let mut profile: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/profiles/gpt56solhigh.json"
    ))
    .unwrap();
    profile["provider"] = json!(provider);
    profile["auth"] = auth;
    parse_profile_value(&profile, "auth")
}

#[test]
fn stock_codex_oauth_policies_are_typed() {
    for (auth, expected) in [
        (
            json!({"type":"oauth", "bucketSelector":"all"}),
            OAuthPolicy::All,
        ),
        (
            json!({"type":"oauth", "buckets":["claudius", "default"]}),
            OAuthPolicy::Buckets(vec!["claudius".into(), "default".into()]),
        ),
    ] {
        assert_eq!(parse("codex", auth).unwrap().auth, Some(expected));
    }
}

#[test]
fn invalid_auth_names_the_problem_without_echoing_values() {
    for (auth, problem) in [
        (json!(null), "object"),
        (json!([]), "object"),
        (json!({}), "auth.type"),
        (json!({"type":true}), "auth.type"),
        (json!({"type":"apikey"}), "oauth"),
        (json!({"type":"named-key"}), "oauth"),
        (json!({"type":"oauth"}), "exactly one"),
        (
            json!({"type":"oauth", "buckets":["a"], "bucketSelector":"all"}),
            "mutually exclusive",
        ),
        (json!({"type":"oauth", "bucketSelector":"default"}), "all"),
        (
            json!({"type":"oauth", "bucketSelector":false}),
            "bucketSelector",
        ),
        (
            json!({"type":"oauth", "buckets":["a"], "extra":"do-not-echo"}),
            "extra",
        ),
        (json!({"type":"oauth", "buckets":"a"}), "array"),
        (json!({"type":"oauth", "buckets":[]}), "non-empty"),
        (json!({"type":"oauth", "buckets":[null]}), "string"),
        (json!({"type":"oauth", "buckets":[""]}), "non-empty"),
        (json!({"type":"oauth", "buckets":["a", "a"]}), "duplicate"),
        (json!({"type":"oauth", "buckets":["a:b"]}), ":"),
        (json!({"type":"oauth", "buckets":["{a"]}), "braces"),
        (json!({"type":"oauth", "buckets":["a}"]}), "braces"),
    ] {
        let error = parse("codex", auth).unwrap_err();
        assert!(error.contains(problem), "expected {problem} in {error}");
        assert!(!error.contains("do-not-echo"));
    }
}

#[test]
fn other_providers_cannot_use_codex_auth() {
    for provider in ["openai", "anthropic", "claudecode"] {
        let error = parse(provider, json!({"type":"oauth", "buckets":["default"]})).unwrap_err();
        assert!(error.contains("auth"));
        assert!(error.contains("codex"), "{error}");
    }
}
