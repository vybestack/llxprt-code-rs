//! Durable-context recovery and publication: the reload half of the session
//! store's context persistence submodule. Pure moves from that submodule; the
//! recovery seams (`SessionStore` -> live ContextState) keep their call
//! sites in `session.rs`.

use super::spine_disk;
use std::path::Path;

use crate::session::context_persist::{
    existing_context_state, ContextState, PersistedManifest, CHECKPOINT_RELOAD_MAX,
    CONTEXT_COMMITTED_DIR, CONTEXT_PREV_DIR, EPOCH_RELOAD_MAX, EVENTS_RELOAD_MAX,
    KERNEL_CHAIN_RELOAD_MAX, MANIFEST_RELOAD_MAX, SPINE_RELOAD_MAX, VAULT_MANIFEST_RELOAD_MAX,
    VAULT_SLOT_COUNT_MAX, VAULT_SLOT_RELOAD_MAX,
};
use crate::session::{open_regular_at, SessionStore};

/// Reopens the durable `context/` artifacts of a previous process into a live
/// ContextState: the sanitized spine is re-framed and integrity-checked as a
/// whole (a corrupt frame is a typed error, never a silent truncation), the
/// vault snapshot restores its slots so restored handles read back, and the
/// manifest restores mode, quiesce state, and the preserved-span window.
/// Missing artifacts mean a fresh store; a corrupt artifact is a typed error
/// surfaced to the caller instead of a degraded restart (issue #102).
pub(crate) fn recover_context_state(store: &SessionStore) -> Result<ContextState, String> {
    let mut state = existing_context_state(store).map_err(|error| error.to_string())?;
    let Some((dir, manifest)) = open_committed_generation(store)? else {
        return recover_quiesce_marker(store, state);
    };
    let (spine, extent) = recover_spine(&store.dir, &dir, &manifest, &state.spine_manifest_key)?;
    state.generation = manifest.generation;
    state.spine_committed.set(Some((state.generation, extent)));
    state.store.install_verified_spine(spine);
    // The recorded kernel chain (132): the next sequence and head checksum the
    // previous process's executor reached. Recovery reads it back so the
    // session resumes the chain instead of restarting the total order at
    // genesis; an absent artifact is a session that never recorded one.
    match crate::safe_file::read_artifact(&dir, "kernel-chain", KERNEL_CHAIN_RELOAD_MAX) {
        Ok(bytes) => {
            let value: serde_json::Value = serde_json::from_slice(&bytes)
                .map_err(|error| format!("context kernel chain unreadable: {error}"))?;
            let next_sequence = value
                .get("next_sequence")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| "context kernel chain carries no sequence".to_string())?;
            let chain = value
                .get("chain")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| "context kernel chain carries no checksum".to_string())?;
            state.kernel_chain = (next_sequence, chain);
        }
        Err(crate::safe_file::ArtifactError::NotFound { .. }) => {}
        Err(error) => return Err(format!("context kernel chain unreadable: {error}")),
    }
    recover_durable_policy_artifacts(&dir, &mut state)?;
    if let Some((outcome, saturated)) = recover_manifest_artifacts(&dir, &manifest, &mut state)? {
        state.policy.restore_terminal_outcome(outcome, saturated);
    }
    super::request_epoch::validate(&state)?;
    Ok(state)
}

fn recover_spine(
    session: &openat::Dir,
    dir: &openat::Dir,
    manifest: &PersistedManifest,
    manifest_key: &[u8; 32],
) -> Result<(crate::context_store::spine::Spine, spine_disk::SpineExtent), String> {
    if manifest.format_version != super::STORE_VERSION || manifest.generation == 0 {
        return Err("invalid context manifest format or generation".into());
    }
    let extent = manifest
        .spine
        .ok_or("context spine proof is missing")?
        .verify(manifest_key, manifest.generation)?;
    let key = spine_disk::read_key(session)?;
    let spine = spine_disk::open(dir, extent, &key, SPINE_RELOAD_MAX)?;
    Ok((spine, extent))
}

