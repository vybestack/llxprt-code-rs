use super::*;

#[test]
fn compatible_providers_use_only_their_own_settings_keyfile() {
    for provider in ["OpenRouter", "LM Studio", "Fireworks"] {
        let dir = tempfile::tempdir().unwrap();
        let own_key = dir.path().join("own.key");
        std::fs::write(&own_key, "provider-key\n").unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "providerKeyfiles": { provider: own_key }
            }))
            .unwrap(),
        )
        .unwrap();
        let mut profile = base_profile();
        profile.provider = provider.to_string();
        profile.ephemeral.auth_key = None;
        profile.ephemeral.auth_keyfile_orig = None;
        profile.ephemeral.base_url = Some(crate::profile::RedactedUrl::from_unvalidated(
            "https://api.example.com/v1",
        ));
        assert_eq!(
            crate::model::resolve_api_key(&profile, false, dir.path()).unwrap(),
            "provider-key",
            "{provider}"
        );

        std::fs::write(
            dir.path().join("settings.json"),
            serde_json::to_vec(&serde_json::json!({
                "providerKeyfiles": { "openai": own_key }
            }))
            .unwrap(),
        )
        .unwrap();
        assert!(
            matches!(
                crate::model::resolve_api_key(&profile, false, dir.path()),
                Err(crate::model::ModelError::NoKeyfile)
            ),
            "{provider}"
        );
    }
}

#[test]
fn loopback_profile_without_credentials_resolves_an_empty_key() {
    for provider in ["openai", "OpenRouter", "LM Studio", "Fireworks"] {
        for (from_file, endpoint) in [
            (true, "http://127.0.0.1:1234/v1"),
            (true, "http://localhost:1234/v1"),
            (false, "http://[::1]:1234/v1"),
        ] {
            let profile = parse_profile_value(
                &serde_json::json!({
                    "provider": provider,
                    "model": "qwen/lm-studio",
                    "ephemeralSettings": { "base-url": endpoint }
                }),
                "loopback",
            )
            .unwrap();
            let config = crate::model::ModelConfig::from_profile_in(
                &profile,
                from_file,
                false,
                std::path::Path::new("/definitely-no-settings"),
            )
            .unwrap_or_else(|e| panic!("{provider} {endpoint}: {e}"));
            assert!(config.api_key.is_empty(), "{provider} {endpoint}");
            assert!(config.keyfile_path.is_none(), "{provider} {endpoint}");
            assert!(config.secret_values().is_empty(), "{provider} {endpoint}");
        }
    }
}
