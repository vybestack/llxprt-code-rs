//! Profile summaries, validation, and revision-bound saves for the
//! `ui` protocol (#453).
//!
//! A profile is an ordinary `<config>/profiles/<name>.json` document
//! (the headless workflow is unchanged) plus an
//! `ephemeralSettings.llxprt-connection` binding to a saved
//! connection. `validate` returns a safe projection; `save` writes
//! the document atomically under the connections lock discipline and
//! returns the next revision (the profile file's `llxprt-revision`
//! field). `turn.run` re-checks `profile_revision` against the file
//! before dispatch, so a stale snapshot never sends.

use crate::connections::{self, ConnError, Connection};
use fs2::FileExt;
use serde::Serialize;
use std::io::Read as _;
use std::path::{Path, PathBuf};

pub const EDITABLE_FIELDS: &[&str] = &[
    "model",
    "temperature",
    "top_p",
    "max_output",
    "context_limit",
    "thinking_effort",
    "streaming",
];

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProfileSummary {
    pub name: String,
    pub revision: u64,
    pub connection: Option<String>,
    pub model: String,
    pub editable_fields: Vec<&'static str>,
    pub constraints: serde_json::Value,
    pub invalid: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ProfilePatch {
    pub name: Option<String>,
    pub connection: Option<String>,
    pub model: Option<String>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub max_output: Option<u64>,
    pub context_limit: Option<u64>,
    pub thinking_effort: Option<String>,
    pub streaming: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileError {
    StaleRevision { current: u64 },
    Invalid(String),
    Io(String),
    NotFound(String),
    Conn(ConnError),
}

impl std::fmt::Display for ProfileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleRevision { current } => {
                write!(f, "stale revision; current revision is {current}")
            }
            Self::Invalid(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "profiles io: {m}"),
            Self::NotFound(n) => write!(f, "profile {n} not found"),
            Self::Conn(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for ProfileError {}

fn profiles_dir(root: &Path) -> PathBuf {
    root.join("profiles")
}

fn profile_path(root: &Path, name: &str) -> Result<PathBuf, ProfileError> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ProfileError::Invalid(
            "profile name must match [A-Za-z0-9_-]{1,64}".into(),
        ));
    }
    Ok(profiles_dir(root).join(format!("{name}.json")))
}

/// Read a profile document for turn resolution, keeping the private
/// storage guard in one place.
pub fn read_profile_doc(
    root: &Path,
    name: &str,
) -> Result<Option<serde_json::Value>, ProfileError> {
    read_doc(root, name)
}

/// The `llxprt-revision` value recorded in a profile document.
pub fn doc_revision(doc: &serde_json::Value) -> u64 {
    revision_of(doc)
}

/// The saved `llxprt-connection` binding recorded in a profile document.
pub fn doc_connection(doc: &serde_json::Value) -> Option<String> {
    connection_of(doc)
}

fn read_doc(root: &Path, name: &str) -> Result<Option<serde_json::Value>, ProfileError> {
    let path = profile_path(root, name)?;
    use std::os::unix::fs::OpenOptionsExt;
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(ProfileError::Io(e.to_string())),
    };
    let mut bytes = Vec::new();
    file.take(crate::profile::MAX_PROFILE_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ProfileError::Io(e.to_string()))?;
    if bytes.len() > crate::profile::MAX_PROFILE_FILE_BYTES {
        return Err(ProfileError::Invalid("profile exceeds byte cap".into()));
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| ProfileError::Invalid(format!("invalid profile JSON: {e}")))
}

fn revision_of(doc: &serde_json::Value) -> u64 {
    doc.get("llxprt-revision")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0)
}

fn is_worker_managed(doc: &serde_json::Value) -> bool {
    revision_of(doc) > 0
        && connection_of(doc).is_some()
        && doc
            .get("provider")
            .and_then(serde_json::Value::as_str)
            .is_some()
}

fn connection_of(doc: &serde_json::Value) -> Option<String> {
    doc.get("ephemeralSettings")?
        .get("llxprt-connection")?
        .as_str()
        .map(str::to_string)
}

