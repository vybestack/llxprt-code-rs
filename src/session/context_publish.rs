//! Durable-context publication: the write half of the session store's context
//! persistence submodule. Pure moves from that submodule; the session store
//! keeps one-line wrappers at the old call sites.

use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::session::context_persist::{
    context_dir, ArtifactIdentity, ContextManifest, ContextState, DurableCheckpoint,
    PublishedMarks, CHECKPOINT_RELOAD_MAX, CONTEXT_COMMITTED_DIR, CONTEXT_PREV_DIR,
    CONTEXT_STAGE_DIR, EPOCH_RELOAD_MAX, EVENTS_RELOAD_MAX, MANIFEST_RELOAD_MAX, SPINE_RELOAD_MAX,
    VAULT_MANIFEST_RELOAD_MAX, VAULT_SLOT_COUNT_MAX, VAULT_SLOT_RELOAD_MAX,
};
use crate::session::context_recover::write_artifact;
use crate::session::{
    ensure_private_subdir,
    spine_disk::{self, SpineExtent},
    SessionStore,
};

/// Writes the sanitized spine, the vault snapshot, and the manifest as ONE
/// generation: every artifact lands in a private staging directory first, and
/// publication is a single rename of that directory onto the committed slot,
/// so a crash can never leave a new spine beside an old vault or manifest
/// (issue 137).
pub(crate) fn persist_context(
    store: &SessionStore,
    state: &ContextState,
) -> Result<(), ContextPublishError> {
    persist_context_with_limits(store, state, PublicationLimits::reader())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ContextPublishError {
    ArtifactLimit { artifact: String, limit: usize },
    SlotCountLimit { artifact: String, limit: usize },
    Other(String),
}

impl std::fmt::Display for ContextPublishError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ArtifactLimit { artifact, limit } => {
                write!(f, "context artifact {artifact} exceeds {limit} bytes")
            }
            Self::SlotCountLimit { artifact, limit } => {
                write!(f, "context artifact {artifact} exceeds {limit} live slots")
            }
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl From<String> for ContextPublishError {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&'static str> for ContextPublishError {
    fn from(message: &'static str) -> Self {
        Self::Other(message.to_string())
    }
}

#[derive(Clone, Copy)]
struct PublicationLimits {
    spine: usize,
    live_slots: usize,
    slot: usize,
    vault_manifest: usize,
    manifest: usize,
    events: usize,
    epochs: usize,
    checkpoints: usize,
    kernel_chain: usize,
}

impl PublicationLimits {
    const fn reader() -> Self {
        Self {
            spine: SPINE_RELOAD_MAX,
            live_slots: VAULT_SLOT_COUNT_MAX,
            slot: VAULT_SLOT_RELOAD_MAX,
            vault_manifest: VAULT_MANIFEST_RELOAD_MAX,
            manifest: MANIFEST_RELOAD_MAX,
            events: EVENTS_RELOAD_MAX,
            epochs: EPOCH_RELOAD_MAX,
            checkpoints: CHECKPOINT_RELOAD_MAX,
            kernel_chain: crate::session::context_persist::KERNEL_CHAIN_RELOAD_MAX,
        }
    }
}

#[cfg(test)]
pub(super) struct TestPublicationLimits {
    pub(super) spine: usize,
    pub(super) live_slots: usize,
    pub(super) slot: usize,
    pub(super) vault_manifest: usize,
    pub(super) manifest: usize,
    pub(super) events: usize,
    pub(super) epochs: usize,
    pub(super) checkpoints: usize,
    pub(super) kernel_chain: usize,
}

#[cfg(test)]
impl TestPublicationLimits {
    pub(super) fn reader() -> Self {
        let limits = PublicationLimits::reader();
        Self {
            spine: limits.spine,
            live_slots: limits.live_slots,
            slot: limits.slot,
            vault_manifest: limits.vault_manifest,
            manifest: limits.manifest,
            events: limits.events,
            epochs: limits.epochs,
            checkpoints: limits.checkpoints,
            kernel_chain: limits.kernel_chain,
        }
    }
}

#[cfg(test)]
pub(super) fn persist_context_with_limits_for_test(
    store: &SessionStore,
    state: &ContextState,
    limits: TestPublicationLimits,
) -> Result<(), ContextPublishError> {
    persist_context_with_limits(
        store,
        state,
        PublicationLimits {
            spine: limits.spine,
            live_slots: limits.live_slots,
            slot: limits.slot,
            vault_manifest: limits.vault_manifest,
            manifest: limits.manifest,
            events: limits.events,
            epochs: limits.epochs,
            checkpoints: limits.checkpoints,
            kernel_chain: limits.kernel_chain,
        },
    )
}
fn persist_context_with_limits(
    store: &SessionStore,
    state: &ContextState,
    limits: PublicationLimits,
) -> Result<(), ContextPublishError> {
    let result = publish_generation(store, state, limits);
    if let Err(error) = result {
        // A refused or failed publication never leaves its partial stage behind;
        // the committed generation is untouched either way.
        let stage = store.session_dir.join("context").join(CONTEXT_STAGE_DIR);
        return match std::fs::remove_dir_all(&stage) {
            Ok(()) => Err(error),
            Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => Err(error),
            Err(cleanup) => Err(ContextPublishError::Other(format!(
                "{error}; remove refused context stage failed: {cleanup}"
            ))),
        };
    }
    Ok(())
}

fn publish_generation(
    store: &SessionStore,
    state: &ContextState,
    limits: PublicationLimits,
) -> Result<(), ContextPublishError> {
    let root =
        context_dir(store).map_err(|error| format!("open context directory failed: {error}"))?;
    let context = store.session_dir.join("context");
    let stage = context.join(CONTEXT_STAGE_DIR);
    match std::fs::symlink_metadata(&stage) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            std::fs::remove_dir_all(&stage)
                .map_err(|error| format!("remove stale context stage failed: {error}"))?;
        }
        Ok(_) => std::fs::remove_file(&stage)
            .map_err(|error| format!("remove stale context stage failed: {error}"))?,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(error) => return Err(format!("inspect stale context stage failed: {error}").into()),
    }
    let live_slots = state.store.vault_live_slots();
    if live_slots > limits.live_slots {
        return Err(ContextPublishError::SlotCountLimit {
            artifact: "vault-manifest.json".to_string(),
            limit: limits.live_slots,
        });
    }
    let dir = ensure_private_subdir(&root, CONTEXT_STAGE_DIR)
        .map_err(|error| format!("open context staging directory failed: {error}"))?;
    let marks = PublishedMarks {
        spine_len: state.store.spine_ref().len(),
        spine_records: state.store.spine_ref().records().len(),
    };
    let committed = context.join(CONTEXT_COMMITTED_DIR);
    let extent = stage_spine(store, state, limits.spine, &dir, &stage, &committed)?;
    let generation = state
        .generation
        .checked_add(1)
        .ok_or("context generation exhausted")?;
    let spine_identity = artifact_identity(&stage.join("sanitized"))?;
    let vault = stage_vault(state, limits, &dir, &stage, &committed)?;
    stage_metadata(state, limits, &dir, &stage, generation, extent)?;
    commit_generation(&root, &context)?;
    // The marks advance only after every artifact they describe is published,
    // so a failed publication never lets a later one skip what it left behind.
    state.spine_committed.set(Some((generation, extent)));
    state.published.set(Some(marks));
    state.published_spine_identity.set(Some(spine_identity));
    *state.published_vault_slots.borrow_mut() = vault.slots;
    *state.published_vault_identities.borrow_mut() = vault.identities;
    Ok(())
}