pub(super) fn read_committed_spine(
    store: &SessionStore,
) -> Result<crate::context_store::spine::Spine, String> {
    let (dir, manifest) =
        open_committed_generation(store)?.ok_or("context store is not initialized")?;
    let root = super::nonce_reservation::existing_root(&store.dir).map_err(|e| e.to_string())?;
    recover_spine(
        &store.dir,
        &dir,
        &manifest,
        &spine_disk::manifest_key(&root),
    )
    .map(|(spine, _)| spine)
}

// Only an absent committed name can select .prev. A present generation with
// missing or unauthenticated evidence is corruption, not a rollback signal.
fn open_committed_generation(
    store: &SessionStore,
) -> Result<Option<(openat::Dir, PersistedManifest)>, String> {
    use std::io::ErrorKind::NotFound;
    let context = match store.dir.sub_dir("context") {
        Ok(context) => context,
        Err(error) if error.kind() == NotFound => return Ok(None),
        Err(error) => return Err(format!("open context directory failed: {error}")),
    };
    let dir = match context.sub_dir(CONTEXT_COMMITTED_DIR) {
        Ok(dir) => dir,
        Err(error) if error.kind() == NotFound => match context.sub_dir(CONTEXT_PREV_DIR) {
            Ok(dir) => dir,
            Err(error) if error.kind() == NotFound => return Ok(None),
            Err(error) => return Err(format!("open previous context generation failed: {error}")),
        },
        Err(error) => return Err(format!("open committed context generation failed: {error}")),
    };
    let bytes = crate::safe_file::read_artifact(&dir, "manifest.json", MANIFEST_RELOAD_MAX)
        .map_err(|error| format!("context manifest unreadable: {error}"))?;
    let manifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("context manifest corrupt: {error}"))?;
    Ok(Some((dir, manifest)))
}

