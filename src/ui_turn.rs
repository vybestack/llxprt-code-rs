//! `turn.run` target resolution (#452-#453).
//!
//! A UI turn carries a validated target in `data`: an optional
//! `use_local` flag, a `target` naming a saved connection and its
//! revision, and optional `overrides` (the `ProfilePatch` fields).
//! Resolution re-reads the saved profile and the connection store,
//! checks both revisions, validates overrides against the target
//! connection, and returns an in-memory profile document. The run
//! path re-parses that document with the ordinary profile parser, so
//! endpoint, provider/API, model, parameters, and auth all reach
//! backend construction from one snapshot, never from a second read
//! of the profile file. Use-local turns never write the profile.

use crate::connections::{self, ApiKind, AuthKind, Connection, Implementation};
use crate::profile::Profile;
use crate::profiles_ui::{self, ProfilePatch};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnError {
    StaleRevision { current: u64 },
    ConnectionNotFound(String),
    ProfileNotFound(String),
    Invalid(String),
    TargetMismatch(String),
    UnsupportedAuth(String),
    Io(String),
}

impl TurnError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleRevision { .. } => "stale_revision",
            Self::ConnectionNotFound(_) => "connection_not_found",
            Self::ProfileNotFound(_) => "profile_not_found",
            Self::Invalid(_) => "invalid_patch",
            Self::TargetMismatch(_) => "target_mismatch",
            Self::UnsupportedAuth(_) => "unsupported_auth",
            Self::Io(_) => "profiles",
        }
    }
}

impl std::fmt::Display for TurnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleRevision { current } => {
                write!(f, "stale revision; current revision is {current}")
            }
            Self::ConnectionNotFound(id) => write!(f, "no connection {id}"),
            Self::ProfileNotFound(name) => write!(f, "profile {name} not found"),
            Self::Invalid(m) => write!(f, "{m}"),
            Self::TargetMismatch(m) => write!(f, "{m}"),
            Self::UnsupportedAuth(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "{m}"),
        }
    }
}