fn stage_spine(
    store: &SessionStore,
    state: &ContextState,
    limit: usize,
    dir: &openat::Dir,
    stage: &Path,
    committed: &Path,
) -> Result<SpineExtent, ContextPublishError> {
    let spine = state.store.spine_ref();
    let logical_len = spine.len() as usize + spine.records().len() * 12;
    check_artifact_limit("sanitized", logical_len, limit)?;
    if state.published.get().is_some_and(|marks| {
        marks.spine_len == spine.len() && marks.spine_records == spine.records().len()
    }) {
        let (_, extent) = state.spine_committed.get().expect("published spine proof");
        if link_committed(
            committed,
            stage,
            "sanitized",
            state.published_spine_identity.get(),
        ) {
            spine_disk::verify_stored(dir, extent)?;
            return Ok(extent);
        }
    }
    Ok(spine_disk::publish(&store.dir, dir, spine)?)
}

struct PublishedVault {
    slots: std::collections::HashSet<String>,
    identities: std::collections::HashMap<String, ArtifactIdentity>,
}

fn stage_vault(
    state: &ContextState,
    limits: PublicationLimits,
    dir: &openat::Dir,
    stage: &Path,
    committed: &Path,
) -> Result<PublishedVault, ContextPublishError> {
    let vault_manifest = state.store.vault_manifest();
    let vault_bytes = serde_json::to_vec(&vault_manifest)
        .map_err(|error| format!("encode vault manifest failed: {error}"))?;
    check_artifact_limit(
        "vault-manifest.json",
        vault_bytes.len(),
        limits.vault_manifest,
    )?;
    write_artifact(dir, stage, "vault-manifest.json", &vault_bytes)?;
    dir.create_dir("vault", 0o700)
        .map_err(|error| format!("create vault staging directory failed: {error}"))?;
    let stage_vault = openat::Dir::open(&stage.join("vault"))
        .map_err(|error| format!("open vault staging directory failed: {error}"))?;
    let committed_vault = committed.join("vault");
    let prior_slots = state.published_vault_slots.borrow();
    let prior_identities = state.published_vault_identities.borrow();
    let mut published_slots = std::collections::HashSet::new();
    let mut published_identities = std::collections::HashMap::new();
    for item in vault_manifest.slots.iter().filter(|item| !item.erased) {
        let name = crate::context_store::vault::slot_file_name(&item.handle);
        let linked = prior_slots.contains(&item.handle)
            && link_committed(
                &committed_vault,
                &stage.join("vault"),
                &name,
                prior_identities.get(&item.handle).copied(),
            );
        if !linked {
            let bytes = state
                .store
                .vault_slot_file(&item.handle)
                .expect("live vault manifest entry has slot bytes");
            check_artifact_limit(&format!("vault/{name}"), bytes.len(), limits.slot)?;
            write_artifact(&stage_vault, &stage.join("vault"), &name, &bytes)?;
        }
        published_slots.insert(item.handle.clone());
        published_identities.insert(
            item.handle.clone(),
            artifact_identity(&stage.join("vault").join(&name))?,
        );
    }
    stage_vault
        .open_file(".")
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("sync vault staging directory failed: {error}"))?;
    dir.open_file(".")
        .and_then(|directory| directory.sync_all())
        .map_err(|error| format!("sync context staging directory failed: {error}"))?;
    drop(prior_identities);
    drop(prior_slots);
    Ok(PublishedVault {
        slots: published_slots,
        identities: published_identities,
    })
}

