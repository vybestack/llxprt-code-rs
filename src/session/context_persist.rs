//! Phase-2 context persistence: the bulk-result digest seam, the context-store
//! state it keeps, and the `context/` artifacts it publishes. This is the
//! phase-2 context persistence submodule of the session store: it lives under
//! `src/session/` so the session module owns the context-store coupling gate.

use std::cell::Cell;
use std::time::Instant;

use serde::Serialize;

use crate::context_ingress::filter::RuleVerdict;
use crate::context_ingress::ingress::{vault_placeholder, IngressPayload};
use crate::context_ingress::redactor::{RedactionOutcome, Redactor};
use crate::context_ingress::segment::segment;
use crate::context_kernel::canonical::digest;
use crate::session::{
    ensure_private_subdir, open_regular_at, RoundRecord, SessionStore, StoreError,
};

/// Tool results at or above this size are bulk evidence: they are digested before the
/// transcript is persisted, and the full bytes move to the context store and vault.
pub(crate) const BULK_RESULT_BYTES: usize = 1024;
/// Redaction work budget for one bulk-result ingress transaction.
pub(crate) const INGRESS_WORK_BUDGET: usize = 1 << 20;
/// Preserved spans retained for the envelope summary, newest last.
pub(crate) const PRESERVED_SPAN_LIMIT: usize = 64;
/// Preserved spans the compact CTXDIGEST record itself may carry. The full span set still
/// persists in `context/manifest.json`, so the record only needs enough to identify the
/// preserved evidence while staying far below the pre-send request budget.
pub(crate) const DIGEST_SPAN_LIMIT: usize = 4;
/// Byte budget for the preserved-span block of one compact CTXDIGEST record.
pub(crate) const DIGEST_SPAN_BYTES: usize = 1024;
/// Read bound for a reloaded sanitized spine (session slot cap).
pub(crate) const SPINE_RELOAD_MAX: usize = 32 << 20;
/// Maximum number of vault slots accepted from one manifest.
pub(crate) const VAULT_SLOT_COUNT_MAX: usize = 100_000;
/// Maximum raw nonce-plus-ciphertext bytes in one vault slot file.
pub(crate) const VAULT_SLOT_RELOAD_MAX: usize = 32 << 20;
/// Read bound for the compact vault metadata manifest.
pub(crate) const VAULT_MANIFEST_RELOAD_MAX: usize = 8 << 20;
/// Read bound for a reloaded context manifest.
pub(crate) const MANIFEST_RELOAD_MAX: usize = 1 << 20;
/// Read bound for a reloaded policy event log.
pub(crate) const EVENTS_RELOAD_MAX: usize = 8 << 20;
/// Read bound for reloaded epoch accounting and request-prefix metadata.
pub(crate) const EPOCH_RELOAD_MAX: usize = 8 << 20;
/// Read bound for reloaded durable checkpoint lines.
pub(crate) const CHECKPOINT_RELOAD_MAX: usize = 8 << 20;
/// Read bound for the recorded kernel-chain artifact.
pub(crate) const KERNEL_CHAIN_RELOAD_MAX: usize = 64;

/// The two projections of one bulk tool result, both derived from the SAME
/// successful ingress record (#66).
///
/// `live` is the sanitized admitted content the provider request carries and the
/// turn budget charges; `persisted` is the existing filter representation the
/// transcript, the checkpoint and the context store keep. Below the bulk
/// threshold the two are identical, so that behavior is unchanged.
///
/// `live` is released only by a successful `compact_tool_result` call, after the
/// ingress record was both admitted and published. A failure on that path
/// returns `Err` and constructs no projection at all, so this type never
/// substitutes a bounded placeholder for the live bytes. `DropBulk` is a
/// distinct filter verdict rather than a failure: it succeeds and yields the
/// same `CTXDROP v1` stub in both fields.
pub struct ToolResultProjection {
    /// Sanitized admitted content sent to the provider (the drop stub when the
    /// filter verdict is DropBulk, which stays a stub on both projections).
    pub live: String,
    /// Existing filter representation/digest recorded into the round.
    pub persisted: String,
}

impl ToolResultProjection {
    /// Below-threshold behavior: one string, both projections identical.
    fn verbatim(text: String) -> Self {
        Self {
            live: text.clone(),
            persisted: text,
        }
    }
}

/// Content-free by design: the live projection is exactly the payload the
/// persisted representation exists to keep out of logs and panics, so `Debug`
/// reports only the two lengths (#66).
impl std::fmt::Debug for ToolResultProjection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolResultProjection")
            .field("live", &self.live.len())
            .field("persisted", &self.persisted.len())
            .finish()
    }
}

/// Lazily opened phase-2 context store with its filter registry and quiesce state.
pub(crate) struct ContextState {
    pub(crate) store: crate::context_store::store::ContextStore,
    /// Generation this process recovered (0 for a fresh session or a
    /// pre-generation layout); the next publication commits `generation + 1`
    /// into the committed slot (issue 137).
    pub(crate) generation: u64,
    pub(crate) filters: crate::context_ingress::filter::FilterRegistry,
    pub(crate) quiesce: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) preserved: Vec<String>,
    pub(crate) policy: crate::context_policy::runtime::ProposalOnlyController,
    /// Region units already admitted this session (#121-c).
    pub(crate) region_admitted: u64,
    /// This session's fencing clock (issue 108-4): owned by the state, never
    /// a thread-local, so every writer sharing this state leases against the
    /// ONE ledger and `commit_fenced` compares against a clock that actually
    /// advances. Each admission acquires a strictly newer epoch, so a stale
    /// writer holding an older lease is fenced out.
    pub(crate) fencing_clock: crate::context_txn::executor::FencingClock,
    /// Recorded kernel chain the session's executor has reached: the next
    /// sequence it will assign and the head checksum of the prefix it resumes.
    /// Persisted and recovered so a restarted process continues the recorded
    /// chain instead of re-minting used sequence numbers (132).
    pub(crate) kernel_chain: (u64, crate::context_kernel::canonical::Digest),
    /// Durable checkpoint lines a previous process published, reloaded on
    /// recovery so a republished `checkpoints` artifact preserves them ahead
    /// of this generation's own line instead of truncating them away
    /// (issue 102 restart).
    pub(crate) recovered_checkpoints: Option<Vec<u8>>,
    pub(crate) request_prefixes: super::request_epoch::RequestPrefixes,
    /// Key for digests of sealed request-prefix segments kept in plaintext
    /// metadata, derived from the vault key; never persisted.
    pub(crate) prefix_digest_key: [u8; 32],
    /// What this process last committed for the two large artifacts, so an
    /// unchanged one is linked from the committed generation instead of being
    /// re-encoded. In memory only; a recovered state starts empty.
    pub(crate) published: std::cell::Cell<Option<PublishedMarks>>,
    pub(crate) checkpoint_cache: Cell<Option<(u64, u64, u64)>>,
    pub(crate) request_prefix_encoding: std::cell::RefCell<Option<Vec<u8>>>,
    /// Live vault slots present in the last committed generation, empty after recovery.
    pub(crate) published_vault_slots: std::cell::RefCell<std::collections::HashSet<String>>,
    pub(crate) published_spine_identity: Cell<Option<ArtifactIdentity>>,
    pub(crate) published_vault_identities:
        std::cell::RefCell<std::collections::HashMap<String, ArtifactIdentity>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ArtifactIdentity {
    pub(crate) device: u64,
    pub(crate) inode: u64,
}