pub fn summary_from_doc(name: &str, doc: &serde_json::Value) -> ProfileSummary {
    let invalid = crate::profile::parse_profile_value(doc, name)
        .err()
        .map(|e| e.chars().take(200).collect());
    ProfileSummary {
        name: name.to_string(),
        revision: revision_of(doc),
        connection: connection_of(doc),
        model: doc
            .get("model")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string(),
        editable_fields: EDITABLE_FIELDS.to_vec(),
        constraints: serde_json::json!({
            "temperature_range": [0, 2],
            "top_p_range": [0, 1],
            "thinking_efforts": ["off", "low", "medium", "high"],
            "max_output_positive": true,
            "context_limit_positive": true,
        }),
        invalid,
    }
}

/// List safe summaries for every profile file. Invalid entries are
/// reported individually, never hidden.
pub fn list_summaries(root: &Path) -> Result<Vec<ProfileSummary>, ProfileError> {
    let dir = profiles_dir(root);
    let mut names: Vec<String> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(stem) = name.strip_suffix(".json") {
                names.push(stem.to_string());
            }
        }
    }
    names.sort();
    let mut out = Vec::new();
    for name in names {
        if let Ok(Some(doc)) = read_doc(root, &name) {
            out.push(summary_from_doc(&name, &doc));
        }
    }
    Ok(out)
}

pub fn get_summary(root: &Path, name: &str) -> Result<ProfileSummary, ProfileError> {
    match read_doc(root, name)? {
        Some(doc) => Ok(summary_from_doc(name, &doc)),
        None => Err(ProfileError::NotFound(name.to_string())),
    }
}

fn check_ranges(patch: &ProfilePatch) -> Result<(), ProfileError> {
    if let Some(t) = patch.temperature {
        if !t.is_finite() || !(0.0..=2.0).contains(&t) {
            return Err(ProfileError::Invalid(
                "temperature must be a finite number from 0 to 2".into(),
            ));
        }
    }
    if let Some(p) = patch.top_p {
        if !p.is_finite() || !(0.0..=1.0).contains(&p) {
            return Err(ProfileError::Invalid(
                "top_p must be a finite number from 0 to 1".into(),
            ));
        }
    }
    if let Some(v) = patch.max_output {
        if v == 0 {
            return Err(ProfileError::Invalid("max_output must be positive".into()));
        }
    }
    if let Some(v) = patch.context_limit {
        if v == 0 {
            return Err(ProfileError::Invalid(
                "context_limit must be positive".into(),
            ));
        }
    }
    if let Some(e) = &patch.thinking_effort {
        if !matches!(e.as_str(), "off" | "low" | "medium" | "high") {
            return Err(ProfileError::Invalid(
                "thinking_effort must be off, low, medium, or high".into(),
            ));
        }
    }
    Ok(())
}

fn check_patch(patch: &ProfilePatch, root: &Path) -> Result<Connection, ProfileError> {
    let Some(name) = &patch.name else {
        return Err(ProfileError::Invalid("patch requires name".into()));
    };
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return Err(ProfileError::Invalid(
            "patch name must match [A-Za-z0-9_-]{1,64}".into(),
        ));
    }
    let Some(conn_id) = &patch.connection else {
        return Err(ProfileError::Invalid("patch requires connection".into()));
    };
    let Some(model) = &patch.model else {
        return Err(ProfileError::Invalid("patch requires model".into()));
    };
    if model.is_empty()
        || model.chars().count() > connections::MAX_MODEL_CHARS
        || model.chars().any(char::is_control)
    {
        return Err(ProfileError::Invalid("patch model is invalid".into()));
    }
    check_ranges(patch)?;
    let conn = connections::get_connection(root, conn_id)
        .map_err(ProfileError::Conn)?
        .ok_or_else(|| ProfileError::Invalid(format!("unknown connection {conn_id}")))?;
    if conn.implementation == connections::Implementation::Codex {
        if patch.context_limit.is_none() {
            return Err(ProfileError::Invalid(
                "codex profiles require a positive context_limit".into(),
            ));
        }
        if patch.streaming.is_some() {
            return Err(ProfileError::Invalid(
                "codex streaming is fixed by the implementation".into(),
            ));
        }
    }
    Ok(conn)
}

