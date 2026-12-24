//! Opt-in model discovery for saved connections (#452).
//!
//! Only Chat-completions roots whose endpoint path ends in `/v1`
//! have a verified list route: `GET <prefix>/v1/models`. The request
//! goes to the connection's approved endpoint only, under the
//! endpoint and HTTP policy, with the worker-approved auth source
//! resolved worker-side. Every failure is a typed, safe error; the
//! response body and headers are never echoed.

use crate::connections::{self, Connection};
use std::time::Duration;

pub const MAX_MODELS_BYTES: usize = 65_536;
pub const MAX_MODELS: usize = 200;
pub const MAX_MODEL_ID_CHARS: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListError {
    NotFound,
    Unsupported,
    StaleRevision { current: u64 },
    AuthRequired,
    Forbidden,
    Offline,
    RateLimited,
    Malformed,
    Oversized,
    Empty,
    Http(u16),
}

impl std::fmt::Display for ListError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => write!(f, "no such connection"),
            Self::Unsupported => write!(f, "model listing is not supported for this connection"),
            Self::StaleRevision { current } => {
                write!(f, "stale revision; current revision is {current}")
            }
            Self::AuthRequired => write!(f, "authentication is required for model listing"),
            Self::Forbidden => write!(f, "model listing was forbidden by the endpoint"),
            Self::Offline => write!(f, "model listing endpoint is unreachable"),
            Self::RateLimited => write!(f, "model listing was rate limited"),
            Self::Malformed => write!(f, "model listing response was malformed"),
            Self::Oversized => write!(f, "model listing response exceeds the byte cap"),
            Self::Empty => write!(f, "model listing returned no models"),
            Self::Http(code) => write!(f, "model listing failed with HTTP {code}"),
        }
    }
}

impl std::error::Error for ListError {}

impl ListError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotFound => "connection_not_found",
            Self::Unsupported => "unsupported_listing",
            Self::StaleRevision { .. } => "stale_revision",
            Self::AuthRequired => "auth_required",
            Self::Forbidden => "auth_forbidden",
            Self::Offline => "offline",
            Self::RateLimited => "rate_limited",
            Self::Malformed => "malformed_listing",
            Self::Oversized => "oversized_listing",
            Self::Empty => "empty_listing",
            Self::Http(_) => "listing_http",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelItem {
    pub id: String,
    pub name: String,
}

/// Join an endpoint root to the list route, preserving the prefix.
/// The endpoint must end in `/v1` (exactly, ignoring one trailing
/// slash); other roots have no verified list route.
pub fn list_url(endpoint: &str) -> Option<String> {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let u = url::Url::parse(trimmed).ok()?;
    let path = u.path().to_string();
    if !path.ends_with("/v1") {
        return None;
    }
    let mut url = u;
    url.set_path(&format!("{path}/models"));
    Some(url.to_string())
}

/// List models for a connection, checking the revision first so a
/// stale fetch never reaches the network. `allow_insecure_http` is
/// always false here: plaintext is loopback-only by save policy.
pub fn list_models(
    root: &std::path::Path,
    id: &str,
    revision: u64,
    limit: usize,
) -> Result<(Vec<ModelItem>, u64), ListError> {
    let conn = connections::get_connection(root, id)
        .map_err(|_| ListError::Offline)?
        .ok_or(ListError::NotFound)?;
    if conn.revision != revision {
        return Err(ListError::StaleRevision {
            current: conn.revision,
        });
    }
    list_models_for(&conn, limit)
}

async fn fetch_models(
    url: String,
    secret: Option<String>,
    limit: usize,
) -> Result<Vec<ModelItem>, ListError> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ListError::Offline)?;
    let mut req = client.get(&url);
    if let Some(secret) = &secret {
        req = req.header(reqwest::header::AUTHORIZATION, format!("Bearer {secret}"));
    }
    let resp = req.send().await.map_err(|_| ListError::Offline)?;
    let status = resp.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(ListError::AuthRequired);
    }
    if status == reqwest::StatusCode::FORBIDDEN {
        return Err(ListError::Forbidden);
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Err(ListError::RateLimited);
    }
    if !status.is_success() {
        return Err(ListError::Http(status.as_u16()));
    }
    if resp
        .content_length()
        .is_some_and(|length| length > MAX_MODELS_BYTES as u64)
    {
        return Err(ListError::Oversized);
    }
    let mut bytes = Vec::with_capacity(MAX_MODELS_BYTES);
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await.map_err(|_| ListError::Malformed)? {
        if chunk.len() > MAX_MODELS_BYTES - bytes.len() {
            return Err(ListError::Oversized);
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_models(&bytes, limit)
}

fn parse_models(bytes: &[u8], limit: usize) -> Result<Vec<ModelItem>, ListError> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| ListError::Malformed)?;
    let Some(data) = value.get("data").and_then(serde_json::Value::as_array) else {
        return Err(ListError::Malformed);
    };
    let mut items = Vec::new();
    for entry in data.iter().take(limit) {
        let Some(id) = entry.get("id").and_then(serde_json::Value::as_str) else {
            return Err(ListError::Malformed);
        };
        if id.is_empty()
            || id.chars().count() > MAX_MODEL_ID_CHARS
            || id.chars().any(char::is_control)
        {
            return Err(ListError::Malformed);
        }
        items.push(ModelItem {
            name: id.to_string(),
            id: id.to_string(),
        });
    }
    if items.is_empty() {
        return Err(ListError::Empty);
    }
    Ok(items)
}

pub fn list_models_for(
    conn: &Connection,
    limit: usize,
) -> Result<(Vec<ModelItem>, u64), ListError> {
    if connections::validate_connection(conn, &[], true).is_err()
        || !connections::listing_supported(conn.implementation, conn.api)
    {
        return Err(ListError::Unsupported);
    }
    let Some(url) = list_url(&conn.endpoint) else {
        return Err(ListError::Unsupported);
    };
    crate::model::check_http_policy(&url, false).map_err(|_| ListError::Offline)?;
    // Resolve once so a missing credential cannot turn into an anonymous request.
    let secret = match conn.auth_source.kind() {
        Some(connections::AuthKind::NamedKey | connections::AuthKind::Keychain) => {
            Some(connections::resolve_secret(&conn.auth_source).ok_or(ListError::AuthRequired)?)
        }
        Some(connections::AuthKind::None) => None,
        Some(connections::AuthKind::LocalOauth) | None => return Err(ListError::Unsupported),
    };
    let limit = limit.clamp(1, MAX_MODELS);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| ListError::Offline)?;
    let items = rt.block_on(fetch_models(url, secret, limit))?;
    Ok((items, conn.revision))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_url_keeps_the_prefix_and_requires_a_version_segment() {
        assert_eq!(
            list_url("http://127.0.0.1:9/v1").as_deref(),
            Some("http://127.0.0.1:9/v1/models")
        );
        assert_eq!(
            list_url("https://example.test/api/v1/").as_deref(),
            Some("https://example.test/api/v1/models")
        );
        assert_eq!(list_url("https://example.test/api"), None);
        assert_eq!(list_url("https://example.test"), None);
    }
}
