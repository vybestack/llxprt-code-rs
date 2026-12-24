//! Non-turn worker operations and their reply decoding.

use super::*;
use crate::probe::command::{self, Cancel, Limits, ProbeError};

/// Why a non-turn op produced no data.
#[derive(Debug, thiserror::Error)]
pub enum OpError {
    #[error(transparent)]
    History(#[from] crate::reader::pager::PageError),
    #[error("worker could not be run: {0}")]
    Spawn(#[from] std::io::Error),
    #[error("worker produced no reply (exit {exit})")]
    NoReply { exit: i32 },
    #[error("reply id {got:?} does not match {want}")]
    IdMismatch { got: String, want: String },
    #[error("{code}: {message}")]
    Rejected { code: String, message: String },
    #[error("reply carried no data")]
    NoData,
    #[error(transparent)]
    Probe(#[from] ProbeError),
    #[error("decode {what}: {source}")]
    Decode {
        what: &'static str,
        source: serde_json::Error,
    },
}

/// Run one complete non-turn request and return its reply data.
pub fn request_op(
    worker: &Path,
    request: &serde_json::Value,
) -> Result<serde_json::Value, OpError> {
    let outcome = run_process(worker, request)?;
    let exit = outcome.exit_code();
    accept_reply(request, outcome.reply, exit)
}

/// [`request_op`] for background reads: time, bytes and cancellation
/// are bounded.
pub fn request_bounded(
    worker: &Path,
    request: &serde_json::Value,
    cancel: &Cancel,
) -> Result<serde_json::Value, OpError> {
    let mut command = Command::new(worker);
    command.args(["ui", "--api-version", "1"]);
    let limits = Limits {
        timeout: std::time::Duration::from_secs(60),
        bytes: FINAL_CAP,
    };
    let input = Some(request.to_string().into_bytes());
    let output = command::run(command, input, limits, cancel)?;
    let reply = output
        .stdout
        .split(|b| *b == b'\n')
        .rev()
        .map(<[u8]>::trim_ascii)
        .find(|line| !line.is_empty())
        .and_then(|line| serde_json::from_slice(line).ok());
    accept_reply(request, reply, output.status.code().unwrap_or(-1))
}

fn accept_reply(
    request: &serde_json::Value,
    reply: Option<UiReply>,
    exit: i32,
) -> Result<serde_json::Value, OpError> {
    let id = request["id"].as_str().unwrap_or_default().to_string();
    let Some(reply) = reply else {
        return Err(OpError::NoReply { exit });
    };
    if reply.id != id {
        return Err(OpError::IdMismatch {
            got: reply.id,
            want: id,
        });
    }
    if exit != 0 || !reply.ok {
        let err = reply.error.unwrap_or(UiError {
            code: "unknown".into(),
            message: "worker failed".into(),
            retryable: false,
            exit: None,
        });
        return Err(OpError::Rejected {
            code: err.code,
            message: err.message,
        });
    }
    reply.data.ok_or(OpError::NoData)
}

/// Run one non-turn op whose parameters live under `data`.
pub fn call_op(
    worker: &Path,
    id: &str,
    op: &str,
    data: Option<serde_json::Value>,
) -> Result<serde_json::Value, OpError> {
    let mut request = serde_json::json!({"v": 1, "id": id, "op": op});
    if let Some(d) = data {
        request["data"] = d;
    }
    request_op(worker, &request)
}

pub fn decode_connection_rows(
    data: &serde_json::Value,
) -> Result<Vec<crate::chat::providers::ConnectionRow>, String> {
    #[derive(Deserialize)]
    struct AuthSource {
        kind: String,
        #[serde(default)]
        ref_: Option<String>,
    }
    #[derive(Deserialize)]
    struct Connection {
        id: String,
        name: String,
        implementation: String,
        api: String,
        endpoint: String,
        revision: u64,
        #[serde(default)]
        auth_kind: Option<String>,
        #[serde(default)]
        auth_ref: Option<String>,
        #[serde(default)]
        auth_source: Option<AuthSource>,
    }

    let items = data
        .get("items")
        .ok_or("providers.list reply has no items")?;
    let rows: Vec<Connection> = serde_json::from_value(items.clone())
        .map_err(|error| format!("decode connections: {error}"))?;
    Ok(rows
        .into_iter()
        .map(|row| {
            let (auth_kind, auth_ref) = match row.auth_source {
                Some(source) => (Some(source.kind), source.ref_),
                None => (row.auth_kind, row.auth_ref),
            };
            crate::chat::providers::ConnectionRow {
                id: row.id,
                name: row.name,
                implementation: row.implementation,
                api: row.api,
                endpoint: row.endpoint,
                revision: row.revision,
                auth_kind,
                auth_ref,
            }
        })
        .collect())
}

pub fn decode_model_rows(
    data: &serde_json::Value,
) -> Result<Vec<crate::chat::providers::ModelRow>, String> {
    let items = data.get("items").ok_or("models.list reply has no items")?;
    serde_json::from_value(items.clone()).map_err(|e| format!("decode models: {e}"))
}

pub fn decode_profile_rows(
    data: &serde_json::Value,
) -> Result<Vec<crate::chat::providers::ProfileRow>, String> {
    let items = data
        .get("items")
        .ok_or("profiles.list reply has no items")?;
    serde_json::from_value(items.clone()).map_err(|e| format!("decode profiles: {e}"))
}

#[cfg(test)]
mod connection_decode_tests {
    use super::decode_connection_rows;

    #[test]
    fn decodes_worker_auth_source_into_saved_auth_identity() {
        let data = serde_json::json!({"items": [{
            "id": "saved", "name": "Saved", "implementation": "codex",
            "api": "responses", "endpoint": "https://example.invalid/v1",
            "revision": 3, "auth_source": {"kind": "local-oauth"}
        }]});
        let rows = decode_connection_rows(&data).expect("connection rows");
        assert_eq!(rows[0].auth_kind.as_deref(), Some("local-oauth"));
        assert_eq!(rows[0].revision, 3);
    }
}