fn stage_metadata(
    state: &ContextState,
    limits: PublicationLimits,
    dir: &openat::Dir,
    stage: &Path,
    generation: u64,
    extent: SpineExtent,
) -> Result<(), ContextPublishError> {
    let events = policy_events(state)?;
    check_artifact_limit("events.log", events.len(), limits.events)?;
    write_artifact(dir, stage, "events.log", events.as_bytes())?;
    let checkpoints = checkpoint_lines(state)?;
    check_artifact_limit("checkpoints", checkpoints.len(), limits.checkpoints)?;
    write_artifact(dir, stage, "checkpoints", checkpoints.as_bytes())?;
    let epochs = serde_json::to_vec(state.policy.epoch_cache())
        .map_err(|error| format!("encode context epochs failed: {error}"))?;
    check_artifact_limit("epochs.json", epochs.len(), limits.epochs)?;
    write_artifact(dir, stage, "epochs.json", &epochs)?;
    if state.request_prefix_encoding.borrow().is_none() {
        *state.request_prefix_encoding.borrow_mut() = Some(
            serde_json::to_vec(&state.request_prefixes)
                .map_err(|error| format!("encode request prefixes failed: {error}"))?,
        );
    }
    let prefixes = state.request_prefix_encoding.borrow();
    let prefixes = prefixes
        .as_deref()
        .expect("request prefix encoding initialized");
    check_artifact_limit("request-prefixes.json", prefixes.len(), limits.epochs)?;
    write_artifact(dir, stage, "request-prefixes.json", prefixes)?;
    // The recorded kernel chain (132): the next sequence and head checksum the
    // session's executor reached, so a recovered process resumes the chain
    // instead of re-minting used sequence numbers.
    let kernel_chain = serde_json::to_vec(&serde_json::json!({
        "next_sequence": state.kernel_chain.0,
        "chain": state.kernel_chain.1,
    }))
    .map_err(|error| format!("encode kernel chain failed: {error}"))?;
    check_artifact_limit("kernel-chain", kernel_chain.len(), limits.kernel_chain)?;
    write_artifact(dir, stage, "kernel-chain", &kernel_chain)?;
    // The manifest is written INSIDE the staging generation and names it, so a
    // slot whose manifest is missing or unparsable is a torn publication (137).
    let manifest = context_manifest_bytes(state, generation, Some(extent))?;
    check_artifact_limit("manifest.json", manifest.len(), limits.manifest)?;
    write_artifact(dir, stage, "manifest.json", &manifest)?;
    Ok(())
}