/// Validate a patch against the base revision. On success returns a
/// safe projection of the would-be profile (no endpoint, no secrets).
pub fn validate_patch(
    root: &Path,
    base_revision: u64,
    patch: &ProfilePatch,
) -> Result<ProfileSummary, ProfileError> {
    let conn = check_patch(patch, root)?;
    if let Some(name) = &patch.name {
        if let Some(doc) = read_doc(root, name)? {
            let current = revision_of(&doc);
            if !is_worker_managed(&doc) || current != base_revision {
                return Err(ProfileError::StaleRevision { current });
            }
        } else if base_revision != 0 {
            return Err(ProfileError::StaleRevision { current: 0 });
        }
    }
    Ok(ProfileSummary {
        name: patch.name.clone().unwrap_or_default(),
        revision: base_revision,
        connection: Some(conn.id.clone()),
        model: patch.model.clone().unwrap_or_default(),
        editable_fields: EDITABLE_FIELDS.to_vec(),
        constraints: serde_json::json!({
            "temperature_range": [0, 2],
            "top_p_range": [0, 1],
            "thinking_efforts": ["off", "low", "medium", "high"],
            "max_output_positive": true,
            "context_limit_positive": true,
        }),
        invalid: None,
    })
}

fn doc_from_patch(conn: &Connection, patch: &ProfilePatch, revision: u64) -> serde_json::Value {
    let mut ephemeral = serde_json::Map::new();
    ephemeral.insert(
        "base-url".into(),
        serde_json::Value::String(conn.endpoint.clone()),
    );
    ephemeral.insert(
        "llxprt-connection".into(),
        serde_json::Value::String(conn.id.clone()),
    );
    if let Some(mode) = conn.api.api_mode() {
        ephemeral.insert(
            "apiMode".into(),
            serde_json::Value::String(mode.to_string()),
        );
    }
    if let Some(v) = patch.context_limit {
        ephemeral.insert("context-limit".into(), serde_json::Value::from(v));
    }
    if let Some(v) = patch.max_output {
        ephemeral.insert("maxOutput".into(), serde_json::Value::from(v));
    }
    if let Some(e) = &patch.thinking_effort {
        if conn.api == connections::ApiKind::Responses {
            ephemeral.insert(
                "reasoning.effort".into(),
                serde_json::Value::String(e.clone()),
            );
        }
    }
    if let Some(s) = patch.streaming {
        ephemeral.insert(
            "streaming".into(),
            serde_json::Value::String(if s {
                "enabled".into()
            } else {
                "disabled".into()
            }),
        );
    }
    // Auth: only a worker-approved named-key ref becomes the
    // `auth-key-name` selector; `none` writes no credential field.
    // Local-oauth/keychain are resolved by the worker at turn time.
    if conn.auth_source.kind == "named-key" {
        if let Some(r) = &conn.auth_source.ref_ {
            ephemeral.insert("auth-key-name".into(), serde_json::Value::String(r.clone()));
        }
    }
    let mut params = serde_json::Map::new();
    if let Some(v) = patch.temperature {
        params.insert("temperature".into(), serde_json::json!(v));
    }
    if let Some(v) = patch.top_p {
        params.insert("top_p".into(), serde_json::json!(v));
    }
    let mut doc = serde_json::Map::new();
    doc.insert(
        "provider".into(),
        serde_json::Value::String(conn.implementation.as_str().to_string()),
    );
    doc.insert(
        "model".into(),
        serde_json::Value::String(patch.model.clone().unwrap_or_default()),
    );
    if !params.is_empty() {
        doc.insert("modelParams".into(), serde_json::Value::Object(params));
    }
    doc.insert(
        "ephemeralSettings".into(),
        serde_json::Value::Object(ephemeral),
    );
    doc.insert("llxprt-revision".into(), serde_json::Value::from(revision));
    serde_json::Value::Object(doc)
}