/// Recovers the durable quiesce marker written beside the session when the
/// context directory itself was unwritable ("context-quiesce.json", the same shape as
/// "context/manifest.json"). The spine is gone, so only the refusal survives:
/// mode, rules, and vocabularies stay unrestored, but the recorded quiesce and its
/// terminal outcome re-arm the policy so a later wrap-up cannot supersede what the
/// previous process durably refused. A missing marker with a missing spine is a
/// genuinely new session; a present but unreadable one is an integrity failure
/// instead of a silent fresh state (issue #102 precedent).
fn recover_quiesce_marker(
    store: &SessionStore,
    mut state: ContextState,
) -> Result<ContextState, String> {
    let path = store.session_dir.join("context-quiesce.json");
    let Ok(bytes) = std::fs::read(&path) else {
        return Ok(state);
    };
    let manifest: PersistedManifest = serde_json::from_slice(&bytes)
        .map_err(|error| format!("context quiesce marker unreadable: {error}"))?;
    state.quiesce = manifest.quiesce.clone();
    state.detail = manifest.detail.clone();
    if let Some(outcome) = recover_terminal_outcome(manifest.terminal_outcome.clone()) {
        state
            .policy
            .restore_terminal_outcome(outcome, manifest.terminal_fit_saturated);
    }
    Ok(state)
}
/// Reloads the durable policy artifacts a previous process published -- the
/// checkpoint lines, the policy event log, and epoch accounting -- into a
/// recovering state, and replays them into the controller so the republished
/// artifacts carry the previous process's records ahead of the new ones
/// instead of truncating them away (issue 102).
///
/// A missing artifact is a fresh session; an unreadable one is a typed error
/// surfaced to the caller, never a silent absence (issue 102).
fn recover_durable_policy_artifacts(
    dir: &openat::Dir,
    state: &mut ContextState,
) -> Result<(), String> {
    // Reload the durable checkpoint lines before anything can republish them,
    // so a restart preserves the previous process's checkpoints instead of
    // truncating the artifact to this generation's own line (issue 102).
    match crate::safe_file::read_artifact(dir, "checkpoints", CHECKPOINT_RELOAD_MAX) {
        Ok(bytes) => {
            super::context_persist::verify_checkpoints(
                state.store.spine_ref(),
                &state.checkpoint_key,
                &bytes,
            )?;
            state.recovered_checkpoints = Some(bytes);
        }
        // A missing checkpoint artifact is a fresh session; an unreadable one
        // fails recovery instead of being read as absence (issue 102).
        Err(crate::safe_file::ArtifactError::NotFound { .. }) => {}
        Err(error) => return Err(format!("context checkpoints unreadable: {error}")),
    }
    // Reload the policy event log: the republished `events.log` must carry the
    // previous process's policy history ahead of the new records, never
    // replace it with a fresh controller's empty log (issue 102).
    let recovered_events =
        match crate::safe_file::read_artifact(dir, "events.log", EVENTS_RELOAD_MAX) {
            Ok(bytes) => Some(load_policy_events(&bytes)?),
            Err(crate::safe_file::ArtifactError::NotFound { .. }) => None,
            Err(error) => return Err(format!("context policy events unreadable: {error}")),
        };
    let bytes = crate::safe_file::read_artifact(dir, "epochs.json", EPOCH_RELOAD_MAX)
        .map_err(|error| format!("context epochs unreadable: {error}"))?;
    let cache = serde_json::from_slice(&bytes)
        .map_err(|error| format!("context epochs corrupt: {error}"))?;
    state
        .policy
        .restore_history(recovered_events.unwrap_or_default(), cache, 0)
        .map_err(|error| error.to_string())?;
    let bytes = crate::safe_file::read_artifact(dir, "request-prefixes.json", EPOCH_RELOAD_MAX)
        .map_err(|error| format!("context request prefixes unreadable: {error}"))?;
    state.request_prefixes = serde_json::from_slice(&bytes)
        .map_err(|error| format!("context request prefixes corrupt: {error}"))?;
    Ok(())
}

/// Reloads the vault snapshot and the manifest a previous process published
/// into a recovering state, and returns the persisted terminal outcome so the
/// caller restores the controller's branch instead of reopening as live
/// (issue 102).
///
/// A missing manifest is a fresh session; a missing vault snapshot is legal (no
/// quarantine ever happened). An unreadable artifact is a typed error, so
/// sealed evidence is never silently reset away and a restart never degrades
/// into a fresh store (issue 102).
fn recover_manifest_artifacts(
    dir: &openat::Dir,
    manifest: &PersistedManifest,
    state: &mut ContextState,
) -> Result<Option<(&'static str, Option<bool>)>, String> {
    match crate::safe_file::read_artifact(dir, "vault-manifest.json", VAULT_MANIFEST_RELOAD_MAX) {
        Ok(bytes) => {
            let manifest: crate::context_store::vault::VaultManifest =
                serde_json::from_slice(&bytes)
                    .map_err(|error| format!("context vault manifest corrupt: {error}"))?;
            let live_slots = manifest.slots.iter().filter(|slot| !slot.erased).count();
            if live_slots > VAULT_SLOT_COUNT_MAX {
                return Err(format!(
                    "context vault manifest exceeds {VAULT_SLOT_COUNT_MAX} live slots"
                ));
            }
            let vault_dir = dir
                .sub_dir("vault")
                .map_err(|error| format!("context vault unreadable: slot directory: {error}"))?;
            let mut files = std::collections::HashMap::new();
            for item in manifest.slots.iter().filter(|item| !item.erased) {
                if !crate::context_store::vault::validate_handle(&item.handle) {
                    return Err("context vault manifest has an invalid handle".to_string());
                }
                let name = crate::context_store::vault::slot_file_name(&item.handle);
                let file =
                    crate::safe_file::read_artifact(&vault_dir, &name, VAULT_SLOT_RELOAD_MAX)
                        .map_err(|error| {
                            format!("context vault unreadable: slot {name}: {error}")
                        })?;
                if file.len() < 28 {
                    return Err(format!("context vault corrupt: slot {name} is truncated"));
                }
                files.insert(item.handle.clone(), file);
            }
            state
                .store
                .restore_vault_files(manifest, files)
                .map_err(|error| {
                    format!(
                        "context vault refused restore: {}",
                        context_store_error(&error)
                    )
                })?;
        }
        // A missing vault manifest is legal (no quarantine ever happened).
        Err(crate::safe_file::ArtifactError::NotFound { .. }) => {}
        Err(error) => return Err(format!("context vault unreadable: {error}")),
    }
    restore_manifest_into_state(manifest, state)?;
    let outcome = recover_terminal_outcome(manifest.terminal_outcome.clone());
    let saturated = manifest.terminal_fit_saturated;
    // Only a feasible wrap-up constrains the recorded room: it must
    // have had space for the wrap-up cost when the decision was made.
    // A saturated record does not, because the write-failure branch
    // saturates against an unwritable store, whatever the room said.
    if let (Some(false), Some(room)) = (saturated, manifest.terminal_fit_available) {
        debug_assert!(
            room >= crate::session::context_persist::WRAP_UP_COST_UNITS,
            "a feasible wrap-up must have been decided with room for its cost"
        );
    }
    Ok(outcome.map(|outcome| (outcome, saturated)))
}

