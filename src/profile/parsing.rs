use serde_json::{Map, Value};

const TOP_LEVEL_KEYS: &[&str] = &[
    "version",
    "provider",
    "auth",
    "model",
    "modelParams",
    "ephemeralSettings",
    "name",
    "_note",
    "type",
    // Worker-owned revision marker written by `profiles.save` (#453); read by
    // `profiles_ui`, inert for profile parsing.
    "llxprt-revision",
];

pub(super) const LOAD_BALANCER_UNSUPPORTED_MESSAGE: &str =
    "load-balancer profiles are not supported";

pub(super) fn validate_top_level(
    object: &Map<String, Value>,
    profile_name: &str,
) -> Result<(), String> {
    if object.contains_key("policy")
        || object.contains_key("profiles")
        || object.contains_key("contextLimit")
        || object.contains_key("loadBalancer")
    {
        return Err(LOAD_BALANCER_UNSUPPORTED_MESSAGE.to_string());
    }

    if let Some(version) = object.get("version") {
        if version.as_u64() != Some(1) {
            return Err(format!(
                "profile {profile_name:?}: 'version' must be the integer 1"
            ));
        }
    }

    if let Some(profile_type) = object.get("type") {
        match profile_type.as_str() {
            Some("standard") => {}
            Some("loadbalancer") => {
                return Err(LOAD_BALANCER_UNSUPPORTED_MESSAGE.to_string());
            }
            _ => {
                return Err(format!(
                    "profile {profile_name:?}: 'type' must be exactly 'standard'"
                ));
            }
        }
    }

    for key in ["name", "_note"] {
        if let Some(value) = object.get(key) {
            let text = value
                .as_str()
                .ok_or_else(|| format!("profile {profile_name:?}: '{key}' must be a string"))?;
            if text.len() > crate::redact::MAX_PROMPT_NOTE_BYTES {
                return Err(format!(
                    "profile {profile_name:?}: '{key}' exceeds the metadata size limit"
                ));
            }
        }
    }

    if let Some(key) = object.keys().find(|key| {
        !TOP_LEVEL_KEYS.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "policy" | "profiles" | "contextLimit" | "loadBalancer"
            )
    }) {
        return Err(format!(
            "profile {profile_name:?}: unsupported top-level setting '{key}'"
        ));
    }

    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OAuthPolicy {
    All,
    Buckets(Vec<String>),
}

pub(super) fn parse_auth(value: &Value, provider: &Value) -> Result<OAuthPolicy, String> {
    if provider != "codex" {
        return Err("top-level 'auth' requires the 'codex' provider".into());
    }
    let auth = value.as_object().ok_or("'auth' must be an object")?;
    if auth.get("type").and_then(Value::as_str) != Some("oauth") {
        return Err("'auth.type' must be exactly 'oauth'".into());
    }
    if let Some(key) = auth
        .keys()
        .find(|key| !matches!(key.as_str(), "type" | "bucketSelector" | "buckets"))
    {
        return Err(format!("unsupported auth setting {key:?}"));
    }
    match (auth.get("buckets"), auth.get("bucketSelector")) {
        (Some(_), Some(_)) => {
            Err("'auth.buckets' and 'auth.bucketSelector' are mutually exclusive".into())
        }
        (None, None) => Err("'auth' requires exactly one of 'buckets' or 'bucketSelector'".into()),
        (None, Some(selector)) if selector == "all" => Ok(OAuthPolicy::All),
        (None, Some(_)) => Err("'auth.bucketSelector' must be exactly 'all'".into()),
        (Some(buckets), None) => parse_buckets(buckets).map(OAuthPolicy::Buckets),
    }
}

fn parse_buckets(value: &Value) -> Result<Vec<String>, String> {
    let entries = value
        .as_array()
        .filter(|items| !items.is_empty())
        .ok_or("'auth.buckets' must be a non-empty array")?;
    let mut seen = std::collections::BTreeSet::new();
    let mut buckets = Vec::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let name = entry
            .as_str()
            .ok_or_else(|| format!("auth.buckets[{i}] must be a string"))?;
        validate_bucket_name(name).map_err(|problem| format!("auth.buckets[{i}] {problem}"))?;
        if !seen.insert(name) {
            return Err(format!("auth.buckets[{i}] is a duplicate bucket name"));
        }
        buckets.push(name.to_owned());
    }
    Ok(buckets)
}

pub(crate) fn validate_bucket_name(name: &str) -> Result<(), &'static str> {
    if name.trim().is_empty() {
        return Err("must be non-empty");
    }
    if name.contains([':', '{', '}']) {
        return Err("must not contain ':' or braces");
    }
    if name.chars().any(char::is_control) {
        return Err("must not contain control characters");
    }
    Ok(())
}
