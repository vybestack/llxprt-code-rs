//! Provider/profile UI state: typed pickers and forms backed by
//! worker ops only. Chat never reads profile files or credentials;
//! every row is decoded from a worker reply and every submission
//! carries the worker's base revision.

use crate::chat::controls::{Field, Form, Row};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionRow {
    pub id: String,
    pub name: String,
    pub implementation: String,
    pub api: String,
    pub endpoint: String,
    pub revision: u64,
    #[serde(default)]
    pub auth_kind: Option<String>,
    #[serde(default)]
    pub auth_ref: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticationStatus {
    pub kind: String,
    pub credential_present: Option<bool>,
}

impl AuthenticationStatus {
    pub fn label(&self) -> String {
        let credential = match (self.kind.as_str(), self.credential_present) {
            ("none", _) => crate::i18n::text("auth.none"),
            (_, Some(true)) => crate::i18n::text("auth.present"),
            (_, Some(false)) => crate::i18n::text("auth.absent"),
            (_, None) => crate::i18n::text("auth.unknown"),
        };
        format!("Method: {} · {credential} · not verified", self.kind)
    }
}

impl ConnectionRow {
    pub fn picker_row(&self) -> Row {
        Row {
            id: self.id.clone(),
            label: format!("{} ({})", self.name, self.implementation),
            hint: format!(
                "revision {} · {} · {}",
                self.revision, self.api, self.endpoint
            ),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRow {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileRow {
    pub name: String,
    pub revision: u64,
    #[serde(default)]
    pub connection: Option<String>,
    pub model: String,
    #[serde(default)]
    pub editable_fields: Vec<String>,
    #[serde(default)]
    pub invalid: Option<String>,
}

impl ProfileRow {
    pub fn picker_row(&self) -> Row {
        Row {
            id: self.name.clone(),
            label: format!("{} · {}", self.name, self.model),
            hint: format!(
                "rev {} · {}",
                self.revision,
                self.connection.as_deref().unwrap_or("")
            ),
            enabled: self.invalid.is_none(),
        }
    }
}

/// Form for creating/editing a connection. Auth ref is a worker
/// reference name only; no secret field exists in this form.
pub fn connection_form(existing: Option<&ConnectionRow>) -> Form {
    let (name, implementation, api, endpoint, auth_kind, auth_ref) = match existing {
        Some(c) => (
            c.name.clone(),
            c.implementation.clone(),
            c.api.clone(),
            c.endpoint.clone(),
            c.auth_kind.clone().unwrap_or_else(|| "none".to_string()),
            c.auth_ref.clone().unwrap_or_default(),
        ),
        None => (
            String::new(),
            "openai-compatible".to_string(),
            "chat".to_string(),
            String::new(),
            "none".to_string(),
            String::new(),
        ),
    };
    Form::new(vec![
        Field {
            id: "name".into(),
            label: "Name".into(),
            value: name,
            required: true,
            max_len: 64,
        },
        Field {
            id: "implementation".into(),
            label: "Implementation".into(),
            value: implementation,
            required: true,
            max_len: 32,
        },
        Field {
            id: "api".into(),
            label: "API".into(),
            value: api,
            required: true,
            max_len: 24,
        },
        Field {
            id: "endpoint".into(),
            label: "Endpoint".into(),
            value: endpoint,
            required: true,
            max_len: 2048,
        },
        Field {
            id: "auth_kind".into(),
            label: "Auth source".into(),
            value: auth_kind,
            required: true,
            max_len: 16,
        },
        Field {
            id: "auth_ref".into(),
            label: "Auth ref (worker-approved)".into(),
            value: auth_ref,
            required: false,
            max_len: 128,
        },
    ])
}

/// Form for Configure model. Fields are typed; numeric parsing
/// happens in `ProfileDraft::from_form`, which names the first
/// invalid field instead of coercing.
pub fn profile_form(existing: Option<&ProfileRow>) -> Form {
    let (name, connection, model) = match existing {
        Some(p) => (
            p.name.clone(),
            p.connection.clone().unwrap_or_default(),
            p.model.clone(),
        ),
        None => (String::new(), String::new(), String::new()),
    };
    Form::new(vec![
        Field {
            id: "name".into(),
            label: "Profile name".into(),
            value: name,
            required: true,
            max_len: 64,
        },
        Field {
            id: "connection".into(),
            label: "Connection".into(),
            value: connection,
            required: true,
            max_len: 64,
        },
        Field {
            id: "model".into(),
            label: "Model".into(),
            value: model,
            required: true,
            max_len: 256,
        },
        Field {
            id: "temperature".into(),
            label: "Temperature".into(),
            value: String::new(),
            required: false,
            max_len: 16,
        },
        Field {
            id: "top_p".into(),
            label: "Top-p".into(),
            value: String::new(),
            required: false,
            max_len: 16,
        },
        Field {
            id: "max_output".into(),
            label: "Max output".into(),
            value: String::new(),
            required: false,
            max_len: 16,
        },
        Field {
            id: "context_limit".into(),
            label: "Context limit".into(),
            value: String::new(),
            required: false,
            max_len: 16,
        },
        Field {
            id: "thinking_effort".into(),
            label: "Thinking effort".into(),
            value: "off".into(),
            required: false,
            max_len: 16,
        },
        Field {
            id: "streaming".into(),
            label: "Streaming".into(),
            value: "true".into(),
            required: false,
            max_len: 5,
        },
    ])
}

/// A validated, revision-bound profile draft ready to submit.
#[derive(Debug, Clone, PartialEq)]
pub struct ProfileDraft {
    pub base_revision: u64,
    pub name: String,
    pub connection: String,
    pub model: String,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_output: Option<u64>,
    pub context_limit: Option<u64>,
    pub thinking_effort: Option<String>,
    pub streaming: Option<bool>,
}

impl ProfileDraft {
    /// Parse the form. Returns the first invalid field id and a
    /// human message; the form keeps its values on refusal.
    pub fn from_form(form: &Form, base_revision: u64) -> Result<Self, (String, String)> {
        let get = |id: &str| {
            form.fields
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.value.trim().to_string())
                .unwrap_or_default()
        };
        let name = get("name");
        if name.is_empty() {
            return Err(("name".into(), crate::i18n::text("valid.profile").into()));
        }
        let connection = get("connection");
        if connection.is_empty() {
            return Err((
                "connection".into(),
                crate::i18n::text("valid.connection").into(),
            ));
        }
        let model = get("model");
        if model.is_empty() {
            return Err(("model".into(), crate::i18n::text("valid.model").into()));
        }
        let num = |id: &str,
                   label: &str,
                   range: std::ops::RangeInclusive<f64>|
         -> Result<Option<f64>, (String, String)> {
            let raw = get(id);
            if raw.is_empty() {
                return Ok(None);
            }
            let v: f64 = raw.parse().map_err(|_| {
                (
                    id.to_string(),
                    crate::i18n::render("valid.number", &[label]),
                )
            })?;
            if !v.is_finite() || !range.contains(&v) {
                return Err((id.to_string(), crate::i18n::render("valid.range", &[label])));
            }
            Ok(Some(v))
        };
        let temperature = num("temperature", "temperature", 0.0..=2.0)?;
        let top_p = num("top_p", "top-p", 0.0..=1.0)?;
        let uint = |id: &str, label: &str| -> Result<Option<u64>, (String, String)> {
            let raw = get(id);
            if raw.is_empty() {
                return Ok(None);
            }
            let v: u64 = raw
                .parse()
                .map_err(|_| (id.to_string(), crate::i18n::render("valid.int", &[label])))?;
            if v == 0 {
                return Err((
                    id.to_string(),
                    crate::i18n::render("valid.positive", &[label]),
                ));
            }
            Ok(Some(v))
        };
        let max_output = uint("max_output", "max output")?;
        let context_limit = uint("context_limit", "context limit")?;
        let effort = get("thinking_effort");
        let thinking_effort = if effort.is_empty() {
            None
        } else if matches!(effort.as_str(), "off" | "low" | "medium" | "high") {
            Some(effort)
        } else {
            return Err((
                "thinking_effort".into(),
                crate::i18n::text("valid.thinking").into(),
            ));
        };
        let streaming_raw = get("streaming");
        let streaming = if streaming_raw.is_empty() {
            None
        } else if streaming_raw == "true" {
            Some(true)
        } else if streaming_raw == "false" {
            Some(false)
        } else {
            return Err(("streaming".into(), crate::i18n::text("valid.stream").into()));
        };
        Ok(Self {
            base_revision,
            name,
            connection,
            model,
            temperature,
            top_p,
            max_output,
            context_limit,
            thinking_effort,
            streaming,
        })
    }

    pub fn to_patch(&self) -> serde_json::Value {
        let mut patch = serde_json::Map::new();
        patch.insert("name".into(), serde_json::Value::String(self.name.clone()));
        patch.insert(
            "connection".into(),
            serde_json::Value::String(self.connection.clone()),
        );
        patch.insert(
            "model".into(),
            serde_json::Value::String(self.model.clone()),
        );
        if let Some(v) = self.temperature {
            patch.insert("temperature".into(), serde_json::json!(v));
        }
        if let Some(v) = self.top_p {
            patch.insert("top_p".into(), serde_json::json!(v));
        }
        if let Some(v) = self.max_output {
            patch.insert("max_output".into(), serde_json::Value::from(v));
        }
        if let Some(v) = self.context_limit {
            patch.insert("context_limit".into(), serde_json::Value::from(v));
        }
        if let Some(v) = &self.thinking_effort {
            patch.insert(
                "thinking_effort".into(),
                serde_json::Value::String(v.clone()),
            );
        }
        if let Some(v) = self.streaming {
            patch.insert("streaming".into(), serde_json::Value::Bool(v));
        }
        serde_json::Value::Object(patch)
    }
}

/// A connection draft from the connection form.
#[derive(Debug, Clone, PartialEq)]
pub struct ConnectionDraft {
    pub id: Option<String>,
    pub revision: Option<u64>,
    pub name: String,
    pub implementation: String,
    pub api: String,
    pub endpoint: String,
    pub auth_kind: String,
    pub auth_ref: Option<String>,
}

impl ConnectionDraft {
    pub fn from_form(
        form: &Form,
        existing: Option<&ConnectionRow>,
    ) -> Result<Self, (String, String)> {
        let get = |id: &str| {
            form.fields
                .iter()
                .find(|f| f.id == id)
                .map(|f| f.value.trim().to_string())
                .unwrap_or_default()
        };
        let name = get("name");
        if name.is_empty() {
            return Err(("name".into(), crate::i18n::text("valid.name").into()));
        }
        let endpoint = get("endpoint");
        if endpoint.is_empty() {
            return Err((
                "endpoint".into(),
                crate::i18n::text("valid.endpoint").into(),
            ));
        }
        let auth_kind = get("auth_kind");
        if !matches!(
            auth_kind.as_str(),
            "none" | "named-key" | "local-oauth" | "keychain"
        ) {
            return Err(("auth_kind".into(), crate::i18n::text("valid.source").into()));
        }
        let auth_ref_raw = get("auth_ref");
        let auth_ref = if auth_ref_raw.is_empty() {
            None
        } else {
            Some(auth_ref_raw)
        };
        if matches!(auth_kind.as_str(), "named-key" | "keychain") && auth_ref.is_none() {
            return Err(("auth_ref".into(), crate::i18n::text("valid.ref").into()));
        }
        if matches!(auth_kind.as_str(), "none" | "local-oauth") && auth_ref.is_some() {
            return Err(("auth_ref".into(), crate::i18n::text("valid.blank").into()));
        }
        Ok(Self {
            id: existing.map(|c| c.id.clone()),
            revision: existing.map(|c| c.revision),
            name,
            implementation: get("implementation"),
            api: get("api"),
            endpoint,
            auth_kind,
            auth_ref,
        })
    }

    pub fn to_data(&self) -> serde_json::Value {
        let mut data = serde_json::Map::new();
        if let Some(id) = &self.id {
            data.insert("id".into(), serde_json::Value::String(id.clone()));
        }
        if let Some(rev) = self.revision {
            data.insert("revision".into(), serde_json::Value::from(rev));
        }
        data.insert("name".into(), serde_json::Value::String(self.name.clone()));
        data.insert(
            "implementation".into(),
            serde_json::Value::String(self.implementation.clone()),
        );
        data.insert("api".into(), serde_json::Value::String(self.api.clone()));
        data.insert(
            "endpoint".into(),
            serde_json::Value::String(self.endpoint.clone()),
        );
        let mut auth = serde_json::Map::new();
        auth.insert(
            "kind".into(),
            serde_json::Value::String(self.auth_kind.clone()),
        );
        if let Some(r) = &self.auth_ref {
            auth.insert("ref".into(), serde_json::Value::String(r.clone()));
        }
        data.insert("auth_source".into(), serde_json::Value::Object(auth));
        serde_json::Value::Object(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_draft_rejects_bad_numbers_by_field() {
        let mut form = profile_form(None);
        form.fields
            .iter_mut()
            .find(|f| f.id == "name")
            .unwrap()
            .value = "p".into();
        form.fields
            .iter_mut()
            .find(|f| f.id == "connection")
            .unwrap()
            .value = "c".into();
        form.fields
            .iter_mut()
            .find(|f| f.id == "model")
            .unwrap()
            .value = "m".into();
        form.fields
            .iter_mut()
            .find(|f| f.id == "temperature")
            .unwrap()
            .value = "-1".into();
        let (field, _) = ProfileDraft::from_form(&form, 0).unwrap_err();
        assert_eq!(field, "temperature");
    }

    #[test]
    fn connection_draft_never_accepts_secret_field() {
        let form = connection_form(None);
        assert!(form
            .fields
            .iter()
            .all(|f| f.id != "secret" && f.id != "api_key"));
        assert!(form.fields.iter().any(|f| f.id == "auth_ref"));
    }
}