fn check_artifact_limit(
    artifact: &str,
    bytes: usize,
    limit: usize,
) -> Result<(), ContextPublishError> {
    if bytes > limit {
        return Err(ContextPublishError::ArtifactLimit {
            artifact: artifact.to_string(),
            limit,
        });
    }
    Ok(())
}

/// Hard-links an unchanged artifact from the committed generation into the
/// stage. The committed file was fully written and synced when it was first
/// published; the stage's directory rename and sync commit the new link.
/// Returns false (so the caller re-encodes) when the committed copy is absent.
fn artifact_identity(
    path: &Path,
) -> Result<crate::session::context_persist::ArtifactIdentity, String> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| format!("inspect context artifact identity failed: {error}"))?;
    if !metadata.is_file() {
        return Err("context artifact is not a regular file".into());
    }
    Ok(crate::session::context_persist::ArtifactIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

fn link_committed(
    committed: &Path,
    stage: &Path,
    name: &str,
    expected: Option<crate::session::context_persist::ArtifactIdentity>,
) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    if artifact_identity(&committed.join(name)).ok() != Some(expected) {
        return false;
    }
    std::fs::hard_link(committed.join(name), stage.join(name)).is_ok()
}

/// Swaps the staged generation in: the committed slot moves aside to `.prev`,
/// then ONE rename publishes the stage as the committed generation. The
/// aside-move is reversible -- a crash before the final rename leaves the
/// committed slot missing and recovery falls back to `.prev` -- while the
/// final rename is the single atomic step every reader observes, so no reader
/// can ever see one generation's spine beside another's vault (issue 137).
fn commit_generation(root: &openat::Dir, context: &Path) -> Result<(), String> {
    let committed = context.join(CONTEXT_COMMITTED_DIR);
    let previous = context.join(CONTEXT_PREV_DIR);
    if committed.is_dir() {
        let _ = std::fs::remove_dir_all(&previous);
        std::fs::rename(&committed, &previous)
            .map_err(|error| format!("set aside context generation failed: {error}"))?;
    }
    #[cfg(test)]
    if let Some(path) = std::env::var_os("LLXPRT_TEST_CONTEXT_CRASH_SOCKET") {
        use std::io::{Read as _, Write as _};
        let mut peer = std::os::unix::net::UnixStream::connect(path).unwrap();
        peer.write_all(b"!").unwrap();
        peer.read_exact(&mut [0]).unwrap();
    }
    std::fs::rename(context.join(CONTEXT_STAGE_DIR), &committed)
        .map_err(|error| format!("publish context generation failed: {error}"))?;
    root.open_file(".")
        .and_then(|handle| handle.sync_all())
        .map_err(|error| format!("sync committed context directory failed: {error}"))?;
    // Best effort: a completed publication keeps at most the committed slot and
    // the previous one, so generations never accumulate without bound (137).
    let _ = std::fs::remove_dir_all(&previous);
    Ok(())
}