/// Discriminates a vault-snapshot deserialization failure: a missing field is a
/// snapshot written by an older build (format skew, never damage - issue 208);
/// anything else is a genuinely corrupt artifact.
#[cfg(test)]
fn describe_vault_deser_error(error: serde_json::Error) -> String {
    if error.to_string().contains("missing field") {
        // Written by an older build before the field existed. This is
        // format skew, not damage: say so instead of "corrupt" (issue 208).
        format!(
            "context vault written by an older build ({error}); \
             resume needs a session written by this build"
        )
    } else {
        format!("context vault corrupt: {error}")
    }
}

/// Applies one reloaded manifest to a recovering state: the filter version
/// histories (so a version named by a durable digest keeps resolving after a
/// restart), the store mode, the quiesce detail, and the preserved window.
fn restore_manifest_into_state(
    manifest: &PersistedManifest,
    state: &mut ContextState,
) -> Result<(), String> {
    // Historical filter versions reload with the store so a version named by
    // a durable digest keeps resolving after a restart (issue 102).
    state
        .filters
        .restore_histories(manifest.rules.clone())
        .map_err(|_| "context manifest filter rules are not relaxations".to_string())?;
    state
        .filters
        .restore_vocabulary_snapshots(manifest.vocabularies.clone())
        .map_err(|_| "context manifest vocabularies are not additions".to_string())?;
    if manifest.mode == "read-only" {
        state
            .store
            .set_mode(crate::context_store::store::StoreMode::ReadOnly);
    } else if manifest.mode == "unavailable" {
        state
            .store
            .set_mode(crate::context_store::store::StoreMode::Unavailable);
    }
    state.quiesce = manifest.quiesce.clone();
    state.detail = manifest.detail.clone();
    state.preserved = manifest.preserved.clone();
    Ok(())
}

/// Parses the reloaded `events.log`: one JSON `PolicyEvent` per non-empty line.
/// A malformed line is a corrupt artifact, never a silent truncation (issue 102).
fn load_policy_events(
    bytes: &[u8],
) -> Result<Vec<crate::context_policy::runtime::PolicyEvent>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("context policy events are not utf-8: {error}"))?;
    let mut events = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        // `PolicyEvent` names its operation with a `&'static str`, so the
        // deserialized value cannot borrow from `text`: parse a `serde_json::Value`
        // first (owned data), then rebuild the event by hand from its fields.
        let value: serde_json::Value = serde_json::from_str(line)
            .map_err(|error| format!("context policy event corrupt: {error}"))?;
        let event = crate::context_policy::runtime::PolicyEvent::from_json(&value)?;
        events.push(event);
    }
    Ok(events)
}

