//! Providers, models, authentication and saved profiles.
use super::*;

fn data_obj(
    req: &Request,
) -> Result<serde_json::Map<String, serde_json::Value>, Box<(UiReply, i32)>> {
    match req.data.as_ref().and_then(serde_json::Value::as_object) {
        Some(m) => Ok(m.clone()),
        None => Err(Box::new(err(
            req.id.clone(),
            "missing_data",
            "operation requires a data object".into(),
            false,
            2,
        ))),
    }
}

fn field<'a>(
    m: &'a serde_json::Map<String, serde_json::Value>,
    key: &str,
) -> Option<&'a serde_json::Value> {
    m.get(key)
}

fn parse_connection(
    m: &serde_json::Map<String, serde_json::Value>,
) -> Result<crate::connections::Connection, String> {
    let name = field(m, "name")
        .and_then(serde_json::Value::as_str)
        .ok_or("name is required")?
        .to_string();
    let implementation = field(m, "implementation")
        .and_then(serde_json::Value::as_str)
        .and_then(crate::connections::Implementation::parse)
        .ok_or("implementation must be a known provider spelling")?;
    let api = field(m, "api")
        .and_then(serde_json::Value::as_str)
        .and_then(crate::connections::ApiKind::parse)
        .ok_or("api must be chat, responses, or anthropic-messages")?;
    let endpoint = field(m, "endpoint")
        .and_then(serde_json::Value::as_str)
        .ok_or("endpoint is required")?
        .to_string();
    let auth = field(m, "auth_source")
        .and_then(serde_json::Value::as_object)
        .ok_or("auth_source object is required")?;
    let kind = auth
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or("auth_source.kind is required")?
        .to_string();
    let ref_ = match auth.get("ref") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(_) => return Err("auth_source.ref must be a string".into()),
    };
    let id = match field(m, "id") {
        Some(serde_json::Value::String(s)) if !s.is_empty() => s.clone(),
        _ => {
            let mut id = String::new();
            for c in name.chars() {
                if c.is_ascii_alphanumeric() {
                    id.push(c.to_ascii_lowercase());
                } else if c == '_' || c == '-' || c.is_whitespace() {
                    id.push('-');
                }
            }
            while id.ends_with('-') {
                id.pop();
            }
            if id.is_empty() {
                return Err("connection name yields no valid id".into());
            }
            id
        }
    };
    Ok(crate::connections::Connection {
        id,
        name,
        implementation,
        api,
        endpoint,
        auth_source: crate::connections::AuthSource { kind, ref_ },
        revision: 0,
    })
}

pub(super) fn providers_list(req: Request) -> (UiReply, i32) {
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::connections::list_connections(&root) {
        Ok(items) => ok(req.id, serde_json::json!({"items": items})),
        Err(e) => err(req.id, "providers", e.to_string(), false, 2),
    }
}

pub(super) fn providers_get(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "providers.get requires data".into(),
            false,
            2,
        );
    };
    let Some(id) = field(&m, "id").and_then(serde_json::Value::as_str) else {
        return err(
            req.id,
            "missing_data",
            "providers.get requires data.id".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::connections::get_connection(&root, id) {
        Ok(Some(c)) => ok(req.id, serde_json::to_value(c).unwrap_or_default()),
        Ok(None) => err(
            req.id,
            "connection_not_found",
            format!("no connection {id}"),
            false,
            2,
        ),
        Err(e) => err(req.id, "providers", e.to_string(), false, 2),
    }
}

pub(super) fn providers_validate(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "providers.validate requires data".into(),
            false,
            2,
        );
    };
    let Ok(conn) = parse_connection(&m) else {
        return err(
            req.id,
            "invalid_connection",
            "connection shape is invalid".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    let Ok(existing) = crate::connections::list_connections(&root) else {
        return err(
            req.id,
            "providers",
            "connections store unavailable".into(),
            false,
            2,
        );
    };
    let replacing = existing.iter().any(|c| c.id == conn.id);
    match crate::connections::validate_connection(&conn, &existing, replacing) {
        Ok(()) => ok(
            req.id,
            serde_json::json!({"valid": true, "listing_supported": crate::connections::listing_supported(conn.implementation, conn.api)}),
        ),
        Err(message) => err(req.id, "invalid_connection", message, false, 2),
    }
}

pub(super) fn providers_save(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "providers.save requires data".into(),
            false,
            2,
        );
    };
    let Ok(conn) = parse_connection(&m) else {
        return err(
            req.id,
            "invalid_connection",
            "connection shape is invalid".into(),
            false,
            2,
        );
    };
    let expected = field(&m, "revision").and_then(serde_json::Value::as_u64);
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::connections::save_connection(&root, conn, expected) {
        Ok(saved) => ok(req.id, serde_json::to_value(saved).unwrap_or_default()),
        Err(crate::connections::ConnError::StaleRevision { current }) => err(
            req.id,
            "stale_revision",
            format!("stale revision; current revision is {current}"),
            false,
            2,
        ),
        Err(crate::connections::ConnError::Invalid(message)) => {
            err(req.id, "invalid_connection", message, false, 2)
        }
        Err(e) => err(req.id, "providers", e.to_string(), false, 2),
    }
}

