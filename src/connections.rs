//! User-saved provider connections and profile editing for the `ui`
//! protocol (#452 providers, #453 profiles).
//!
//! A connection is a user-named destination: an implementation
//! spelling, an API, an endpoint, and an auth source. It is
//! independent of any model: discovery is opt-in and scoped to the
//! connection's approved endpoint. Auth sources are worker-approved
//! references only (none, a named key, local Codex OAuth, macOS
//! keychain); credential material never enters this module, the wire,
//! or diagnostics.
//!
//! Storage is `<config>/connections.json` and `<config>/profiles/`
//! written with the same private, locked, atomic-publish discipline
//! as `ui_prefs`. `profiles.save` writes an ordinary profile document
//! (the headless workflow is unchanged); the connection binding is
//! recorded in `ephemeralSettings.llxprt-connection`.

use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Write};
use std::path::{Path, PathBuf};

pub const CONNECTIONS_VERSION: u32 = 1;
pub const CONNECTIONS_CAP: usize = 65_536;
pub const MAX_ENDPOINT_BYTES: usize = 2048;
pub const MAX_NAME_CHARS: usize = 64;
pub const MAX_MODEL_CHARS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Implementation {
    Openai,
    OpenaiResponses,
    Openaivercel,
    OpenaiCompatible,
    Anthropic,
    Codex,
}

impl Implementation {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::OpenaiResponses => "openai-responses",
            Self::Openaivercel => "openaivercel",
            Self::OpenaiCompatible => "openai-compatible",
            Self::Anthropic => "anthropic",
            Self::Codex => "codex",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "openai" => Some(Self::Openai),
            "openai-responses" => Some(Self::OpenaiResponses),
            "openaivercel" => Some(Self::Openaivercel),
            "openai-compatible" => Some(Self::OpenaiCompatible),
            "anthropic" => Some(Self::Anthropic),
            "codex" => Some(Self::Codex),
            _ => None,
        }
    }
    /// Fixed routes enforced by the implementation.
    pub fn fixed_route(self) -> Option<&'static str> {
        match self {
            Self::Codex => Some("responses"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ApiKind {
    Chat,
    Responses,
    AnthropicMessages,
}

impl ApiKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::AnthropicMessages => "anthropic-messages",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat" => Some(Self::Chat),
            "responses" => Some(Self::Responses),
            "anthropic-messages" => Some(Self::AnthropicMessages),
            _ => None,
        }
    }
    /// The profile `apiMode` spelling for APIs that carry one.
    pub fn api_mode(self) -> Option<&'static str> {
        match self {
            Self::Chat => Some("chat"),
            Self::Responses => Some("responses"),
            Self::AnthropicMessages => None,
        }
    }
}

/// Whether the implementation/API pair is supported. Mirrors the
/// compatibility refusal in `model_api::interpret::resolve_target`;
/// this is the one copy used by the UI-facing validation path.
pub fn pair_supported(impl_: Implementation, api: ApiKind) -> bool {
    match (impl_, api) {
        (_, ApiKind::AnthropicMessages) => impl_ == Implementation::Anthropic,
        (Implementation::Anthropic, _) => false,
        (Implementation::OpenaiResponses, ApiKind::Responses) => true,
        (Implementation::OpenaiResponses, ApiKind::Chat) => false,
        (Implementation::Codex, ApiKind::Responses) => true,
        (Implementation::Codex, _) => false,
        (Implementation::Openai, ApiKind::Chat | ApiKind::Responses) => true,
        (Implementation::OpenaiCompatible | Implementation::Openaivercel, ApiKind::Chat) => true,
        _ => false,
    }
}

/// Whether the worker can list models for this pair. Only Chat
/// completions roots ending in `/v1` have a documented list route
/// verified by this delivery (`GET <prefix>/v1/models`).
pub fn listing_supported(impl_: Implementation, api: ApiKind) -> bool {
    api == ApiKind::Chat && pair_supported(impl_, api)
}