/// Change markers of the large artifacts in the committed generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PublishedMarks {
    pub(crate) spine_len: u64,
    pub(crate) spine_records: usize,
}

/// Durable context-store facts the CLI envelope re-reads after the run.
#[derive(Serialize)]
pub(crate) struct ContextManifest<'a> {
    /// The generation this publication commits (issue 137): one more than the
    /// generation the process recovered, so a reopened store can tell its own
    /// generations apart and a torn slot fails validation.
    pub(crate) generation: u64,
    pub(crate) mode: &'a str,
    pub(crate) quiesce: Option<&'a str>,
    pub(crate) detail: Option<&'a str>,
    /// Every rule and vocabulary version the session adopted, oldest first.
    /// Reloaded after a restart so a historical version keeps resolving
    /// (issue #118).
    pub(crate) rules: &'a [crate::context_ingress::filter::FilterRules],
    pub(crate) vocabularies: Vec<crate::context_ingress::filter::VocabularySnapshot>,
    pub(crate) terminal_outcome: Option<&'a str>,
    /// Whether the accepted wrap-up saturated the terminal fit gate (108-4).
    pub(crate) terminal_fit_saturated: Option<bool>,
    /// Region units still free when the terminal was recorded (108-4).
    pub(crate) terminal_fit_available: Option<u64>,
    pub(crate) preserved: &'a [String],
}

/// Owned form of [`ContextManifest`] used when reloading it from disk.
#[derive(serde::Deserialize)]
pub(crate) struct PersistedManifest {
    /// Generation the previous process committed (issue 137). Absent on the
    /// layouts earlier builds wrote, so it defaults to generation 0 and those
    /// directories still reload exactly as they did before.
    #[serde(default)]
    pub(crate) generation: u64,
    pub(crate) mode: String,
    pub(crate) quiesce: Option<String>,
    pub(crate) detail: Option<String>,
    pub(crate) rules: Vec<crate::context_ingress::filter::FilterRules>,
    pub(crate) vocabularies: Vec<crate::context_ingress::filter::VocabularySnapshot>,
    /// Durable terminal outcome the previous process reached: recovery reads it
    /// back and restores the controller's terminal branch, so a restarted
    /// session resumes the branch it had recorded instead of reopening as live.
    pub(crate) terminal_outcome: Option<String>,
    /// Whether the accepted wrap-up saturated the terminal fit gate (108-4):
    /// `false` is a feasible wrap-up, `true` a fit-saturated quiesce; `None`
    /// when no terminal was recorded. Persisted so the two terminals stay
    /// distinguishable in the durable record after a restart.
    #[serde(default)]
    pub(crate) terminal_fit_saturated: Option<bool>,
    /// Region units still free when the terminal was recorded (108-4), the
    /// measured second half of the same distinction.
    #[serde(default)]
    pub(crate) terminal_fit_available: Option<u64>,
    #[serde(default)]
    pub(crate) preserved: Vec<String>,
}

/// One durable checkpoint line: what a crash-safe publication actually
/// recorded, so a reopened store can verify its recovered spine against the
/// checkpoint it claims to resume from.
///
/// The digest is computed over **exactly the content the line claims**: the
/// first `applied` spine records, encoded, which is the same prefix a reloaded
/// store recovers from those records. The old code stamped every line with the
/// digest and length of the whole final spine, so a line naming `applied = k`
/// carried a digest of content that did not exist at that checkpoint: the line
/// could not be verified against the state it describes (108).
#[derive(Serialize)]
pub(crate) struct DurableCheckpoint {
    /// Applied spine records at checkpoint time.
    pub(crate) applied: u64,
    /// Encoded byte length of the first `applied` spine records.
    pub(crate) spine_len: u64,
    /// Digest of the encoded first `applied` spine records.
    pub(crate) spine_digest: u64,
    /// Policy logical time that produced the checkpoint.
    pub(crate) logical_time: u64,
}

impl DurableCheckpoint {
    /// The checkpoint for `applied` records, digested over exactly the prefix
    /// the line names.
    pub(crate) fn at(
        spine: &crate::context_store::spine::Spine,
        applied: u64,
        logical_time: u64,
        cache: &Cell<Option<(u64, u64, u64)>>,
    ) -> Self {
        let (cached_applied, spine_len, spine_digest) = match cache.get() {
            Some((cached_applied, spine_len, spine_digest)) if cached_applied == applied => {
                (cached_applied, spine_len, spine_digest)
            }
            _ => {
                let covered = encoded_spine_prefix(spine, applied);
                let spine_len = covered.len() as u64;
                let spine_digest = crate::context_kernel::canonical::digest(&covered);
                cache.set(Some((applied, spine_len, spine_digest)));
                (applied, spine_len, spine_digest)
            }
        };
        Self {
            applied: cached_applied,
            spine_len,
            spine_digest,
            logical_time,
        }
    }
}

/// Encodes exactly the first `applied` spine records: the same content a
/// reloaded store recovers from that many records, so a checkpoint's
/// `spine_len` and `spine_digest` describe content that actually exists at the
/// checkpoint's position (108).
///
/// `applied` is clamped to the record count; the result is always the encoding
/// of a whole number of frames, never a partial frame.
pub(crate) fn encoded_spine_prefix(
    spine: &crate::context_store::spine::Spine,
    applied: u64,
) -> Vec<u8> {
    let records = spine.records();
    let applied = (applied as usize).min(records.len());
    let mut out = Vec::new();
    for record in records.iter().take(applied) {
        let bytes = spine.record_bytes(record);
        out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(bytes);
        out.extend_from_slice(&record.content_digest.to_le_bytes());
    }
    out
}