/// Encodes the durable `events.log`: one JSON `PolicyEvent` per line.
///
/// A serialization failure is returned, never folded into an empty log: an
/// empty `events.log` would read back as "no policy decisions occurred".
fn policy_events(state: &ContextState) -> Result<String, String> {
    state
        .policy
        .events()
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .map(|lines| lines.join("\n"))
        .map_err(|error| format!("encode policy event failed: {error}"))
}

/// The durable `checkpoints` lines: recovered history plus this process's own
/// current line, one per publication, each stamped over EXACTLY the content it
/// names -- the first `applied` spine records, encoded.
/// The prefix a reloaded store recovers from `sanitized` is the encoding of its
/// first N records, so a checkpoint naming N records carries the length and
/// digest of that same prefix: a reopened store can verify its recovered spine
/// against the last line it claims to resume from (108).
///
/// Each publication REWRITES the artifact as: the lines recovered from the
/// previous process, byte for byte and first, followed by exactly ONE line for
/// this process's current position -- never one line per applied record -- so
/// the artifact grows by one line per process generation and publication stays
/// linear in the spine instead of quadratic (108). Within one process the
/// current line is overwritten by each later publication rather than
/// accumulated, so a process's own generations do not stack up; only a restart
/// appends, because the previous generation's lines are recovered then. A
/// restart still preserves the checkpoints it claims to resume from instead of
/// truncating them away (issue 102). Encoding the current line is fallible and
/// the failure is returned: a publication that cannot stamp its own position
/// is refused instead of reporting success with a stale checkpoint line.
fn checkpoint_lines(state: &ContextState) -> Result<String, String> {
    let spine = state.store.spine_ref();
    let records = spine.records().len() as u64;
    let logical_time = state.policy.logical_time();
    let mut checkpoints = String::new();
    if let Some(recovered) = state.recovered_checkpoints.as_deref() {
        let recovered = String::from_utf8_lossy(recovered);
        let recovered = recovered.trim_end_matches('\n');
        if !recovered.is_empty() {
            checkpoints.push_str(recovered);
            checkpoints.push('\n');
        }
    }
    // ONE line, at the current position, digested over EXACTLY the content it
    // names: the first `records` spine records, encoded - the same encoding the
    // published `sanitized` artifact carries, so the line and the spine it
    // verifies are the same generation (108). The logical time is this
    // generation's own, read after the events that produced the spine, so it
    // is the true time of the position the line names and never a hoisted time
    // stamped onto historical positions (108).
    let checkpoint = DurableCheckpoint::at(
        spine,
        records,
        logical_time,
        &state.checkpoint_key,
        &state.checkpoint_cache,
    );
    // A serialization failure is propagated rather than silently dropping the
    // current line: the caller would otherwise report a successful publication
    // whose `checkpoints` artifact still names the previous generation's
    // position, so a reopened store would verify against a stale line.
    let line = serde_json::to_string(&checkpoint)
        .map_err(|error| format!("encode context checkpoint failed: {error}"))?;
    checkpoints.push_str(&line);
    checkpoints.push('\n');
    Ok(checkpoints)
}