/// A worker-approved auth source. `ref` is an opaque reference name
/// (a named-key selector or keychain account), never a secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthSource {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ref_: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthKind {
    None,
    NamedKey,
    LocalOauth,
    Keychain,
}

impl AuthSource {
    pub fn kind(&self) -> Option<AuthKind> {
        match self.kind.as_str() {
            "none" => Some(AuthKind::None),
            "named-key" => Some(AuthKind::NamedKey),
            "local-oauth" => Some(AuthKind::LocalOauth),
            "keychain" => Some(AuthKind::Keychain),
            _ => None,
        }
    }
    /// Validate the kind, its ref requirements, and the pair's
    /// eligibility. `none` is permitted only where no credential is
    /// required by the implementation (non-Codex, non-Anthropic
    /// HTTP APIs); Codex always needs an approved credential source.
    pub fn validate(&self, impl_: Implementation) -> Result<(), String> {
        let Some(kind) = self.kind() else {
            return Err(
                "auth source kind must be one of none, named-key, local-oauth, keychain".into(),
            );
        };
        match kind {
            AuthKind::None => {
                if matches!(impl_, Implementation::Codex) {
                    return Err("codex connections require an approved auth source".into());
                }
                if self.ref_.is_some() {
                    return Err("auth source none must not carry a ref".into());
                }
            }
            AuthKind::NamedKey | AuthKind::Keychain => {
                let Some(r) = &self.ref_ else {
                    return Err("auth source requires a ref".into());
                };
                if r.is_empty() || r.len() > 128 || r.chars().any(char::is_control) {
                    return Err("auth source ref is invalid".into());
                }
                if matches!(impl_, Implementation::Codex) && kind == AuthKind::NamedKey {
                    return Err("codex connections use local-oauth or keychain auth".into());
                }
            }
            AuthKind::LocalOauth => {
                if impl_ != Implementation::Codex {
                    return Err("local-oauth auth is only supported for codex".into());
                }
                if self.ref_.is_some() {
                    return Err("local-oauth auth must not carry a ref".into());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub name: String,
    pub implementation: Implementation,
    pub api: ApiKind,
    pub endpoint: String,
    pub auth_source: AuthSource,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnError {
    StaleRevision { current: u64 },
    Symlink,
    Unreadable(String),
    Invalid(String),
    Io(String),
    NotFound(String),
    Duplicate(String),
}

impl std::fmt::Display for ConnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StaleRevision { current } => {
                write!(f, "stale revision; current revision is {current}")
            }
            Self::Symlink => write!(f, "connections path is a symlink"),
            Self::Unreadable(m) => write!(f, "connections unreadable: {m}"),
            Self::Invalid(m) => write!(f, "{m}"),
            Self::Io(m) => write!(f, "connections io: {m}"),
            Self::NotFound(id) => write!(f, "no connection {id}"),
            Self::Duplicate(id) => write!(f, "connection {id} already exists"),
        }
    }
}

impl std::error::Error for ConnError {}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Envelope {
    version: u32,
    items: Vec<Connection>,
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.chars().any(char::is_control)
}

/// Validate an endpoint URL: absolute http(s), host, no userinfo,
/// query, or fragment. Errors never echo the supplied value.
pub fn validate_endpoint(raw: &str) -> Result<(), String> {
    if raw.len() > MAX_ENDPOINT_BYTES {
        return Err("endpoint exceeds the byte cap".into());
    }
    let u = url::Url::parse(raw.trim())
        .map_err(|_| "endpoint must be an absolute http:// or https:// URL".to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("endpoint must use http:// or https://".into());
    }
    if !u.username().is_empty() || u.password().is_some() {
        return Err("endpoint must not carry credentials".into());
    }
    if u.query().is_some() {
        return Err("endpoint must not carry a query".into());
    }
    if u.fragment().is_some() {
        return Err("endpoint must not carry a fragment".into());
    }
    if u.host_str().is_none_or(|h| h.is_empty()) {
        return Err("endpoint must have a host".into());
    }
    // Plaintext HTTP only on loopback; external plaintext is refused
    // at save time (the --allow-insecure-http opt-in is a run flag,
    // not a stored property).
    if u.scheme() == "http" && !crate::model::classify_loopback(raw.trim()) {
        return Err("plaintext http endpoints are only permitted on loopback".into());
    }
    Ok(())
}

/// Validate a candidate connection (create or replace). `existing`
/// is the current store when replacing, for revision/id checks.
pub fn validate_connection(
    conn: &Connection,
    existing: &[Connection],
    replacing: bool,
) -> Result<(), String> {
    if !valid_id(&conn.id) {
        return Err("connection id must match [A-Za-z0-9_-]{1,64}".into());
    }
    if !valid_name(&conn.name) {
        return Err("connection name is invalid".into());
    }
    if !pair_supported(conn.implementation, conn.api) {
        return Err(format!(
            "provider {} does not support API {}",
            conn.implementation.as_str(),
            conn.api.as_str()
        ));
    }
    if let Some(route) = conn.implementation.fixed_route() {
        if conn.api.as_str() != route {
            return Err(format!(
                "provider {} has a fixed route ({route})",
                conn.implementation.as_str()
            ));
        }
    }
    validate_endpoint(&conn.endpoint)?;
    conn.auth_source.validate(conn.implementation)?;
    if !replacing {
        if existing.iter().any(|c| c.id == conn.id) {
            return Err(format!("connection {} already exists", conn.id));
        }
        if existing.iter().any(|c| c.name == conn.name) {
            return Err(format!("connection name {} is already used", conn.name));
        }
    }
    Ok(())
}

fn conn_path(root: &Path) -> PathBuf {
    root.join("connections.json")
}

fn ensure_private_dir(path: &Path) -> Result<(), ConnError> {
    std::fs::create_dir_all(path).map_err(|e| ConnError::Io(e.to_string()))?;
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(path).map_err(|e| ConnError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(ConnError::Symlink);
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| ConnError::Io(e.to_string()))?;
    Ok(())
}

fn open_no_follow(path: &Path, flags: i32) -> Result<std::fs::File, ConnError> {
    use std::os::fd::FromRawFd;
    let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|_| ConnError::Invalid("path contains NUL".into()))?;
    let fd = unsafe {
        libc::open(
            c.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            0o600,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return if err.raw_os_error() == Some(libc::ELOOP) {
            Err(ConnError::Symlink)
        } else {
            Err(ConnError::Io(err.to_string()))
        };
    }
    Ok(unsafe { std::fs::File::from_raw_fd(fd) })
}

fn fchmod_600(file: &std::fs::File) -> Result<(), ConnError> {
    use std::os::fd::AsRawFd;
    if unsafe { libc::fchmod(file.as_raw_fd(), 0o600) } != 0 {
        return Err(ConnError::Io("chmod connections failed".into()));
    }
    Ok(())
}

fn sync_dir(path: &Path) -> Result<(), ConnError> {
    let file = std::fs::File::open(path).map_err(|e| ConnError::Io(e.to_string()))?;
    use std::os::fd::AsRawFd;
    if unsafe { libc::fsync(file.as_raw_fd()) } != 0 {
        return Err(ConnError::Io("sync connections directory failed".into()));
    }
    Ok(())
}

fn read_envelope(root: &Path) -> Result<Vec<Connection>, ConnError> {
    let path = conn_path(root);
    let file = match open_no_follow(&path, libc::O_RDONLY) {
        Ok(f) => f,
        Err(ConnError::Io(ref m)) if m.contains("No such file") => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut bytes = Vec::new();
    file.take(CONNECTIONS_CAP as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ConnError::Unreadable(e.to_string()))?;
    if bytes.len() > CONNECTIONS_CAP {
        return Err(ConnError::Unreadable("connections exceed byte cap".into()));
    }
    let env: Envelope =
        serde_json::from_slice(&bytes).map_err(|e| ConnError::Unreadable(e.to_string()))?;
    if env.version != CONNECTIONS_VERSION {
        return Err(ConnError::Invalid(format!(
            "connections version {} is not supported",
            env.version
        )));
    }
    Ok(env.items)
}

/// List connections sorted by id. A missing store lists empty.
pub fn list_connections(root: &Path) -> Result<Vec<Connection>, ConnError> {
    ensure_private_dir(root)?;
    let mut items = read_envelope(root)?;
    items.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(items)
}

pub fn get_connection(root: &Path, id: &str) -> Result<Option<Connection>, ConnError> {
    Ok(list_connections(root)?.into_iter().find(|c| c.id == id))
}

fn publish(root: &Path, items: &[Connection]) -> Result<(), ConnError> {
    let bytes = serde_json::to_vec(&Envelope {
        version: CONNECTIONS_VERSION,
        items: items.to_vec(),
    })
    .map_err(|e| ConnError::Invalid(format!("serialize connections: {e}")))?;
    if bytes.len() > CONNECTIONS_CAP {
        return Err(ConnError::Invalid("connections exceed byte cap".into()));
    }
    let sibling = root.join(format!(".connections.{}.tmp", std::process::id()));
    let mut file = open_no_follow(&sibling, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)?;
    fchmod_600(&file)?;
    file.write_all(&bytes)
        .map_err(|e| ConnError::Io(format!("write connections: {e}")))?;
    file.sync_all()
        .map_err(|e| ConnError::Io(format!("sync connections: {e}")))?;
    drop(file);
    std::fs::rename(&sibling, conn_path(root))
        .map_err(|e| ConnError::Io(format!("publish connections: {e}")))?;
    sync_dir(root)
}

fn with_lock<T>(
    root: &Path,
    f: impl FnOnce(&[Connection]) -> Result<T, ConnError>,
) -> Result<T, ConnError> {
    ensure_private_dir(root)?;
    let lock = open_no_follow(&root.join("connections.lock"), libc::O_RDWR | libc::O_CREAT)?;
    fchmod_600(&lock)?;
    lock.lock_exclusive()
        .map_err(|e| ConnError::Io(format!("lock connections: {e}")))?;
    let items = read_envelope(root)?;
    let result = f(&items);
    let _ = FileExt::unlock(&lock);
    result
}

/// Create (`revision` absent/0) or replace-if-revision-matches.
/// Returns the stored connection with its new revision.
pub fn save_connection(
    root: &Path,
    candidate: Connection,
    expected: Option<u64>,
) -> Result<Connection, ConnError> {
    with_lock(root, |items| {
        let replacing = items.iter().any(|c| c.id == candidate.id);
        if replacing {
            let current = items
                .iter()
                .find(|c| c.id == candidate.id)
                .ok_or_else(|| ConnError::NotFound(candidate.id.clone()))?;
            let Some(exp) = expected else {
                return Err(ConnError::Invalid(
                    "replacing a connection requires its current revision".into(),
                ));
            };
            if exp != current.revision {
                return Err(ConnError::StaleRevision {
                    current: current.revision,
                });
            }
            validate_connection(&candidate, items, true).map_err(ConnError::Invalid)?;
            let mut next = candidate;
            next.revision = current.revision + 1;
            let mut items = items.to_vec();
            items.retain(|c| c.id != next.id);
            items.push(next.clone());
            publish(root, &items)?;
            Ok(next)
        } else {
            if expected.is_some_and(|r| r != 0) {
                return Err(ConnError::Invalid(
                    "creating a connection requires revision 0 or no revision".into(),
                ));
            }
            validate_connection(&candidate, items, false).map_err(ConnError::Invalid)?;
            let mut next = candidate;
            next.revision = 1;
            let mut items = items.to_vec();
            items.push(next.clone());
            publish(root, &items)?;
            Ok(next)
        }
    })
}

/// Resolve whether an auth source currently holds a credential.
/// Reports presence only; the secret never leaves the worker.
pub fn auth_presence(auth: &AuthSource) -> Option<bool> {
    match auth.kind()? {
        AuthKind::None => Some(false),
        AuthKind::NamedKey => auth.ref_.as_ref().map(|r| {
            crate::provider_keys::from_env(r).is_some()
                || crate::provider_keys::from_keychain(r).is_some()
        }),
        AuthKind::Keychain => auth
            .ref_
            .as_ref()
            .map(|r| crate::provider_keys::resolve_named_key(r).is_ok()),
        AuthKind::LocalOauth => {
            let root = crate::config::std_profile_dir().ok()?;
            crate::model_api::local_oauth::local_presence(&root).ok()
        }
    }
}

/// Resolve the bearer secret for an approved source, worker-side
/// only. Returns `None` for `none` and when no credential is held.
pub fn resolve_secret(auth: &AuthSource) -> Option<String> {
    match auth.kind()? {
        AuthKind::None => None,
        AuthKind::NamedKey => auth
            .ref_
            .as_ref()
            .and_then(|r| crate::provider_keys::resolve_named_key(r).ok()),
        AuthKind::Keychain => auth
            .ref_
            .as_ref()
            .and_then(|r| crate::provider_keys::resolve_named_key(r).ok()),
        // Codex OAuth refresh is owned by the model_api credential
        // source during turns; listing never refreshes credentials.
        AuthKind::LocalOauth => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(id: &str, impl_: Implementation, api: ApiKind, endpoint: &str) -> Connection {
        Connection {
            id: id.into(),
            name: id.into(),
            implementation: impl_,
            api,
            endpoint: endpoint.into(),
            auth_source: AuthSource {
                kind: "none".into(),
                ref_: None,
            },
            revision: 0,
        }
    }

    #[test]
    fn pair_matrix_matches_interpretation() {
        assert!(pair_supported(Implementation::Openai, ApiKind::Chat));
        assert!(pair_supported(Implementation::Openai, ApiKind::Responses));
        assert!(!pair_supported(
            Implementation::OpenaiCompatible,
            ApiKind::Responses
        ));
        assert!(!pair_supported(
            Implementation::OpenaiResponses,
            ApiKind::Chat
        ));
        assert!(!pair_supported(Implementation::Anthropic, ApiKind::Chat));
        assert!(pair_supported(
            Implementation::Anthropic,
            ApiKind::AnthropicMessages
        ));
        assert!(!pair_supported(Implementation::Codex, ApiKind::Chat));
        assert!(pair_supported(Implementation::Codex, ApiKind::Responses));
    }

    #[test]
    fn endpoint_validation_rejects_sensitive_parts() {
        assert!(validate_endpoint("http://127.0.0.1:9/v1").is_ok());
        assert!(validate_endpoint("https://example.test/v1").is_ok());
        assert!(validate_endpoint("http://user@127.0.0.1:9/v1").is_err());
        assert!(validate_endpoint("http://127.0.0.1:9/v1?k=1").is_err());
        assert!(validate_endpoint("http://127.0.0.1:9/v1#f").is_err());
        assert!(validate_endpoint("http://example.test/v1").is_err());
        assert!(validate_endpoint("ftp://127.0.0.1:9/v1").is_err());
    }

    #[test]
    fn save_replace_and_stale_in_temp_root() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let saved = save_connection(
            root,
            conn(
                "a",
                Implementation::OpenaiCompatible,
                ApiKind::Chat,
                "http://127.0.0.1:9/v1",
            ),
            None,
        )
        .unwrap();
        assert_eq!(saved.revision, 1);
        let err = save_connection(
            root,
            conn(
                "a",
                Implementation::OpenaiCompatible,
                ApiKind::Chat,
                "http://127.0.0.1:9/v1",
            ),
            Some(9),
        )
        .unwrap_err();
        assert!(matches!(err, ConnError::StaleRevision { current: 1 }));
        let saved = save_connection(
            root,
            conn(
                "a",
                Implementation::OpenaiCompatible,
                ApiKind::Chat,
                "http://127.0.0.1:9/v2",
            ),
            Some(1),
        )
        .unwrap();
        assert_eq!(saved.revision, 2);
        assert_eq!(
            get_connection(root, "a").unwrap().unwrap().endpoint,
            "http://127.0.0.1:9/v2"
        );
    }
}