pub(super) fn models_list(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "models.list requires data".into(),
            false,
            2,
        );
    };
    let Some(id) = field(&m, "id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return err(
            req.id,
            "missing_data",
            "models.list requires data.id".into(),
            false,
            2,
        );
    };
    let Some(revision) = field(&m, "revision").and_then(serde_json::Value::as_u64) else {
        return err(
            req.id,
            "missing_revision",
            "models.list requires data.revision".into(),
            false,
            2,
        );
    };
    let limit = match field(&m, "limit").and_then(serde_json::Value::as_u64) {
        Some(0) | Some(201..) => {
            return err(
                req.id.clone(),
                "invalid_limit",
                "limit must be 1..=200".into(),
                false,
                2,
            );
        }
        Some(v) => v as usize,
        None => 50,
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::models_list::list_models(&root, &id, revision, limit) {
        Ok((items, auth_revision)) => ok(
            req.id,
            serde_json::json!({
                "target": id,
                "auth_revision": auth_revision,
                "origin": "discovered",
                "items": items.into_iter().map(|i| serde_json::json!({"id": i.id, "name": i.name})).collect::<Vec<_>>(),
                "next": serde_json::Value::Null,
            }),
        ),
        Err(e) => err(req.id, e.code(), e.to_string(), false, 2),
    }
}

struct AuthTarget {
    root: std::path::PathBuf,
    connection: crate::connections::Connection,
}

fn auth_target(req: &Request) -> Result<AuthTarget, Box<(UiReply, i32)>> {
    let data = data_obj(req)?;
    let fail = |code, message| Box::new(err(req.id.clone(), code, message, false, 2));
    let id = field(&data, "id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| fail("missing_data", "authentication requires data.id".into()))?;
    let revision = field(&data, "revision")
        .map(|value| {
            value.as_u64().ok_or_else(|| {
                fail(
                    "invalid_revision",
                    "revision must be an unsigned integer".into(),
                )
            })
        })
        .transpose()?;
    let root = config_root(req)?;
    let connection = crate::connections::get_connection(&root, id)
        .map_err(|e| fail("providers", e.to_string()))?
        .ok_or_else(|| fail("connection_not_found", format!("no connection {id}")))?;
    if revision.is_some_and(|value| value != connection.revision) {
        return Err(fail(
            "stale_revision",
            format!(
                "stale revision; current revision is {}",
                connection.revision
            ),
        ));
    }
    Ok(AuthTarget { root, connection })
}

fn codex_status(name: &str, revision: Option<u64>, local: bool) -> &'static str {
    let Ok(root) = crate::config::ConfigHomeRoot::discover() else {
        return "unavailable";
    };
    let policy = if name.is_empty() {
        None
    } else {
        let Ok(profile) =
            crate::ui_turn::resolve_without_credentials(root.as_path(), name, revision, None)
        else {
            return "unavailable";
        };
        profile.auth
    };
    crate::model_api::codex_status::inspect(&root, policy.as_ref(), local)
}