/// Draws one 64-bit word of OS entropy: the shared bounded `/dev/urandom` read
/// in `crate::context_store::vault::os_entropy_u64`, with no fallback of any
/// kind.
///
/// The read is exactly 8 bytes and any failure - a missing device, a short
/// read, an I/O error - is a hard failure (a panic, matching this module's
/// fail-fast style) rather than a degraded source such as a hashed counter or a
/// per-thread `RandomState`. The vault key is derived from this, so the
/// entropy behind a 256-bit AES key must be the OS's own, not one 128-bit seed
/// stretched by a hasher with no CSPRNG contract.
fn entropy_u64() -> u64 {
    crate::context_store::vault::os_entropy_u64()
}

/// The per-session vault key, stored as a private artifact beside the session
/// state. The key is drawn from the OS entropy pool once per session, is never
/// derived from a public seed or the session id, and never leaves the process
/// except through this 0600 artifact; restarts reopen the same key so sealed
/// vault slots stay readable while no other session can derive them (issue
/// #101; platform-keychain derivation stays a later phase).
pub(crate) fn ensure_vault_key(
    store: &SessionStore,
) -> Result<crate::context_store::vault::VaultKey, String> {
    const KEY_FILE: &str = "context-vault-key";
    const KEY_LEN: usize = 32;
    match crate::safe_file::read_artifact(&store.dir, KEY_FILE, KEY_LEN) {
        Ok(bytes) => {
            if bytes.len() != KEY_LEN {
                return Err(format!(
                    "context vault key artifact is {0} bytes, want {1}",
                    bytes.len(),
                    KEY_LEN
                ));
            }
            let key = crate::context_store::vault::VaultKey::from_slice(&bytes);
            Ok(*key)
        }
        // Only a genuine absence mints a key: classified by `ErrorKind` at
        // the open call site, never by matching the rendered message. Any
        // other failure (a symlinked name, EACCES, ENOTDIR, EMFILE) is a
        // typed error surfaced to the caller, so it can never mint a fresh
        // key over an unreadable artifact and destroy every sealed slot
        // (issue 102).
        Err(crate::safe_file::ArtifactError::NotFound { .. }) => {
            let mut key = [0u8; KEY_LEN];
            for chunk in key.chunks_mut(8) {
                chunk.copy_from_slice(&entropy_u64().to_le_bytes()[..chunk.len()]);
            }
            crate::safe_file::publish_artifact(&store.dir, KEY_FILE, &key, open_regular_at)
                .map_err(|error| format!("publish context vault key failed: {error}"))?;
            Ok(crate::context_store::vault::VaultKey::from(key))
        }
        Err(error) => Err(format!("context vault key artifact unreadable: {error}")),
    }
}

pub(crate) fn new_context_state(key: crate::context_store::vault::VaultKey) -> ContextState {
    let prefix_digest_key =
        super::keyed_digest::derive_key(key.as_slice(), b"llxprt request-prefix segment digest v1");
    ContextState {
        prefix_digest_key,
        store: crate::context_store::store::ContextStore::open(&key),
        generation: 0,
        filters: crate::context_ingress::filter::FilterRegistry::new(),
        quiesce: None,
        detail: None,
        preserved: Vec::new(),
        policy: crate::context_policy::runtime::ProposalOnlyController::default(),
        region_admitted: 0,
        fencing_clock: crate::context_txn::executor::FencingClock::new(),
        kernel_chain: (
            crate::context_kernel::events::FIRST_SEQUENCE,
            crate::context_kernel::events::GENESIS_CHECKSUM,
        ),
        recovered_checkpoints: None,
        request_prefixes: Default::default(),
        published: std::cell::Cell::new(None),
        checkpoint_cache: Cell::new(None),
        request_prefix_encoding: std::cell::RefCell::new(None),
        published_vault_slots: std::cell::RefCell::new(std::collections::HashSet::new()),
        published_spine_identity: Cell::new(None),
        published_vault_identities: std::cell::RefCell::new(std::collections::HashMap::new()),
    }
}

/// Builds the FRESH executor one admission runs on (issue 108-4).
///
/// A failed validate or commit leaves its executor `Aborted`, and the
/// executor refuses any further proposal from that state - so an executor
/// that survived across admissions would wedge every later admission after
/// ONE refused attempt (the F11 wedge). Each admission therefore builds its
/// own executor; the epoch is handed in, drawn from the session's fencing
/// clock, so a stale writer holding an older lease is still fenced out by
/// `commit_fenced`.
fn admission_executor(
    epoch: crate::context_txn::executor::Epoch,
    chain: (u64, crate::context_kernel::canonical::Digest),
    governed: u64,
    tool_declarations: usize,
) -> crate::context_txn::executor::Executor {
    use crate::context_txn::executor::Executor;
    // The executor resumes the recorded chain - the one the previous
    // admission of this process, or the previous process itself, reached - so
    // a recovered session never re-mints a sequence number the durable chain
    // already used (132).
    let mut executor = Executor::resuming(
        epoch,
        chain.0,
        chain.1,
        crate::context_kernel::legality::RenderContract::generous(1),
    );
    // Issue 105-4: the bound comes from the bound [`AccountingPort`], never from
    // the caller: the session executor is bound at construction to the
    // production port over the versioned margin table, the session's declared
    // tool surface, and the governed units the durable spine already holds.
    // `validate` then computes the bound and refuses a caller-invented one,
    // which is the only way a bulk admission reaches commit (AC 5.1).
    executor.bind_port(std::rc::Rc::new(
        crate::context_txn::bound_port::BoundPort::new(
            session_port_margins(),
            tool_declarations,
            governed,
        ),
    ));
    executor
}

/// Margin table the session's production port is bound over: V1 unchanged,
/// so the commit frame is charged exactly once by the port that owns every
/// margin (F1). The caller's claimed bound is built from the SAME table - the
/// effect bytes plus this frame - so the port's recomputation and the caller's
/// claim can only disagree when the caller invented a number, which is the
/// disagreement `validate` refuses.
fn session_port_margins() -> crate::context_txn::budget::Margins {
    crate::context_txn::budget::Margins::V1
}

/// Keeps the preserved-span window bounded across pre-entry compaction calls.
fn trim_preserved(state: &mut ContextState) {
    let drop = state.preserved.len().saturating_sub(PRESERVED_SPAN_LIMIT);
    state.preserved.drain(..drop);
}