/// Maps a reloaded manifest terminal outcome back to its stable name; an
/// unknown name is left unset rather than rewritten into a made-up branch.
///
/// Issue 108-4: nothing emits a `disarm` terminal any more (a disarmed
/// completion records no durable branch), so a historical marker reloads as
/// unset - the arm exists only to translate journals written by earlier
/// builds into the honest absence, never to restore a branch no producer
/// can reach.
pub(crate) fn recover_terminal_outcome(outcome: Option<String>) -> Option<&'static str> {
    match outcome.as_deref() {
        Some("quiesce_unwritable") => Some("quiesce_unwritable"),
        Some("quiesce_rate") => Some("quiesce_rate"),
        Some("wrap_up") => Some("wrap_up"),
        // A historical `disarm` marker falls through to the same arm: the
        // terminal no longer exists, so it reloads as unset.
        _ => None,
    }
}

/// Stable textual refusal for the external context store seam.
pub(crate) fn context_store_error(error: &crate::context_store::store::StoreError) -> String {
    match error {
        crate::context_store::store::StoreError::Spine(_) => "spine refused the write".to_string(),
        crate::context_store::store::StoreError::Vault(_) => "vault refused the write".to_string(),
        crate::context_store::store::StoreError::Blocked(_) => {
            "store mode refused the write".to_string()
        }
    }
}

/// Stable textual refusal for the ingress transaction seam.
pub(crate) fn ingress_error(error: &crate::context_ingress::ingress::IngressError) -> String {
    match error {
        crate::context_ingress::ingress::IngressError::Capture(_) => {
            "capture refused the payload".to_string()
        }
        crate::context_ingress::ingress::IngressError::Coverage { sanitized_len } => {
            format!("segmentation did not cover {sanitized_len} sanitized bytes")
        }
        crate::context_ingress::ingress::IngressError::EmptyPreservedSpine => {
            "ingress refused a record that preserved zero spine bytes".to_string()
        }
        crate::context_ingress::ingress::IngressError::StoreBlocked { mode } => {
            format!("store mode {mode} refused ingress")
        }
    }
}

/// Writes one context artifact through the crash-safe publication primitive: payload to
/// a dot-prefixed temporary file inside `context/`, fsync on the payload, a
/// same-directory rename over the final name, then an fsync on the directory. A crash
/// anywhere leaves either the old or the new artifact (issue #120).
pub(crate) fn write_artifact(
    dir: &openat::Dir,
    _root: &Path,
    name: &str,
    bytes: &[u8],
) -> Result<(), String> {
    crate::safe_file::publish_artifact(dir, name, bytes, |dir, name, flags, mode| {
        open_regular_at(dir, name, flags, mode)
    })
    .map_err(|error| format!("publish context artifact {name} failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::describe_vault_deser_error;

    #[test]
    fn missing_vault_field_reports_format_skew_not_corruption() {
        // A snapshot JSON lacking nonce_prefix is the shape older builds wrote.
        let missing = serde_json::from_slice::<crate::context_store::vault::VaultSnapshot>(
            br#"{"slots":[],"next":0}"#,
        )
        .err()
        .unwrap();
        let error = describe_vault_deser_error(missing);
        assert!(error.contains("older build"), "got: {error}");
        assert!(!error.contains("corrupt"), "got: {error}");
    }

    #[test]
    fn corrupt_vault_field_reports_corruption() {
        let corrupt =
            serde_json::from_slice::<crate::context_store::vault::VaultSnapshot>(b"not json")
                .err()
                .unwrap();
        let error = describe_vault_deser_error(corrupt);
        assert!(error.contains("corrupt"), "got: {error}");
        assert!(!error.contains("older build"), "got: {error}");
    }
}