pub(super) fn auth_status(req: Request) -> (UiReply, i32) {
    if req.data.is_none() {
        if let Some(name) = req.profile.as_deref() {
            let status = codex_status(name, req.profile_revision, req.localoauth);
            let store = if req.localoauth { "local" } else { "system" };
            return ok(req.id, serde_json::json!({"status":status,"store":store}));
        }
    }
    let target = match auth_target(&req) {
        Ok(target) => target,
        Err(reply) => return *reply,
    };
    let conn = target.connection;
    let present = match conn.auth_source.kind() {
        Some(crate::connections::AuthKind::LocalOauth) => {
            match crate::model_api::local_oauth::local_presence(&target.root) {
                Ok(present) => present,
                Err(message) => return err(req.id, "auth_store", message, false, 2),
            }
        }
        _ => match crate::connections::auth_presence(&conn.auth_source) {
            Some(present) => present,
            None => {
                return err(
                    req.id,
                    "unsupported_auth",
                    "unknown authentication method".into(),
                    false,
                    2,
                )
            }
        },
    };
    ok(
        req.id,
        serde_json::json!({
            "id": conn.id, "kind": conn.auth_source.kind, "ref": conn.auth_source.ref_,
            "present": present, "verified": false, "revision": conn.revision,
        }),
    )
}

pub(super) fn auth_login(req: Request) -> (UiReply, i32) {
    let target = match auth_target(&req) {
        Ok(target) => target,
        Err(reply) => return *reply,
    };
    if target.connection.auth_source.kind() != Some(crate::connections::AuthKind::LocalOauth) {
        return err(
            req.id,
            "unsupported_auth",
            "auth.login is only supported for local-oauth connections".into(),
            false,
            2,
        );
    }
    err(
        req.id,
        "auth_login_required",
        "run the worker with --localoauth --oauth-login to sign in".into(),
        false,
        2,
    )
}

pub(super) fn auth_logout(req: Request) -> (UiReply, i32) {
    if req
        .data
        .as_ref()
        .and_then(|m| m.get("confirm"))
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        return err(
            req.id,
            "confirmation_required",
            "auth.logout requires confirm:true".into(),
            false,
            2,
        );
    }
    let target = match auth_target(&req) {
        Ok(target) => target,
        Err(reply) => return *reply,
    };
    if target.connection.auth_source.kind() != Some(crate::connections::AuthKind::LocalOauth) {
        return err(
            req.id,
            "unsupported_auth",
            "auth.logout is only supported for local-oauth connections".into(),
            false,
            2,
        );
    }
    match crate::model_api::local_oauth::logout(&target.root) {
        Ok(removed) => ok(
            req.id,
            serde_json::json!({
                "id": target.connection.id,
                "local_state_removed": removed,
                "local_scope": "worker-local OAuth token file",
                "external_revoked": false,
            }),
        ),
        Err(message) => err(req.id, "auth_store", message, false, 2),
    }
}

fn parse_patch(
    m: &serde_json::Map<String, serde_json::Value>,
) -> Result<crate::profiles_ui::ProfilePatch, String> {
    let allowed = [
        "name",
        "connection",
        "model",
        "temperature",
        "top_p",
        "max_output",
        "context_limit",
        "thinking_effort",
        "streaming",
    ];
    if let Some(key) = m.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!("unsupported profile setting {key}"));
    }
    let string = |key: &str| -> Result<Option<String>, String> {
        match field(m, key) {
            None => Ok(None),
            Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
            Some(_) => Err(format!("{key} must be a string")),
        }
    };
    let number = |key: &str| -> Result<Option<f64>, String> {
        match field(m, key) {
            None => Ok(None),
            Some(value) => value
                .as_f64()
                .map(Some)
                .ok_or_else(|| format!("{key} must be a number")),
        }
    };
    let positive = |key: &str| -> Result<Option<u64>, String> {
        match field(m, key) {
            None => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| format!("{key} must be a positive integer")),
        }
    };
    let streaming = match field(m, "streaming") {
        None => None,
        Some(serde_json::Value::Bool(value)) => Some(*value),
        Some(_) => return Err("streaming must be a boolean".into()),
    };
    Ok(crate::profiles_ui::ProfilePatch {
        name: string("name")?,
        connection: string("connection")?,
        model: string("model")?,
        temperature: number("temperature")?,
        top_p: number("top_p")?,
        max_output: positive("max_output")?,
        context_limit: positive("context_limit")?,
        thinking_effort: string("thinking_effort")?,
        streaming,
    })
}

