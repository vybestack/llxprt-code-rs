//! Authentication status reads through the worker CLI adapter.

use super::device::{DeviceLogin, Update};
use super::App;
use llxprt_chat::bridge;
use llxprt_chat::chat::device::{active, DeviceCode};
use llxprt_chat::chat::reducer::Action;

impl App {
    pub(super) fn start_login(&mut self, generation: u64) {
        if !active(&self.state.chat, generation) || self.login.is_some() {
            return;
        }
        match DeviceLogin::start(&self.launch.worker, generation, self.launch.localoauth) {
            Ok(child) => self.login = Some((generation, child)),
            Err(_) => {
                self.reduce(Action::DeviceFinished {
                    generation,
                    result: Err("Could not start the sign-in worker."),
                });
            }
        }
    }

    pub(super) fn poll_login(&mut self) {
        let Some((generation, mut login)) = self.login.take() else {
            return;
        };
        if !active(&self.state.chat, generation) {
            return;
        }
        let result = match login.poll() {
            Some(Update::Complete) => Ok(()),
            Some(Update::Failed(error)) => Err(error),
            update => {
                if let Some(Update::Code(value)) = update {
                    self.reduce(Action::DeviceReady {
                        generation,
                        code: DeviceCode(value),
                    });
                }
                self.login = Some((generation, login));
                return;
            }
        };
        if result.is_ok() {
            self.refresh_codex(generation, true);
        }
        let effects = self.reduce(Action::DeviceFinished { generation, result });
        self.handle_effects(effects);
    }

    fn status_request(&self) -> serde_json::Value {
        let binding = &self.state.chat.binding;
        serde_json::json!({"v":1,"id":"codex-status","op":"auth.status","profile":binding.profile,"profile_revision":binding.profile_revision,"localoauth":self.launch.localoauth})
    }

    fn refresh_codex(&self, generation: u64, after_login: bool) {
        let request = self.status_request();
        let worker = self.launch.worker.clone();
        let tx = self.probes.reporter();
        std::thread::spawn(move || {
            let _ = tx.send(status_action(&worker, &request, generation, after_login));
        });
    }
    pub(super) fn load_authentication(&self, generation: u64) {
        let request = self.status_request();
        let worker = self.launch.worker.clone();
        let tx = self.probes.reporter();
        std::thread::spawn(move || {
            let result = bridge::call_op(&worker, "auth-connections", "providers.list", None)
                .and_then(|data| {
                    bridge::decode_connection_rows(&data).map_err(|error| {
                        bridge::OpError::Rejected {
                            code: "invalid_connections".into(),
                            message: error,
                        }
                    })
                })
                .map_err(|error| match error {
                    bridge::OpError::Rejected { code, .. } => {
                        format!("Saved connections unavailable ({code}).")
                    }
                    bridge::OpError::Spawn(_) => {
                        "Saved connections unavailable (worker could not start).".to_string()
                    }
                    bridge::OpError::NoReply { exit } => {
                        format!("Saved connections unavailable (worker exit {exit}, no reply).")
                    }
                    _ => "Saved connections unavailable (invalid worker response).".to_string(),
                });
            let _ = tx.send(Action::AuthenticationConnectionsLoaded { generation, result });
            let _ = tx.send(status_action(&worker, &request, generation, false));
        });
    }

    pub(super) fn check_authentication(
        &self,
        generation: u64,
        id: String,
        revision: u64,
        kind: String,
    ) {
        let worker = self.launch.worker.clone();
        let tx = self.probes.reporter();
        std::thread::spawn(move || {
            let result = bridge::call_op(
                &worker,
                "auth-status",
                "auth.status",
                Some(serde_json::json!({"id": id, "revision": revision})),
            )
            .and_then(|data| decode_status(data, &id, revision, &kind));
            let result = result.map_err(|error| match error {
                bridge::OpError::Rejected { code, .. } => {
                    format!("Authentication status unavailable ({code}).")
                }
                bridge::OpError::Spawn(_) => {
                    "Authentication status unavailable (worker could not start).".to_string()
                }
                bridge::OpError::NoReply { exit } => {
                    format!("Authentication status unavailable (worker exit {exit}, no reply).")
                }
                bridge::OpError::IdMismatch { .. } => {
                    "Authentication status unavailable (reply identity mismatch).".to_string()
                }
                _ => "Authentication status unavailable (invalid worker response).".to_string(),
            });
            let _ = tx.send(Action::AuthenticationStatusLoaded {
                generation,
                id,
                revision,
                result,
            });
        });
    }