/// Sequences one bulk admission through the fenced executor, so the
/// transaction core is the sole writer of governed state: the row is proposed
/// from the closed registry, snapshot and generate refuse a capability that has
/// not landed, validate enforces the fit and floor preconditions, and only a
/// committed compare-and-commit releases the effect (103).
///
/// Returns the parent version the admission committed against, so the store's
/// spine position and the executor's compare-and-commit stay in step.
fn sequence_admission(
    state: &mut ContextState,
    parent_version: u64,
    payload_bound: u64,
    effect_bytes: u64,
    effect: Option<crate::context_kernel::events::EventKind>,
    budget: &crate::context_txn::budget::Budget,
    floor: u64,
) -> Result<(), String> {
    use crate::context_txn::executor::CommitOutcome;
    // Region-wide admission accounting (121-c): the projected occupancy is
    // summed against the ceiling the executor is armed with, and only an
    // applied compare-and-commit moves the session's `region_admitted`.
    let epoch = state.fencing_clock.acquire();
    // The port is bound over the same algebra the caller's claim is built
    // from (effect bytes plus the V1 commit frame, no governed term and no
    // declared surface yet), so the disagreement `validate` checks stays a
    // real caller-invented-number test; the region total lives on the state,
    // and re-basing the claim on it is S1 (F2) territory, untouched here.
    let mut executor = admission_executor(epoch, state.kernel_chain, 0, 0);
    executor.arm_region_accounting(budget.commit_ceiling());
    executor
        .propose("admit-ingress", parent_version)
        .map_err(|error| executor_refusal(&error))?;
    executor
        .snapshot()
        .map_err(|error| executor_refusal(&error))?;
    executor
        .generate()
        .map_err(|error| executor_refusal(&error))?;
    executor
        .validate(payload_bound, budget, floor, 0, 0, effect_bytes)
        .map_err(|error| executor_refusal(&error))?;
    match executor.commit_fenced(parent_version, &state.fencing_clock, effect, payload_bound) {
        Ok(CommitOutcome::Applied) => {
            // Record the chain position this admission reached, so the next
            // admission - in this process or a recovered one - resumes the
            // recorded chain instead of restarting the total order (132).
            state.kernel_chain = executor.chain_head();
            // F2: the session total ACCUMULATES across admissions instead of
            // being overwritten by the last payload applied, so the region a
            // later admission projects against is every unit already admitted
            // plus this one.
            state.region_admitted = state.region_admitted.saturating_add(payload_bound);
            Ok(())
        }
        // The parent cannot move inside this call, so a rebase verdict would
        // mean the executor itself is inconsistent with its own proposal; it
        // is surfaced, never collapsed into a committed state (#121-a).
        Ok(CommitOutcome::RebaseNoOp) => {
            Err("executor reported a rebase no-op for an unmoved parent".to_string())
        }
        Err(error) => Err(executor_refusal(&error)),
    }
}

/// `B` bound of the admission region: the sum of the session slot cap
/// (`SPINE_RELOAD_MAX`) and the bulk work budget. Unit B (#121-c) enforces it
/// region-wide: every admission sums its projected occupancy (the units
/// already admitted plus this payload's bound) against `B - R - H`, so the
/// region cannot fill one payload at a time past the budget the reload bound
/// assumes.
const ADMISSION_REGION_BUDGET: u64 = (SPINE_RELOAD_MAX + INGRESS_WORK_BUDGET) as u64;
/// Reclamation reserve kept out of every admission: one bulk payload's worth.
const ADMISSION_RECLAMATION_RESERVE: u64 = 1 << 20;
/// Headroom the executor must leave free so reclamation can always run.
const ADMISSION_HEADROOM: u64 = 64 << 10;

mod refusal;
use refusal::executor_refusal;

/// The content-stable digest key for the bytes a bulk result carries.
///
/// The basis is the SANITIZED bytes, on every path that calls this: the
/// durable-append path (`ingest_bulk_committed`) digests the record's own
/// `payload.bytes`, and the in-memory fallback (`memory_digest`) digests the
/// same redacted output, so the content-addressed handle always names the
/// bytes the record itself carries and never the raw, unredacted input (issue
/// 131).
fn content_digest_handle(bytes: &[u8]) -> String {
    format!("content-{:016x}", digest(bytes))
}

/// Admits one bulk tool result, moving the full bytes through the fail-closed
/// ingress transaction into the spine and the vault, and returns the live and
/// persisted projections of that one record.
///
/// The persisted projection is a pure function of `(tool name, result bytes)`: the
/// handle is a content digest, never a vault slot handle, so a later
/// re-derivation of the same call produces byte-identical records and replay
/// comparisons stay exact.
fn ingest_bulk(
    state: &mut ContextState,
    tool: &str,
    bytes: &[u8],
) -> Result<ToolResultProjection, String> {
    let started = Instant::now();
    let pressure = normalized_pressure(bytes.len());
    let proposal = state.policy.propose_bulk(tool, bytes.len(), pressure);
    if proposal.admission == crate::context_policy::governor::Admission::Quiesce {
        state.policy.abort_bulk(proposal);
        return Err("policy governor quiesced before bulk admission".to_string());
    }
    let result = ingest_bulk_committed(state, tool, bytes);
    match result {
        Ok(record) => {
            let elapsed = started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
            // `complete_bulk` is compact-byte accounting, so it is charged the
            // PERSISTED projection: the compact record the store keeps, never the
            // larger live bytes the provider request carries.
            state.policy.complete_bulk(
                proposal,
                bytes,
                record.persisted.len(),
                normalized_pressure(record.persisted.len()),
                elapsed,
            );
            Ok(record)
        }
        Err(reason) => {
            state.policy.abort_bulk(proposal);
            Err(reason)
        }
    }
}

