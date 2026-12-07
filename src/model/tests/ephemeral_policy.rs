//! Unknown `ephemeralSettings` keys load as inert metadata on a Chat config,
//! and the response-shape keys refuse with the reason.

#[test]
fn unrecognized_ephemeral_key_loads_inert() {
    use crate::profile::ModelParams;
    let inner = crate::profile::Profile {
        ephemeral: crate::profile::EphemeralSettings {
            base_url: Some(crate::profile::RedactedUrl::from_unvalidated(
                "http://127.0.0.1:1/v1",
            )),
            auth_key: Some("k".into()),
            unsupported: vec!["maxRetrywait".into()],
            ..Default::default()
        },
        model_params: ModelParams::default(),
        ..super::base_profile()
    };
    crate::model::ModelConfig::from_profile(&inner, true, true)
        .expect("an unrecognized ephemeral key must not refuse the config");
}

#[test]
fn response_shape_keys_refuse_with_the_shape_reason() {
    for key in ["n", "best_of"] {
        let value = serde_json::json!({
            "provider": "openai",
            "model": "m",
            "modelParams": {key: 2},
            "ephemeralSettings": {
                "base-url": "http://127.0.0.1:1/v1",
                "auth-key": "k"
            }
        });
        let error = super::load_err(&value, "shape-refusal", false);
        assert!(error.contains(key), "{key}: {error}");
        assert!(
            error.to_lowercase().contains("response shape"),
            "{key}: the refusal must say why: {error}"
        );
    }
}

#[test]
fn class_six_refusals_precede_the_keyfile_read() {
    // Response-shape rejection (class 6) precedes the keyfile read; the
    // unrecognized ephemeral key is inert and gates nothing, so the shape
    // key carries the ordering evidence.
    let marker_and_unsupported = serde_json::json!({
        "provider": "openai",
        "model": "m",
        "ephemeralSettings": {
            "base-url": "https://api.example.com/v1",
            "shell-replacement": true,
            "maxRetrywait": 1000,
            "auth-keyfile": "~/definitely-missing.key"
        },
        "modelParams": {"n": 2}
    });
    let error = super::load_err(&marker_and_unsupported, "ordering", false);
    assert!(error.contains("response shape"), "{error}");
    assert!(error.contains('n'), "{error}");

    // With only the inert ephemeral key left, credential resolution still
    // refuses first: the key itself gates nothing.
    let ephemeral_only = serde_json::json!({
        "provider": "openai",
        "model": "m",
        "ephemeralSettings": {
            "base-url": "https://api.example.com/v1",
            "maxRetrywait": 1000,
            "auth-keyfile": "~/definitely-missing.key"
        }
    });
    let error = super::load_err(&ephemeral_only, "ordering", false);
    assert!(
        error.contains("keyfile"),
        "the inert key must not refuse before the keyfile read: {error}"
    );
}