    pub(super) fn auth_login_instructions(&self, generation: u64, id: String, revision: u64) {
        let worker = self.launch.worker.clone();
        let tx = self.probes.reporter();
        std::thread::spawn(move || {
            let result = bridge::call_op(
                &worker,
                "auth-login",
                "auth.login",
                Some(serde_json::json!({"id": id, "revision": revision})),
            );
            let instructions = match result {
                Err(bridge::OpError::Rejected { code, message })
                    if code == "auth_login_required" =>
                {
                    Ok(message.replacen("run the worker with", "Run the worker with", 1))
                }
                Err(bridge::OpError::Rejected { code, .. }) if code == "unsupported_auth" => {
                    Err("Sign-in instructions are supported only for local-oauth.".to_string())
                }
                Err(bridge::OpError::Rejected { code, .. }) => {
                    Err(format!("Sign-in instructions unavailable ({code})."))
                }
                Err(_) => Err("Sign-in instructions unavailable (worker error).".to_string()),
                Ok(_) => Err("Worker returned an unexpected sign-in response.".to_string()),
            };
            let _ = tx.send(Action::AuthLoginInstructionsLoaded {
                generation,
                id,
                revision,
                result: instructions,
            });
        });
    }
}

fn invalid_status(message: &str) -> bridge::OpError {
    bridge::OpError::Rejected {
        code: "invalid_status".into(),
        message: message.into(),
    }
}

fn decode_status(
    data: serde_json::Value,
    expected_id: &str,
    expected_revision: u64,
    expected_kind: &str,
) -> Result<llxprt_chat::chat::providers::AuthenticationStatus, bridge::OpError> {
    let id = data
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid_status("missing connection id"))?;
    let revision = data
        .get("revision")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| invalid_status("missing connection revision"))?;
    if id != expected_id || revision != expected_revision {
        return Err(bridge::OpError::Rejected {
            code: "stale_connection".into(),
            message: "connection changed while checking status".into(),
        });
    }
    let kind = data
        .get("kind")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid_status("missing auth method"))?;
    if kind != expected_kind {
        return Err(bridge::OpError::Rejected {
            code: "stale_connection".into(),
            message: "connection auth method changed while checking status".into(),
        });
    }
    if !matches!(kind, "none" | "named-key" | "local-oauth" | "keychain") {
        return Err(invalid_status("unsupported authentication method"));
    }
    let credential_present = data.get("present").and_then(serde_json::Value::as_bool);
    Ok(llxprt_chat::chat::providers::AuthenticationStatus {
        kind: kind.to_string(),
        credential_present,
    })
}

#[cfg(test)]
mod tests {
    use super::decode_status;
    use crate::bridge;

    #[test]
    fn status_rejects_changed_connection_identity_revision_or_kind() {
        let data = serde_json::json!({
            "id": "other-id", "revision": 8, "kind": "local-oauth", "present": null
        });
        assert!(decode_status(data, "saved-id", 8, "local-oauth").is_err());
        let data = serde_json::json!({
            "id": "saved-id", "revision": 8, "kind": "local-oauth", "present": null
        });
        assert!(decode_status(data.clone(), "saved-id", 7, "local-oauth").is_err());
        let error = decode_status(data, "saved-id", 8, "named-key").expect_err("wrong kind");
        assert!(
            matches!(error, bridge::OpError::Rejected { code, .. } if code == "stale_connection")
        );
    }

    #[test]
    fn status_preserves_unknown_credential_presence_without_verifying() {
        let data = serde_json::json!({
            "id": "saved-id", "revision": 8, "kind": "local-oauth", "present": null
        });
        let status = decode_status(data, "saved-id", 8, "local-oauth").expect("status");
        assert_eq!(status.credential_present, None);
        assert!(status.label().contains("credential status unknown"));
    }
}

fn status_action(
    worker: &std::path::Path,
    request: &serde_json::Value,
    generation: u64,
    after_login: bool,
) -> Action {
    let data = bridge::request_op(worker, request).unwrap_or_default();
    let status = decode_codex(&data, request["localoauth"] == true);
    Action::CodexStatus {
        generation,
        after_login,
        status,
    }
}

fn decode_codex(data: &serde_json::Value, local: bool) -> &'static str {
    if data["store"] != if local { "local" } else { "system" } {
        return "store unavailable";
    }
    match data["status"].as_str() {
        Some("signed_out") => "signed out",
        Some("unverified") => "credentials present, unverified",
        Some("expired") => "expired",
        Some("verified") => "verified",
        _ => "store unavailable",
    }
}

#[test]
fn codex_status_is_store_scoped_and_never_echoes_worker_values() {
    let mut data = serde_json::json!({"store":"local","status":"unverified"});
    assert_eq!(decode_codex(&data, true), "credentials present, unverified");
    assert_eq!(decode_codex(&data, false), "store unavailable");
    data["store"] = "system".into();
    data["status"] = "private-value".into();
    assert_eq!(decode_codex(&data, false), "store unavailable");
    data["status"] = "verified".into();
    assert_eq!(decode_codex(&data, false), "verified");
}