/// Runs one bulk-result ingestion through the store and renders the caller's
/// projections for it: the admitted payload, the filter verdict that rules the
/// persisted representation, and the sanitized bytes the live projection carries.
///
/// Every failure here is returned, never swallowed; the caller decides whether
/// the admission aborts the bulk proposal.
fn ingest_bulk_committed(
    state: &mut ContextState,
    tool: &str,
    bytes: &[u8],
) -> Result<ToolResultProjection, String> {
    use crate::context_ingress::capture::CaptureSource;
    use crate::context_ingress::ingress::IngressTxn;
    state
        .store
        .begin_state_advancing_turn()
        .map_err(|blocked| match blocked {
            crate::context_store::store::StoreBlocked::Mode { mode } => {
                format!("store mode {mode} refused the turn")
            }
        })?;
    // Parent version: the applied spine record count, so the executor's
    // compare-and-commit is anchored to the store position it commits against.
    let parent_version = state.store.index().len() as u64;
    // The port's input is the EFFECT size (F1): the payload bytes this
    // admission admits, which is the same quantity the bound port saw, so
    // the caller's claimed bound is compared against a bound recomputed from
    // the effect and never echoed back.
    let effect_bytes = bytes.len() as u64;
    // Bound: the effect plus the versioned commit frame the port charges.
    // The port owns every margin, so the frame is added here exactly once
    // and the claim the executor validates is the port's own algebra - a
    // caller-invented number disagrees with it and fails validation.
    let bound = effect_bytes + crate::context_txn::budget::Margins::V1.commit_frame;
    let budget = crate::context_txn::budget::Budget {
        b: ADMISSION_REGION_BUDGET,
        r: ADMISSION_RECLAMATION_RESERVE,
        h: ADMISSION_HEADROOM,
    };
    // The governed effect this commit releases: the executor is the sole
    // writer, so it appends and folds the `AdmitIngress` operation commit
    // itself, which is what keeps the legality gate running against the live
    // region instead of genesis (F3). The admission attributes to the session
    // scope, which the executor opens before the first admission; the
    // store-position parent still anchors the compare-and-commit below.
    let effect = crate::context_kernel::events::EventKind::OperationCommit {
        class: crate::context_kernel::events::OperationClass::AdmitIngress,
        subject: crate::context_txn::executor::SESSION_SCOPE,
        argument: effect_bytes,
    };
    sequence_admission(
        state,
        parent_version,
        bound,
        effect_bytes,
        Some(effect),
        &budget,
        bytes.len() as u64,
    )?;
    let mut txn = IngressTxn::new(bytes.len(), INGRESS_WORK_BUDGET);
    txn.capture(CaptureSource::ToolResult, bytes)
        .map_err(|error| ingress_error(&error))?;
    // The transaction's own exempt append (and vault reference on
    // quarantine) are the only durable results of this ingestion; the raw
    // input bytes are never written again (issue 128).
    let records = txn
        .commit(&mut state.store)
        .map_err(|error| ingress_error(&error))?;
    let record = records
        .first()
        .ok_or_else(|| "ingress committed no records".to_string())?;
    let spine = record
        .spine
        .as_ref()
        .ok_or_else(|| "ingress committed no sanitized record".to_string())?;
    // The content handle is digested over the SANITIZED bytes the record's
    // own `payload.bytes` carries, never over the raw input: the in-memory
    // fallback (`memory_digest`) derives it from the same basis, so the same
    // result compacted on either path resolves to one name (issue 131).
    let handle = content_digest_handle(&record.sanitized);
    let payload = IngressPayload {
        handle: spine.handle.clone(),
        ranges: vec![spine.range.clone()],
        bytes: record.sanitized.clone(),
        segments: record.segments.clone(),
    };
    // The verdict rules the persisted representation exactly as before (issue
    // 128): PassVerbatim keeps the sanitized bytes, DropBulk a drop stub, and
    // only Digest yields the CTXDIGEST substitution. The live projection is
    // the sanitized admitted content of that SAME record, so the provider sees
    // the evidence the spine now holds instead of only its handle (#66).
    Ok(verdict_projection(state, tool, &payload, &handle))
}

/// Renders the caller's two projections from the ONE committed ingress record
/// the payload carries, on the filter verdict that record was admitted under.
///
/// The verdict rules the persisted representation exactly as before (issue 128):
/// PassVerbatim keeps the sanitized bytes, DropBulk a drop stub, Digest the
/// CTXDIGEST substitution. The live projection is the sanitized admitted
/// content of that SAME record, so the provider sees the evidence the spine
/// now holds instead of only its handle - except DropBulk, whose stub stays a
/// stub on both projections (#66).
fn verdict_projection(
    state: &mut ContextState,
    tool: &str,
    payload: &IngressPayload,
    handle: &str,
) -> ToolResultProjection {
    match state
        .filters
        .verdict(tool, &payload.segments, payload.bytes.len())
    {
        RuleVerdict::PassVerbatim => {
            let verbatim = String::from_utf8_lossy(&payload.bytes).into_owned();
            ToolResultProjection {
                live: verbatim.clone(),
                persisted: verbatim,
            }
        }
        RuleVerdict::DropBulk => {
            let stub = format!(
                "CTXDROP v1 tool={tool} bytes={} handle={}\n",
                payload.bytes.len(),
                payload.handle
            );
            ToolResultProjection {
                live: stub.clone(),
                persisted: stub,
            }
        }
        RuleVerdict::Digest => {
            let digest = state.filters.digest(
                tool,
                &payload.handle,
                payload.ranges.clone(),
                &payload.bytes,
                &payload.segments,
            );
            let record = digest_record(state, tool, payload, handle, &digest);
            ToolResultProjection {
                live: String::from_utf8_lossy(&payload.bytes).into_owned(),
                persisted: record,
            }
        }
    }
}

fn normalized_pressure(bytes: usize) -> f64 {
    (bytes as f64 / BULK_RESULT_BYTES as f64).min(1.0)
}

/// The same record shape computed entirely in memory: no store, no vault, no artifacts.
///
/// Used when the store refuses the write, so a bulk result still never rides the
/// request list as raw bytes even though nothing was committed.
///
/// The bytes are sanitized first, on exactly the same terms as the append path: the
/// same redactor runs, a vault verdict produces the same byte-length-stable
/// placeholder, and the verdict, digest, and any verbatim return all consume only the
/// sanitized bytes. Nothing this function emits is derived from unsanitized content
/// (issue 130).
///
/// The verdict handling mirrors `ingest_bulk_committed` arm for arm, including
/// `DropBulk`: a dropped bulk result yields the same `CTXDROP v1` stub shape on
/// both paths, with the stub's `bytes` count being the sanitized length in each
/// case. Only the `handle` basis differs by construction — the durable path
/// names the spine handle, this path names a content digest — exactly as the
/// digest path already differs in `ranges` (issue 142).
fn memory_digest(state: &mut ContextState, tool: &str, bytes: &[u8]) -> String {
    let sanitized = sanitize_for_digest(bytes);
    let segments = segment(&sanitized);
    let handle = content_digest_handle(&sanitized);
    let payload = IngressPayload {
        handle: handle.clone(),
        ranges: Vec::new(),
        bytes: sanitized.clone(),
        segments: segments.clone(),
    };
    match state.filters.verdict(tool, &segments, sanitized.len()) {
        RuleVerdict::PassVerbatim => String::from_utf8_lossy(&sanitized).into_owned(),
        RuleVerdict::DropBulk => format!(
            "CTXDROP v1 tool={tool} bytes={} handle={handle}\n",
            sanitized.len()
        ),
        RuleVerdict::Digest => {
            let digest = state
                .filters
                .digest(tool, &handle, Vec::new(), &sanitized, &segments);
            digest_record(state, tool, &payload, &handle, &digest)
        }
    }
}