/// Save exclusively or replace against `base_revision`. The write is
/// atomic (sibling, sync, rename, dir sync) and owner-only; a
/// changed revision refuses before writing.
pub fn save_profile(
    root: &Path,
    base_revision: u64,
    patch: &ProfilePatch,
) -> Result<ProfileSummary, ProfileError> {
    check_patch(patch, root)?;
    let directory = profiles_dir(root);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if !metadata.is_dir() => {
            return Err(ProfileError::Io(
                "profiles path must be a directory, not a symlink or file".into(),
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            match std::fs::create_dir(&directory) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let metadata = std::fs::symlink_metadata(&directory)
                        .map_err(|e| ProfileError::Io(e.to_string()))?;
                    if !metadata.is_dir() {
                        return Err(ProfileError::Io(
                            "profiles path must be a directory, not a symlink or file".into(),
                        ));
                    }
                }
                Err(error) => return Err(ProfileError::Io(error.to_string())),
            }
        }
        Err(error) => return Err(ProfileError::Io(error.to_string())),
    }
    let lock_path = root.join("profiles.lock");
    use std::os::unix::fs::OpenOptionsExt;
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .mode(0o600)
        .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(lock_path)
        .map_err(|e| ProfileError::Io(e.to_string()))?;
    lock.lock_exclusive()
        .map_err(|e| ProfileError::Io(e.to_string()))?;
    save_profile_locked(root, base_revision, patch)
}

fn stage_profile(path: &Path, bytes: &[u8]) -> Result<(), ProfileError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| ProfileError::Io(e.to_string()))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|e| ProfileError::Io(e.to_string()))
}

fn save_profile_locked(
    root: &Path,
    base_revision: u64,
    patch: &ProfilePatch,
) -> Result<ProfileSummary, ProfileError> {
    let conn = check_patch(patch, root)?;
    let name = patch.name.clone().unwrap_or_default();
    let path = profile_path(root, &name)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(profiles_dir(root), std::fs::Permissions::from_mode(0o700))
        .map_err(|e| ProfileError::Io(e.to_string()))?;
    let current_doc = read_doc(root, &name)?;
    let current = match &current_doc {
        Some(doc) => {
            let revision = revision_of(doc);
            if !is_worker_managed(doc) {
                return Err(ProfileError::StaleRevision { current: revision });
            }
            revision
        }
        None => 0,
    };
    if current != base_revision {
        return Err(ProfileError::StaleRevision { current });
    }
    let next = current + 1;
    let doc = doc_from_patch(&conn, patch, next);
    let bytes = serde_json::to_vec(&doc).map_err(|e| ProfileError::Io(e.to_string()))?;
    if bytes.len() > crate::profile::MAX_PROFILE_FILE_BYTES {
        return Err(ProfileError::Invalid(
            "saved profile exceeds byte cap".into(),
        ));
    }
    let sibling = profiles_dir(root).join(format!(".{name}.{}.tmp", std::process::id()));
    stage_profile(&sibling, &bytes)?;
    if current_doc.is_none() {
        std::fs::hard_link(&sibling, &path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                ProfileError::StaleRevision { current: 0 }
            } else {
                ProfileError::Io(error.to_string())
            }
        })?;
        std::fs::remove_file(&sibling).map_err(|e| ProfileError::Io(e.to_string()))?;
    } else {
        std::fs::rename(&sibling, &path).map_err(|e| ProfileError::Io(e.to_string()))?;
    }
    if let Ok(dir) = std::fs::File::open(profiles_dir(root)) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::fsync(dir.as_raw_fd());
        }
    }
    Ok(ProfileSummary {
        name,
        revision: next,
        connection: Some(conn.id),
        model: patch.model.clone().unwrap_or_default(),
        editable_fields: EDITABLE_FIELDS.to_vec(),
        constraints: serde_json::json!({
            "temperature_range": [0, 2],
            "top_p_range": [0, 1],
            "thinking_efforts": ["off", "low", "medium", "high"],
            "max_output_positive": true,
            "context_limit_positive": true,
        }),
        invalid: None,
    })
}

/// Current revision of a named profile (0 when absent).
pub fn current_revision(root: &Path, name: &str) -> Result<u64, ProfileError> {
    Ok(match read_doc(root, name)? {
        Some(doc) => revision_of(&doc),
        None => 0,
    })
}