pub(super) fn profiles_list(req: Request) -> (UiReply, i32) {
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::profiles_ui::list_summaries(&root) {
        Ok(items) => ok(req.id, serde_json::json!({"items": items})),
        Err(e) => err(req.id, "profiles", e.to_string(), false, 2),
    }
}

pub(super) fn profiles_get(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "profiles.get requires data".into(),
            false,
            2,
        );
    };
    let Some(name) = field(&m, "name")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
    else {
        return err(
            req.id,
            "missing_data",
            "profiles.get requires data.name".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::profiles_ui::get_summary(&root, &name) {
        Ok(summary) => ok(req.id, serde_json::to_value(summary).unwrap_or_default()),
        Err(crate::profiles_ui::ProfileError::NotFound(_)) => err(
            req.id,
            "profile_not_found",
            format!("profile {name} not found"),
            false,
            2,
        ),
        Err(e) => err(req.id, "profiles", e.to_string(), false, 2),
    }
}

pub(super) fn profiles_validate(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "profiles.validate requires data".into(),
            false,
            2,
        );
    };
    let Some(patch_m) = field(&m, "patch").and_then(serde_json::Value::as_object) else {
        return err(
            req.id,
            "missing_data",
            "profiles.validate requires data.patch".into(),
            false,
            2,
        );
    };
    let Ok(patch) = parse_patch(patch_m) else {
        return err(
            req.id,
            "invalid_patch",
            "patch shape is invalid".into(),
            false,
            2,
        );
    };
    let Some(base) = field(&m, "base_revision").and_then(serde_json::Value::as_u64) else {
        return err(
            req.id,
            "missing_revision",
            "profile operation requires an unsigned data.base_revision".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::profiles_ui::validate_patch(&root, base, &patch) {
        Ok(summary) => ok(req.id, serde_json::to_value(summary).unwrap_or_default()),
        Err(crate::profiles_ui::ProfileError::StaleRevision { current }) => err(
            req.id,
            "stale_revision",
            format!("stale revision; current revision is {current}"),
            false,
            2,
        ),
        Err(crate::profiles_ui::ProfileError::Invalid(message)) => {
            err(req.id, "invalid_patch", message, false, 2)
        }
        Err(e) => err(req.id, "profiles", e.to_string(), false, 2),
    }
}

pub(super) fn profiles_save(req: Request) -> (UiReply, i32) {
    let Ok(m) = data_obj(&req) else {
        return err(
            req.id,
            "missing_data",
            "profiles.save requires data".into(),
            false,
            2,
        );
    };
    let Some(patch_m) = field(&m, "patch").and_then(serde_json::Value::as_object) else {
        return err(
            req.id,
            "missing_data",
            "profiles.save requires data.patch".into(),
            false,
            2,
        );
    };
    let Ok(patch) = parse_patch(patch_m) else {
        return err(
            req.id,
            "invalid_patch",
            "patch shape is invalid".into(),
            false,
            2,
        );
    };
    let Some(base) = field(&m, "base_revision").and_then(serde_json::Value::as_u64) else {
        return err(
            req.id,
            "missing_revision",
            "profile operation requires an unsigned data.base_revision".into(),
            false,
            2,
        );
    };
    let Ok(root) = config_root(&req) else {
        return err(
            req.id,
            "config",
            "configuration root unavailable".into(),
            false,
            2,
        );
    };
    match crate::profiles_ui::save_profile(&root, base, &patch) {
        Ok(summary) => ok(req.id, serde_json::to_value(summary).unwrap_or_default()),
        Err(crate::profiles_ui::ProfileError::StaleRevision { current }) => err(
            req.id,
            "stale_revision",
            format!("stale revision; current revision is {current}"),
            false,
            2,
        ),
        Err(crate::profiles_ui::ProfileError::Invalid(message)) => {
            err(req.id, "invalid_patch", message, false, 2)
        }
        Err(e) => err(req.id, "profiles", e.to_string(), false, 2),
    }
}