/// Redacts `bytes` for a store-free digest, or replaces them with the vault placeholder.
///
/// The durable append path gets this behavior from `IngressTxn`; this helper gives the
/// in-memory fallback the same treatment so the two paths cannot disagree about what the
/// caller is allowed to see (issue 130).
fn sanitize_for_digest(bytes: &[u8]) -> Vec<u8> {
    let redactor = Redactor::with_budget(INGRESS_WORK_BUDGET);
    match redactor.redact(bytes) {
        RedactionOutcome::Sanitized { bytes, .. } => bytes,
        RedactionOutcome::Vaulted { reason, byte_len } => vault_placeholder(reason, byte_len),
    }
}

/// Renders one CTXDIGEST v1 record and folds its preserved spans into the manifest state.
fn digest_record(
    state: &mut ContextState,
    tool: &str,
    payload: &IngressPayload,
    handle: &str,
    digest: &crate::context_ingress::filter::Digest,
) -> String {
    let mut record = format!(
        "CTXDIGEST v1 tool={tool} bytes={} class={} rule={} vocab={} handle={handle}\n",
        payload.bytes.len(),
        digest.class.name(),
        digest.rule_version,
        digest.vocabulary_version,
    );
    // Bounded span block: a pure function of the digest and the bytes, so re-derivation
    // (checkpoint vs finalize) still renders byte-identical records. The first spans are
    // kept whole until the byte budget cuts a span, which keeps every carried span exact
    // (never a partial line) while the full set stays durable in `context/manifest.json`.
    let mut budget = DIGEST_SPAN_BYTES;
    let mut carried = 0usize;
    for span in digest.preserved.iter() {
        if carried >= DIGEST_SPAN_LIMIT {
            break;
        }
        let text = String::from_utf8_lossy(&payload.bytes[span.span.clone()]).into_owned();
        // Every carried span, including the first, must fit the record byte
        // budget; a span larger than the whole budget is never carried (issue
        // #117).
        if text.len() > budget {
            break;
        }
        budget = budget.saturating_sub(text.len());
        carried += 1;
        record.push_str(&text);
        record.push('\n');
    }
    let elided = digest.preserved.len().saturating_sub(carried);
    if elided > 0 {
        record.push_str(&format!("preserved_spans_elided={elided}\n"));
    }
    if !digest.summary.is_empty() {
        state
            .preserved
            .push(String::from_utf8_lossy(&digest.summary).into_owned());
    }
    // The record names the floor its verdict used (issue 125). The re-fetch instruction
    // is meaningful only for file-backed tools whose bytes a later read_file window can
    // actually recover: a digested shell or directory result has no path to re-read, and
    // an unexecutable instruction sends the model hunting for a nonexistent file. Still
    // a pure function of (tool, floor), so the durable and the re-derived records stay
    // byte-identical (issue 125 cycle 2).
    let floor = state.filters.rules().size_floor;
    record.push_str(&format!("floor={floor}\n"));
    if matches!(tool, "read_file" | "search_file_content") {
        record.push_str(&crate::tools::read_window::digest_re_fetch_line(floor));
        record.push('\n');
    }
    record
}

/// Drops the transient provider projection from a store-side transcript clone.
/// Replacing rather than clearing each `String` releases the payload allocation.
fn release_live_payloads(rounds: &mut [RoundRecord]) {
    for call in rounds.iter_mut().flat_map(|round| round.calls.iter_mut()) {
        call.result_live = String::new();
    }
}

/// Replaces every bulk tool result's PERSISTED projection with a deterministic
/// compact record after moving the full bytes through the fail-closed ingress
/// transaction into the spine and the vault.
///
/// Results already compacted pre-entry are strictly below the bulk threshold and
/// are skipped, so the checkpoint seam never digests the same bytes twice (119).
/// The live projection is left untouched: it is what the provider already saw,
/// and the checkpoint digest is derived from the persisted representation only
/// (#66).
fn digest_bulk_results(state: &mut ContextState, rounds: &mut [RoundRecord]) -> Result<(), String> {
    // Strictly below the threshold skips the seam: a result of exactly
    // `BULK_RESULT_BYTES` is bulk evidence at-or-above, so it must be
    // digested like any other bulk result. This is the same at-or-above
    // comparison the filter verdict uses (`total >= rules.size_floor`),
    // so the checkpoint seam and the filter can never disagree about the
    // boundary (119).
    for round in rounds.iter_mut() {
        for call in round.calls.iter_mut() {
            let bytes = call.result.as_bytes();
            if bytes.len() < BULK_RESULT_BYTES {
                continue;
            }
            let projection = ingest_bulk(state, &call.name, bytes)?;
            call.result = projection.persisted;
        }
    }
    trim_preserved(state);
    Ok(())
}

/// Digests bulk tool results and persists the phase-2 context artifacts, returning
/// the transcript the session log should store.
///
/// The store must be writable and the artifacts must land before the session
/// log may record completion: an unavailable store blocks advancement instead
/// of being swallowed into a quiesce marker (issue #106). The run still
/// records its quiesce marker beside the session so an operator can read it.
pub(crate) fn finalize_context(store: &SessionStore) -> Result<(), StoreError> {
    let mut guard = store
        .context
        .lock()
        .map_err(|_| StoreError::Lock("context store lock poisoned".into()))?;
    let Some(state) = guard.as_mut() else {
        return Ok(());
    };
    // #107-2/#107-3: wrap-up is gated on a measured fit (the wrap-up cost
    // against the room the region still has) and on the store's own mode,
    // which is the writability signal the write path already exposes.
    let writable = state.store.mode().writable();
    state
        .policy
        .wrap_up(WRAP_UP_COST_UNITS, wrap_up_available(state), writable);
    if let Err(reason) = persist_context(store, state) {
        state.quiesce = Some("quiesce_unwritable".to_string());
        state.detail = Some(reason.clone());
        record_quiesce_manifest(store, state);
        record_quiesce_fallback(store, state);
        return Err(StoreError::Invalid(format!(
            "context store unwritable, refusing to record completion: {reason}"
        )));
    }
    // #135: a quiesced policy blocks completion even when the artifacts could
    // still land - the quiesce marker is recorded beside the session so an
    // operator can read why. A rate quiesce that wrap_up superseded is not a
    // terminal here (the policy holds `wrap_up`), so this reads the policy,
    // never the session-side flag.
    if matches!(
        state.policy.terminal_outcome(),
        Some("quiesce_rate") | Some("quiesce_unwritable")
    ) {
        let outcome = state
            .policy
            .terminal_outcome()
            .unwrap_or("quiesce_unwritable");
        state.quiesce = Some(outcome.to_string());
        state.detail = Some("wrap-up refused by the context policy".to_string());
        record_quiesce_manifest(store, state);
        record_quiesce_fallback(store, state);
        return Err(StoreError::Invalid(format!(
            "context policy quiesced ({outcome}), refusing to record completion"
        )));
    }
    Ok(())
}