impl std::error::Error for TurnError {}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TurnOverrides {
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_output: Option<u64>,
    pub context_limit: Option<u64>,
    pub thinking_effort: Option<String>,
    pub streaming: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TurnTarget {
    pub connection: String,
    pub revision: u64,
}

/// Resolve a `turn.run` request into an in-memory profile.
///
/// `data` shape: `{"use_local": bool, "target": {"connection": id,
/// "revision": u64}, "overrides": {...}}`. Every field is optional
/// except that a `target` needs both fields; absent `target` falls
/// back to the saved profile's `llxprt-connection` binding, and
/// absent `overrides` keeps the saved profile's settings.
pub fn resolve_turn(
    root: &Path,
    profile_name: &str,
    profile_revision: Option<u64>,
    data: Option<&serde_json::Value>,
) -> Result<Profile, TurnError> {
    resolve(root, profile_name, profile_revision, data, true)
}

/// [`resolve_turn`] without reading any credential store, for read-only projections.
pub(crate) fn resolve_without_credentials(
    root: &Path,
    profile_name: &str,
    profile_revision: Option<u64>,
    data: Option<&serde_json::Value>,
) -> Result<Profile, TurnError> {
    resolve(root, profile_name, profile_revision, data, false)
}

/// The explicit target, or the saved profile's connection binding.
fn turn_target(
    data: Option<&serde_json::Map<String, serde_json::Value>>,
    doc: &serde_json::Value,
) -> Result<Option<TurnTarget>, TurnError> {
    let Some(target) = data.and_then(|m| m.get("target")) else {
        return Ok(
            profiles_ui::doc_connection(doc).map(|connection| TurnTarget {
                connection,
                revision: 0,
            }),
        );
    };
    let Some(target) = target.as_object() else {
        return Err(TurnError::Invalid("target must be an object".into()));
    };
    let Some(connection) = target.get("connection").and_then(serde_json::Value::as_str) else {
        return Err(TurnError::Invalid("target.connection is required".into()));
    };
    let Some(revision) = target.get("revision").and_then(serde_json::Value::as_u64) else {
        return Err(TurnError::Invalid("target.revision is required".into()));
    };
    Ok(Some(TurnTarget {
        connection: connection.to_string(),
        revision,
    }))
}

fn resolve(
    root: &Path,
    profile_name: &str,
    profile_revision: Option<u64>,
    data: Option<&serde_json::Value>,
    check_credentials: bool,
) -> Result<Profile, TurnError> {
    let data = data.and_then(serde_json::Value::as_object);
    let use_local = data
        .and_then(|m| m.get("use_local"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    if let Some(v) = data.and_then(|m| m.get("use_local")) {
        if v.as_bool().is_none() {
            return Err(TurnError::Invalid("use_local must be a boolean".into()));
        }
    }
    let mut doc = profiles_ui::read_profile_doc(root, profile_name)
        .map_err(|e| TurnError::Io(e.to_string()))?
        .ok_or_else(|| TurnError::ProfileNotFound(profile_name.to_string()))?;
    let current = profiles_ui::doc_revision(&doc);
    if let Some(expected) = profile_revision {
        if expected != current {
            return Err(TurnError::StaleRevision { current });
        }
    }
    let Some(target) = turn_target(data, &doc)? else {
        // A profile with no saved connection binding is a plain headless
        // profile: no target to pin, so fall through to the ordinary run path
        // with the parsed document. Overrides still apply.
        let overrides = parse_overrides(data.and_then(|m| m.get("overrides")))?;
        let effective = merge_overrides(&doc, &overrides);
        return parse_profile(profile_name, apply_overrides_only(&doc, &effective));
    };
    let explicit_target = data.and_then(|m| m.get("target")).is_some();
    let conn = connections::get_connection(root, &target.connection)
        .map_err(|e| TurnError::Io(e.to_string()))?
        .ok_or_else(|| TurnError::ConnectionNotFound(target.connection.clone()))?;
    connections::validate_connection(&conn, &[], true).map_err(TurnError::Invalid)?;
    if explicit_target && conn.revision != target.revision {
        return Err(TurnError::StaleRevision {
            current: conn.revision,
        });
    }
    let saved_connection = profiles_ui::doc_connection(&doc);
    if explicit_target && !use_local && saved_connection.as_deref() != Some(conn.id.as_str()) {
        return Err(TurnError::TargetMismatch(
            "target connection differs from the saved profile connection; use use_local to override".into(),
        ));
    }
    // Overrides: validate against the target connection exactly as
    // profiles.validate does, before any document is built.
    let overrides = parse_overrides(data.and_then(|m| m.get("overrides")))?;
    let effective = merge_overrides(&doc, &overrides);
    validate_effective(&conn, &effective, profile_name)?;
    // Auth references resolve through the same named-key abstraction used by
    // the ordinary profile parser. Never fall back to stored profile credentials.
    if check_credentials
        && matches!(
            conn.auth_source.kind(),
            Some(AuthKind::NamedKey | AuthKind::Keychain)
        )
        && !crate::connections::auth_presence(&conn.auth_source).unwrap_or(false)
    {
        return Err(TurnError::UnsupportedAuth(
            "the selected connection credential is not available".into(),
        ));
    }
    apply_connection(&mut doc, &conn, &effective);
    crate::profile::parse_profile_value(&doc, profile_name).map_err(TurnError::Invalid)
}

fn parse_overrides(v: Option<&serde_json::Value>) -> Result<TurnOverrides, TurnError> {
    let Some(v) = v else {
        return Ok(TurnOverrides::default());
    };
    let Some(m) = v.as_object() else {
        return Err(TurnError::Invalid("overrides must be an object".into()));
    };
    let allowed = [
        "model",
        "temperature",
        "top_p",
        "max_output",
        "context_limit",
        "thinking_effort",
        "streaming",
    ];
    if let Some(k) = m.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(TurnError::Invalid(format!("unknown override field {k}")));
    }
    let strv = |k: &str| -> Result<Option<String>, TurnError> {
        match m.get(k) {
            None => Ok(None),
            Some(serde_json::Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(TurnError::Invalid(format!("{k} must be a string"))),
        }
    };
    let numv = |k: &str| -> Result<Option<f64>, TurnError> {
        match m.get(k) {
            None => Ok(None),
            Some(v) => v
                .as_f64()
                .map(Some)
                .ok_or_else(|| TurnError::Invalid(format!("{k} must be a number"))),
        }
    };
    let u64v = |k: &str| -> Result<Option<u64>, TurnError> {
        match m.get(k) {
            None => Ok(None),
            Some(v) => v
                .as_u64()
                .map(Some)
                .ok_or_else(|| TurnError::Invalid(format!("{k} must be an integer"))),
        }
    };
    Ok(TurnOverrides {
        model: strv("model")?,
        temperature: numv("temperature")?,
        top_p: numv("top_p")?,
        max_output: u64v("max_output")?,
        context_limit: u64v("context_limit")?,
        thinking_effort: strv("thinking_effort")?,
        streaming: match m.get("streaming") {
            None => None,
            Some(serde_json::Value::Bool(b)) => Some(*b),
            Some(_) => return Err(TurnError::Invalid("streaming must be a boolean".into())),
        },
    })
}

/// The effective patch: overrides on top of the saved profile's
/// values, so validation sees the whole request.
#[derive(Debug, Clone, PartialEq)]
pub struct EffectivePatch {
    pub model: String,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_output: Option<u64>,
    pub context_limit: Option<u64>,
    pub thinking_effort: Option<String>,
    pub streaming: Option<bool>,
}

fn saved_value(doc: &serde_json::Value, path: &[&str]) -> Option<serde_json::Value> {
    let mut cur = doc;
    for key in path {
        cur = cur.get(*key)?;
    }
    Some(cur.clone())
}

fn merge_overrides(doc: &serde_json::Value, o: &TurnOverrides) -> EffectivePatch {
    let model = o
        .model
        .clone()
        .or_else(|| saved_value(doc, &["model"]).and_then(|v| v.as_str().map(str::to_string)));
    let saved_num = |path: &[&str]| saved_value(doc, path).and_then(|v| v.as_f64());
    let saved_u64 = |path: &[&str]| saved_value(doc, path).and_then(|v| v.as_u64());
    EffectivePatch {
        model: model.unwrap_or_default(),
        temperature: o
            .temperature
            .or_else(|| saved_num(&["modelParams", "temperature"])),
        top_p: o.top_p.or_else(|| saved_num(&["modelParams", "top_p"])),
        max_output: o
            .max_output
            .or_else(|| saved_u64(&["ephemeralSettings", "maxOutput"])),
        context_limit: o
            .context_limit
            .or_else(|| saved_u64(&["ephemeralSettings", "context-limit"])),
        thinking_effort: o.thinking_effort.clone().or_else(|| {
            saved_value(doc, &["ephemeralSettings", "reasoning.effort"])
                .and_then(|v| v.as_str().map(str::to_string))
        }),
        streaming: o.streaming.or_else(|| {
            saved_value(doc, &["ephemeralSettings", "streaming"])
                .and_then(|v| v.as_str().map(|s| s == "enabled"))
        }),
    }
}

fn validate_effective(conn: &Connection, p: &EffectivePatch, name: &str) -> Result<(), TurnError> {
    if p.model.is_empty()
        || p.model.chars().count() > connections::MAX_MODEL_CHARS
        || p.model.chars().any(char::is_control)
    {
        return Err(TurnError::Invalid("model is invalid".into()));
    }
    if let Some(t) = p.temperature {
        if !t.is_finite() || !(0.0..=2.0).contains(&t) {
            return Err(TurnError::Invalid(
                "temperature must be a finite number from 0 to 2".into(),
            ));
        }
    }
    if let Some(v) = p.top_p {
        if !v.is_finite() || !(0.0..=1.0).contains(&v) {
            return Err(TurnError::Invalid(
                "top_p must be a finite number from 0 to 1".into(),
            ));
        }
    }
    if p.max_output.is_some_and(|v| v == 0) {
        return Err(TurnError::Invalid("max_output must be positive".into()));
    }
    if p.context_limit.is_some_and(|v| v == 0) {
        return Err(TurnError::Invalid("context_limit must be positive".into()));
    }
    if let Some(e) = &p.thinking_effort {
        if !matches!(e.as_str(), "off" | "low" | "medium" | "high") {
            return Err(TurnError::Invalid(
                "thinking_effort must be off, low, medium, or high".into(),
            ));
        }
    }
    if conn.implementation == Implementation::Codex {
        if p.context_limit.is_none() {
            return Err(TurnError::Invalid(
                "codex profiles require a positive context_limit".into(),
            ));
        }
        if p.streaming.is_some() {
            return Err(TurnError::Invalid(
                "codex streaming is fixed by the implementation".into(),
            ));
        }
        // Codex parses reasoning only from the full settings; an
        // effort override without the saved enabled/summary shape
        // would be dropped, so refuse it here.
        if p.thinking_effort.is_some() {
            return Err(TurnError::Invalid(
                "thinking_effort overrides require the saved Codex reasoning settings".into(),
            ));
        }
        let _ = name;
    }
    let _ = name;
    Ok(())
}

/// Auth: only a worker-approved named-key ref becomes the
/// `auth-key-name` selector. `none` clears inline credentials;
/// local-oauth/keychain are resolved by the worker at turn time
/// and must not fall back to stale inline keys.
fn apply_auth(eph: &mut serde_json::Map<String, serde_json::Value>, conn: &Connection) {
    if matches!(
        conn.auth_source.kind(),
        Some(AuthKind::NamedKey | AuthKind::Keychain)
    ) {
        if let Some(r) = &conn.auth_source.ref_ {
            eph.insert("auth-key-name".into(), serde_json::Value::String(r.clone()));
        }
        return;
    }
    eph.remove("auth-key");
    eph.remove("auth-keyfile");
    eph.remove("auth-key-name");
}

/// Write the resolved connection and effective settings into the
/// in-memory document. Only keys the ordinary parser understands
/// are set; `llxprt-connection` stays as the inert binding marker.
fn apply_connection(doc: &mut serde_json::Value, conn: &Connection, p: &EffectivePatch) {
    let Some(obj) = doc.as_object_mut() else {
        return;
    };
    obj.insert(
        "provider".into(),
        serde_json::Value::String(conn.implementation.as_str().to_string()),
    );
    obj.insert("model".into(), serde_json::Value::String(p.model.clone()));
    let mut params = match obj.get_mut("modelParams") {
        Some(serde_json::Value::Object(m)) => std::mem::take(m),
        _ => serde_json::Map::new(),
    };
    if let Some(v) = p.temperature {
        params.insert("temperature".into(), serde_json::json!(v));
    }
    if let Some(v) = p.top_p {
        params.insert("top_p".into(), serde_json::json!(v));
    }
    if !params.is_empty() {
        obj.insert("modelParams".into(), serde_json::Value::Object(params));
    }
    let mut eph = match obj.get_mut("ephemeralSettings") {
        Some(serde_json::Value::Object(m)) => std::mem::take(m),
        _ => serde_json::Map::new(),
    };
    // The endpoint and auth binding come from the connection, not
    // from the saved profile: a saved profile may name a connection
    // whose endpoint has since moved.
    eph.insert(
        "base-url".into(),
        serde_json::Value::String(conn.endpoint.clone()),
    );
    eph.insert(
        "llxprt-connection".into(),
        serde_json::Value::String(conn.id.clone()),
    );
    if let Some(mode) = conn.api.api_mode() {
        eph.insert(
            "apiMode".into(),
            serde_json::Value::String(mode.to_string()),
        );
    }
    apply_auth(&mut eph, conn);
    if let Some(v) = p.context_limit {
        eph.insert("context-limit".into(), serde_json::Value::from(v));
    }
    if let Some(v) = p.max_output {
        eph.insert("maxOutput".into(), serde_json::Value::from(v));
    }
    if let Some(e) = &p.thinking_effort {
        if conn.api == ApiKind::Responses {
            eph.insert(
                "reasoning.effort".into(),
                serde_json::Value::String(e.clone()),
            );
        }
    }
    if let Some(s) = p.streaming {
        eph.insert(
            "streaming".into(),
            serde_json::Value::String(if s {
                "enabled".into()
            } else {
                "disabled".into()
            }),
        );
    }
    obj.insert("ephemeralSettings".into(), serde_json::Value::Object(eph));
}

fn parse_profile(name: &str, doc: serde_json::Value) -> Result<Profile, TurnError> {
    crate::profile::parse_profile_value(&doc, name).map_err(TurnError::Invalid)
}

/// Apply override values onto a saved profile document without a
/// connection target. Used for plain headless profiles that carry
/// no `llxprt-connection` binding.
fn apply_overrides_only(doc: &serde_json::Value, p: &EffectivePatch) -> serde_json::Value {
    let mut doc = doc.clone();
    let Some(obj) = doc.as_object_mut() else {
        return doc;
    };
    if !p.model.is_empty() {
        obj.insert("model".into(), serde_json::Value::String(p.model.clone()));
    }
    let mut params = match obj.get_mut("modelParams") {
        Some(serde_json::Value::Object(m)) => std::mem::take(m),
        _ => serde_json::Map::new(),
    };
    if let Some(v) = p.temperature {
        params.insert("temperature".into(), serde_json::json!(v));
    }
    if let Some(v) = p.top_p {
        params.insert("top_p".into(), serde_json::json!(v));
    }
    if !params.is_empty() {
        obj.insert("modelParams".into(), serde_json::Value::Object(params));
    }
    let mut eph = match obj.get_mut("ephemeralSettings") {
        Some(serde_json::Value::Object(m)) => std::mem::take(m),
        _ => serde_json::Map::new(),
    };
    if let Some(v) = p.context_limit {
        eph.insert("context-limit".into(), serde_json::Value::from(v));
    }
    if let Some(v) = p.max_output {
        eph.insert("maxOutput".into(), serde_json::Value::from(v));
    }
    if let Some(e) = &p.thinking_effort {
        eph.insert(
            "reasoning.effort".into(),
            serde_json::Value::String(e.clone()),
        );
    }
    if let Some(s) = p.streaming {
        eph.insert(
            "streaming".into(),
            serde_json::Value::String(if s {
                "enabled".into()
            } else {
                "disabled".into()
            }),
        );
    }
    obj.insert("ephemeralSettings".into(), serde_json::Value::Object(eph));
    doc
}

/// Re-exported for callers that build a `ProfilePatch` from a turn.
pub fn patch_from_effective(name: &str, conn: &Connection, p: &EffectivePatch) -> ProfilePatch {
    ProfilePatch {
        name: Some(name.to_string()),
        connection: Some(conn.id.clone()),
        model: Some(p.model.clone()),
        temperature: p.temperature,
        top_p: p.top_p,
        max_output: p.max_output,
        context_limit: p.context_limit,
        thinking_effort: p.thinking_effort.clone(),
        streaming: p.streaming,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_overrides_rejects_unknown_and_bad_types() {
        let v = serde_json::json!({"bogus": 1});
        assert!(parse_overrides(Some(&v)).is_err());
        let v = serde_json::json!({"temperature": "hot"});
        assert!(parse_overrides(Some(&v)).is_err());
        let v = serde_json::json!({"max_output": 1.5});
        assert!(parse_overrides(Some(&v)).is_err());
    }
}