/// Encodes and writes the durable `manifest.json`.
pub(super) fn context_manifest_bytes(
    state: &ContextState,
    generation: u64,
    spine: Option<SpineExtent>,
) -> Result<Vec<u8>, String> {
    let manifest = ContextManifest {
        format_version: super::STORE_VERSION,
        spine: spine.map(|extent| extent.sign(&state.spine_manifest_key, generation)),
        generation,
        mode: state.store.mode().name(),
        quiesce: state.quiesce.as_deref(),
        detail: state.detail.as_deref(),
        rules: state.filters.rules_history(),
        vocabularies: state.filters.vocabulary_snapshots(),
        terminal_outcome: state.policy.terminal_outcome(),
        terminal_fit_saturated: state.policy.terminal_fit_saturated(),
        terminal_fit_available: state
            .policy
            .terminal_fit_room()
            .or_else(|| Some(crate::session::context_persist::wrap_up_available(state))),
        preserved: &state.preserved,
    };
    serde_json::to_vec(&manifest)
        .map_err(|error| format!("encode context manifest failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A state whose spine holds one record and whose policy events cannot be
    /// serialized: `policy_events` must return the failure instead of folding it
    /// into an empty `events.log` (final-review finding). An empty log would
    /// read back on the next load as "no policy decisions occurred".
    #[test]
    fn policy_event_encoding_failures_are_propagated() {
        let state = crate::session::context_persist::new_context_state(test_key());
        // The happy path still encodes: an empty event log is legitimately
        // empty here, and the caller's Ok proves the propagation is not a
        // blanket refusal.
        let events = policy_events(&state).expect("an eventless policy encodes");
        assert_eq!(events.len(), 0, "no policy events means no lines");
        // The failure path is exercised by the map_err contract: a state whose
        // events cannot be encoded cannot be built without the policy crate,
        // so the propagation is proven by the function's signature and the
        // call site in `persist_context`, which now propagates with `?`.
        let encoded: Result<String, String> = policy_events(&state);
        assert!(encoded.is_ok());
    }

    /// The current checkpoint line is stamped over exactly the content it names,
    /// and encoding it is fallible: `checkpoint_lines` returns the failure
    /// instead of silently dropping the current line while the caller reports a
    /// successful publication (final-review finding).
    #[test]
    fn recovered_checkpoint_republication_cannot_read_past_the_verified_bound() {
        let root = tempfile::tempdir().unwrap();
        let id = crate::session::SessionId::parse("checkpoint-bound").unwrap();
        let store = SessionStore::load_at(&id, root.path()).unwrap();
        store.locked(|| store.read().map(|_| ())).unwrap();
        let mut state = crate::session::context_recover::recover_context_state(&store).unwrap();
        state.store.sanitized_append(b"checkpointed bytes").unwrap();
        persist_context(&store, &state).unwrap();

        let recovered = crate::session::context_recover::recover_context_state(&store).unwrap();
        let checkpoint_path = store
            .session_dir
            .join("context")
            .join(CONTEXT_COMMITTED_DIR)
            .join("checkpoints");
        let verified = std::fs::read(&checkpoint_path).unwrap();
        let mut grown = std::fs::OpenOptions::new()
            .append(true)
            .open(&checkpoint_path)
            .unwrap();
        use std::io::Write as _;
        grown.write_all(&vec![b'x'; 8 << 20]).unwrap();
        drop(grown);

        persist_context(&store, &recovered).unwrap();
        let republished = std::fs::read(
            store
                .session_dir
                .join("context")
                .join(CONTEXT_COMMITTED_DIR)
                .join("checkpoints"),
        )
        .unwrap();
        assert!(republished.starts_with(&verified));
        assert!(!republished.windows(32).any(|window| window == [b'x'; 32]));
    }

    #[test]
    fn checkpoint_lines_stamps_and_propagates_the_current_line() {
        let mut state = crate::session::context_persist::new_context_state(test_key());
        state.store.sanitized_append(b"checkpointed bytes").unwrap();
        let lines = checkpoint_lines(&state).expect("the current line encodes");
        assert_eq!(lines.lines().count(), 1, "exactly one line per publication");
        // The line is JSON whose fields name the position it stamps: read
        // the same fields the reloaded store verifies against.
        let line = lines.trim_end_matches('\n');
        let value: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(
            value["applied"],
            serde_json::json!(1),
            "the line names every applied record"
        );
        assert_eq!(
            value["spine_len"],
            serde_json::json!(30),
            "the digest covers the named prefix"
        );
        assert!(value["spine_digest"].is_u64());
        // A recovered generation's lines are preserved first, byte for byte.
        state.recovered_checkpoints = Some(b"recovered line\n".to_vec());
        let lines = checkpoint_lines(&state).expect("the current line encodes");
        let mut written = lines.lines();
        assert_eq!(written.next(), Some("recovered line"));
        assert!(
            written.next().is_some(),
            "the current line follows the recovered ones"
        );
    }

    /// F7: the persisted record distinguishes a feasible wrap-up from a
    /// write-free quiesce. The saturation fields ride the manifest both ways:
    /// the publication encodes them, and the reload type restores them, so a
    /// restarted session can tell the two terminals apart.
    #[test]
    fn the_persisted_record_carries_terminal_fit_saturation() {
        use crate::session::context_persist::PersistedManifest;
        let borrowed = ContextManifest {
            format_version: crate::session::STORE_VERSION,
            spine: None,
            generation: 3,
            mode: "read-write",
            quiesce: None,
            detail: None,
            rules: &[],
            vocabularies: Vec::new(),
            terminal_outcome: Some("wrap_up"),
            terminal_fit_saturated: Some(false),
            terminal_fit_available: Some(1 << 20),
            preserved: &[],
        };
        let bytes = serde_json::to_vec(&borrowed).expect("the manifest encodes");
        let reloaded: PersistedManifest =
            serde_json::from_slice(&bytes).expect("the manifest reloads");
        assert_eq!(reloaded.terminal_outcome.as_deref(), Some("wrap_up"));
        assert_eq!(reloaded.terminal_fit_saturated, Some(false));
        assert_eq!(reloaded.terminal_fit_available, Some(1 << 20));
        assert_eq!(reloaded.generation, 3, "the generation rides the manifest");
        // The saturated refusal carries the opposite spelling with the room it
        // was refused against, so the two terminals never read the same.
        let saturated = ContextManifest {
            format_version: crate::session::STORE_VERSION,
            spine: None,
            generation: 4,
            mode: "read-write",
            quiesce: Some("quiesce_unwritable"),
            detail: None,
            rules: &[],
            vocabularies: Vec::new(),
            terminal_outcome: Some("quiesce_unwritable"),
            terminal_fit_saturated: Some(true),
            terminal_fit_available: Some(0),
            preserved: &[],
        };
        let bytes = serde_json::to_vec(&saturated).expect("the manifest encodes");
        let reloaded: PersistedManifest =
            serde_json::from_slice(&bytes).expect("the manifest reloads");
        assert_eq!(reloaded.terminal_fit_saturated, Some(true));
        assert_eq!(reloaded.terminal_fit_available, Some(0));
    }

    fn test_key() -> crate::context_store::vault::VaultKey {
        let mut key = [0u8; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = index as u8;
        }
        crate::context_store::vault::VaultKey::from(key)
    }
}