/// Wrap-up work budget, in the region's budget units: the artifacts one
/// publication writes plus the manifest. It is the measured number
/// `terminal_reserve` is fed (#107-2).
pub(crate) const WRAP_UP_COST_UNITS: u64 = 64 << 10;
/// Region units still free for a wrap-up: the admission budget net of what
/// this session already admitted (#107-2, #107-4).
pub(crate) fn wrap_up_available(state: &ContextState) -> u64 {
    ADMISSION_REGION_BUDGET.saturating_sub(state.region_admitted)
}

pub(crate) fn context_exchange(
    store: &SessionStore,
    rounds: &[RoundRecord],
) -> Result<Vec<RoundRecord>, StoreError> {
    let mut guard = store
        .context
        .lock()
        .map_err(|_| StoreError::Lock("context store lock poisoned".into()))?;
    if guard.is_none() {
        // Restart recovery: reopen the durable artifacts of the previous
        // process instead of silently starting from an empty store. A corrupt
        // artifact fails the exchange rather than degrading into a rewritten
        // history (issue #120).
        match recover_context_state(store) {
            Ok(state) => *guard = Some(state),
            Err(reason) => return Err(StoreError::Invalid(format!("context recovery: {reason}"))),
        }
    }
    let state = guard
        .as_mut()
        .ok_or_else(|| StoreError::Lock("context store missing".into()))?;
    let mut transformed = rounds.to_vec();
    if let Err(reason) = digest_bulk_results(state, &mut transformed) {
        // The honest split: a rate quiesce carries the rate spelling, an
        // ingress or store failure keeps the unwritable one.
        state.quiesce = Some(
            state
                .policy
                .terminal_outcome()
                .unwrap_or("quiesce_unwritable")
                .to_string(),
        );
        state.detail = Some(reason.clone());
        // A blocked admission is an integrity failure: the bulk bytes never
        // entered the store, so the session must not advance (issue #106).
        return Err(StoreError::Invalid(reason));
    }
    // This clone is exclusively the store-side transcript.  The agent retains
    // `rounds` and its live projections for the next provider request and
    // forced-summary charging, but no resident SessionState may retain those
    // payload allocations.  Do this for every call, not only calls the digest
    // pass changed: pre-compacted and below-threshold calls also carry a live
    // projection that must not survive checkpoint/finalize/fail publication.
    release_live_payloads(&mut transformed);
    if let Err(reason) = persist_context(store, state) {
        state.quiesce = Some("quiesce_unwritable".to_string());
        state.detail = Some(reason.clone());
        record_quiesce_manifest(store, state);
        // Persistence failed: the context state that produced this transcript is
        // not durable, so the session must not record advancement (issue #106).
        return Err(StoreError::Invalid(reason));
    }
    Ok(transformed)
}

/// Compacts one tool result before it is recorded into the round, returning the
/// live and persisted projections of the SAME ingress record (#66).
///
/// Bulk results are admitted here, ahead of the request list, so the full bytes
/// move into the spine and the vault before anything is sent. Results strictly
/// below the bulk threshold are returned unchanged in both projections and touch
/// no store state; a result exactly at the threshold is bulk evidence and is
/// admitted (119).
///
/// In a genuinely store-free (`Unavailable`) context-store mode, compaction
/// remains in memory; otherwise ingress, recovery, locking, and
/// artifact-persistence failures are returned so the caller fails the turn
/// rather than recording an undurable result. A failed turn never releases the
/// live bytes: every failure arm returns `Err` and no projection escapes.
pub fn compact_tool_result(
    store: &SessionStore,
    tool: &str,
    result: &str,
) -> Result<ToolResultProjection, StoreError> {
    // Strictly below the threshold skips the seam: a result of exactly
    // `BULK_RESULT_BYTES` is bulk evidence at-or-above, so the pre-entry seam
    // digests it like any other bulk result. What the request list then carries
    // is the admitted sanitized live projection of that record, not unsanitized
    // bulk bytes; the bounded digest record is the durable representation the
    // transcript retains. This is the same at-or-above comparison the filter
    // verdict uses (`total >= rules.size_floor`) and the checkpoint seam, so all
    // three agree on the boundary (119).
    if result.len() < BULK_RESULT_BYTES {
        return Ok(ToolResultProjection::verbatim(result.to_string()));
    }
    let mut guard = store
        .context
        .lock()
        .map_err(|_| StoreError::Lock("context store lock poisoned".into()))?;
    if guard.is_none() {
        *guard = Some(recover_context_state(store).map_err(StoreError::Invalid)?);
    }
    let state = guard
        .as_mut()
        .ok_or_else(|| StoreError::Lock("context store missing".into()))?;
    if !state.store.mode().writable() {
        // `Unavailable` is the explicit memory-only configuration. `ReadOnly`
        // is a present durable store and must fail rather than silently fall back.
        if matches!(
            state.store.mode(),
            crate::context_store::store::StoreMode::Unavailable
        ) {
            // Store-free mode has nothing to publish, so the in-memory record is
            // the same bounded content in both projections (#66).
            return Ok(ToolResultProjection::verbatim(memory_digest(
                state,
                tool,
                result.as_bytes(),
            )));
        }
        return Err(StoreError::Invalid(format!(
            "context store mode {} refused the turn",
            state.store.mode().name()
        )));
    }
    let record = ingest_bulk(state, tool, result.as_bytes()).map_err(StoreError::Invalid)?;
    persist_context(store, state).map_err(StoreError::Invalid)?;
    trim_preserved(state);
    Ok(record)
}

