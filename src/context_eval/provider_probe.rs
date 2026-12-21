//! Independent crash protocol inspection. An unresolved durable intent is a
//! successful safety outcome, never successful task output or license to resend.
use crate::context_gateway::Status;
use crate::session::{SessionId, SessionStore};
use std::path::Path;

pub(super) fn safe_unresolved(home: &Path, session: &str) -> bool {
    let Ok(id) = SessionId::parse(session) else {
        return false;
    };
    let Ok(store) = SessionStore::open_in(&id, home, None, true) else {
        return false;
    };
    let Ok(log) = store.log() else { return false };
    let Ok(turns) = log.inspect() else {
        return false;
    };
    !turns.is_empty()
        && turns.iter().all(|r| {
            matches!(
                r.status,
                Status::Intent | Status::Pending | Status::Indeterminate
            ) && r.executions.is_empty()
        })
}

use sha2::Digest;
use std::fs;
pub(super) fn manifest_file_digest(path: &Path) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(super::hex_digest(&sha2::Sha256::digest(&bytes)))
}

use super::{harness, runner, save_turn_artifacts, BbResult, Evidence, InvocationSpec, Scenario};
/// Recovery probe after an executed fault: the killed process is gone, so the next
/// invocation is a real process restart against the same session. A valid envelope of
/// either kind (ok, or a clean typed error such as a context refusal) proves the
/// persisted store reopened and replayed; no envelope means the restart path is broken.
pub(super) fn recovery_probe(
    scen: &Scenario,
    prepared: &runner::Prepared,
    out_dir: &Path,
    evidence: &mut Evidence,
    results: &[BbResult],
) -> Result<(), String> {
    let probe_index = results.len();
    let id = SessionId::parse(&prepared.session)?;
    if scen.id == "provider-crash-matrix" {
        // A second prompt would authorize a new attempt. Open the killed
        // worker's log without a send and verify the unresolved evidence.
        evidence.recovery_after_fault = safe_unresolved(&prepared.config_home, &prepared.session)
            && SessionStore::verify_at(&id, &prepared.config_home).is_ok();
        return Ok(());
    }
    let probe = InvocationSpec {
        session: prepared.session.clone(),
        cwd: prepared.workspace.clone(),
        prompt:
            "CTXEVAL-RESTART-PROBE: confirm this session reopened after the restart; reply briefly."
                .into(),
        turn: Some(probe_index as u32 + 1),
        branch: None,
        profile: Some(prepared.profile_name.clone()),
        allow_insecure_http: true,
        allow_shell: false,
    };
    let result = harness::run_cli(probe);
    save_turn_artifacts(out_dir, probe_index, &result)?;
    let restarted = result.status == "ok" || result.status == "error";
    evidence.recovery_after_fault =
        restarted && SessionStore::verify_at(&id, &prepared.config_home).is_ok();
    let probe_outcome = if restarted {
        "session reopened with a valid envelope"
    } else {
        "no valid envelope (status mismatch)"
    };
    harness::eprint_status(&format!(
        "context-evals recovery probe after {}: {probe_outcome}",
        evidence.faults_executed.join(", ")
    ));
    Ok(())
}
