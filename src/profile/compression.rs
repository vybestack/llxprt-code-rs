//! Compression settings, read the same way for every provider.
use serde_json::{Map, Value};

const THRESHOLD: &str = "compression-threshold";
const PROFILE: &str = "compression.profile";
/// Share of the context limit a request may reach before the session is compressed.
const DEFAULT_THRESHOLD: f64 = 0.85;

#[derive(Clone, Debug, PartialEq)]
pub struct CompressionSettings {
    pub threshold: f64,
    /// Profile that writes the summary. The session's own profile when absent.
    pub profile: Option<String>,
}

impl Default for CompressionSettings {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            profile: None,
        }
    }
}

pub(super) fn is_key(key: &str) -> bool {
    matches!(key, THRESHOLD | PROFILE)
}

pub(super) fn parse(
    ephemeral: Option<&Map<String, Value>>,
    name: &str,
) -> Result<CompressionSettings, String> {
    let mut settings = CompressionSettings::default();
    let Some(map) = ephemeral else {
        return Ok(settings);
    };
    if let Some(value) = map.get(THRESHOLD) {
        settings.threshold = value
            .as_f64()
            .filter(|n| *n > 0.0 && *n <= 1.0)
            .ok_or_else(|| {
                format!("profile {name:?}: '{THRESHOLD}' must be a number above 0 and at most 1")
            })?;
    }
    if let Some(value) = map.get(PROFILE) {
        let profile = value
            .as_str()
            .filter(|profile| !profile.trim().is_empty())
            .ok_or_else(|| format!("profile {name:?}: '{PROFILE}' must name a profile"))?;
        settings.profile = Some(profile.to_string());
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use crate::profile::parse_profile_value;
    use serde_json::json;

    fn profile(provider: &str, extra: serde_json::Value) -> serde_json::Value {
        let mut value = json!({
            "version": 1, "provider": provider, "model": "m",
            "modelParams": {}, "ephemeralSettings": {"context-limit": 200000}
        });
        for (key, entry) in extra.as_object().unwrap() {
            value["ephemeralSettings"][key] = entry.clone();
        }
        value
    }

    #[test]
    fn every_provider_reads_the_same_settings() {
        for provider in ["openai", "anthropic", "openai-responses", "codex"] {
            let plain = parse_profile_value(&profile(provider, json!({})), "p").unwrap();
            assert_eq!(plain.ephemeral.compression, Default::default());
            assert_eq!(plain.ephemeral.compression.threshold, 0.85);

            let set = json!({"compression-threshold": 0.5, "compression.profile": "small"});
            let set = parse_profile_value(&profile(provider, set), "p").unwrap();
            assert_eq!(set.ephemeral.compression.threshold, 0.5, "{provider}");
            assert_eq!(set.ephemeral.compression.profile.as_deref(), Some("small"));
            assert!(set.ephemeral.unsupported.is_empty(), "{provider}");
        }
    }

    #[test]
    fn bad_values_are_refused() {
        for bad in [
            json!({"compression-threshold": 0}),
            json!({"compression-threshold": 1.01}),
            json!({"compression-threshold": "0.5"}),
            json!({"compression.profile": " "}),
            json!({"compression.profile": 3}),
        ] {
            assert!(parse_profile_value(&profile("openai", bad), "p").is_err());
        }
    }
}