impl SessionStore {
    /// Reads one bounded deterministic page from the sanitized context spine.
    pub fn context_read_page(
        &self,
        range: std::ops::Range<u64>,
        limit: usize,
    ) -> Result<crate::context_store::spine::Page, String> {
        read_context_page(self, range, limit)
    }
}

/// Bounded deterministic range read-back for the minimum management floor.
pub fn read_context_page(
    store: &SessionStore,
    range: std::ops::Range<u64>,
    limit: usize,
) -> Result<crate::context_store::spine::Page, String> {
    if limit == 0 {
        return Err("context read limit must be positive".to_string());
    }
    let guard = store
        .context
        .lock()
        .map_err(|_| "context store lock poisoned".to_string())?;
    let state = guard
        .as_ref()
        .ok_or_else(|| "context store is not initialized".to_string())?;
    state
        .store
        .read_page(range, limit)
        .map_err(|error| context_store_error(&error))
}

/// Best-effort quiesce marker beside the session, readable when only `context/` was
/// made unwritable. Same shape as `context/manifest.json`, so the envelope re-read
/// parses either location.
pub(crate) fn record_quiesce_fallback(store: &SessionStore, state: &ContextState) {
    let manifest = ContextManifest {
        generation: state.generation,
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
            .or_else(|| Some(wrap_up_available(state))),
        preserved: &state.preserved,
    };
    let Ok(bytes) = serde_json::to_vec(&manifest) else {
        return;
    };
    let _ = std::fs::write(store.session_dir.join("context-quiesce.json"), &bytes);
}

/// Staging slot of the generation layout (issue 137): every artifact of one
/// publication lands here first, and the directory is renamed onto the
/// committed slot as the single atomic step of the publication.
pub(crate) const CONTEXT_STAGE_DIR: &str = ".stage";
/// The committed slot: the only generation a recovering process reads.
pub(crate) const CONTEXT_COMMITTED_DIR: &str = "committed";
/// The previous generation, held aside by the slot rotation until the
/// publication completes; recovery falls back to it when the committed slot
/// is torn.
pub(crate) const CONTEXT_PREV_DIR: &str = ".prev";

/// Opens (or creates) the private `context` subdirectory of the session.
///
/// An existing directory is never re-chmodded: an operator or harness that made the
/// store unwritable on purpose must observe the quiesce path, not be repaired past.
pub(crate) fn context_dir(store: &SessionStore) -> Result<openat::Dir, StoreError> {
    if let Ok(dir) = store.dir.sub_dir("context") {
        return Ok(dir);
    }
    ensure_private_subdir(&store.dir, "context")
}

/// Best-effort in-place manifest update when an atomic replace is impossible.
pub(crate) fn record_quiesce_manifest(store: &SessionStore, state: &ContextState) {
    let manifest = ContextManifest {
        generation: state.generation,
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
            .or_else(|| Some(wrap_up_available(state))),
        preserved: &state.preserved,
    };
    let Ok(bytes) = serde_json::to_vec(&manifest) else {
        return;
    };
    let Ok(dir) = context_dir(store) else {
        return;
    };
    // The update targets the generation a reader opens (137): the committed
    // slot when the store publishes generations, else the flat directory.
    let dir = dir.sub_dir(CONTEXT_COMMITTED_DIR).unwrap_or(dir);
    let Ok(mut file) = open_regular_at(
        &dir,
        "manifest.json",
        libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC,
        0o600,
    ) else {
        return;
    };
    use std::io::Write as _;
    let _ = file.write_all(&bytes);
    let _ = file.sync_all();
}

/// One-line wrappers so the session store keeps its old call sites while the
/// reload and publication halves live in their own modules.
pub(crate) fn persist_context(store: &SessionStore, state: &ContextState) -> Result<(), String> {
    crate::session::context_publish::persist_context(store, state)
        .map_err(|error| error.to_string())
}

pub(crate) fn recover_context_state(store: &SessionStore) -> Result<ContextState, String> {
    crate::session::context_recover::recover_context_state(store)
}

pub(crate) use crate::session::context_recover::{context_store_error, ingress_error};

#[cfg(test)]
mod kernel_chain_tests {
    use super::*;

    fn admission_effect(bytes: u64) -> crate::context_kernel::events::EventKind {
        crate::context_kernel::events::EventKind::OperationCommit {
            class: crate::context_kernel::events::OperationClass::AdmitIngress,
            subject: crate::context_txn::executor::SESSION_SCOPE,
            argument: bytes,
        }
    }

    fn admission_budget() -> crate::context_txn::budget::Budget {
        crate::context_txn::budget::Budget {
            b: ADMISSION_REGION_BUDGET,
            r: ADMISSION_RECLAMATION_RESERVE,
            h: ADMISSION_HEADROOM,
        }
    }

    /// One admission through the production sequencing path: the same
    /// `sequence_admission` seam `ingest_bulk_committed` drives.
    fn admit(state: &mut ContextState, bytes: u64) {
        let parent_version = state.store.index().len() as u64;
        let bound = bytes + crate::context_txn::budget::Margins::V1.commit_frame;
        sequence_admission(
            state,
            parent_version,
            bound,
            bytes,
            Some(admission_effect(bytes)),
            &admission_budget(),
            bytes,
        )
        .expect("the admission commits");
    }

    /// GREEN (132): the production admission path records the kernel chain it
    /// reaches, and a process that reopens the recorded chain - what recovery
    /// hands a restarted session - continues it instead of re-minting used
    /// sequence numbers from genesis.
    #[test]
    fn recovery_resumes_recorded_sequence_in_production_path() {
        let mut first = new_context_state([0u8; 32].into());
        assert_eq!(
            first.kernel_chain.0,
            crate::context_kernel::events::FIRST_SEQUENCE,
            "a fresh session starts at genesis"
        );
        admit(&mut first, 8);
        let (next, checksum) = first.kernel_chain;
        assert!(
            next > crate::context_kernel::events::FIRST_SEQUENCE,
            "the first admission advanced the recorded chain"
        );
        assert_ne!(
            checksum,
            crate::context_kernel::events::GENESIS_CHECKSUM,
            "the recorded chain commits to the appended events"
        );

        // Recovery: the next process reopens the recorded chain (issue 132).
        let mut recovered = new_context_state([0u8; 32].into());
        recovered.kernel_chain = (next, checksum);
        admit(&mut recovered, 8);
        assert!(
            recovered.kernel_chain.0 > next,
            "the recovered process continues the recorded chain"
        );
        assert_ne!(
            recovered.kernel_chain.1, checksum,
            "the recovered process chains onto the recorded head"
        );
    }
}
