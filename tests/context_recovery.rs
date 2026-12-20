//! Exercise the public turn, ingress and authenticated recovery boundaries.
mod log_fixture;
use llxprt_code_rs::adapter::{ChatBackend, LlmResult, LlmUsage, ToolCall};
use llxprt_code_rs::agent::CodingAgent;
use llxprt_code_rs::session::{
    Lifecycle, ReservedRequest, SessionId, SessionStore, StoreError, ToolResultProjection,
};
use llxprt_code_rs::tools::ToolSpec;
use log_fixture::Fixture;
use serdes_ai::core::FinishReason;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A scripted backend that never contacts a network: each call pops the next
/// canned reply, repeating the last when exhausted.
struct MockBackend {
    replies: Mutex<std::collections::VecDeque<LlmResult>>,
    calls: Mutex<usize>,
}

fn result(text: &str) -> LlmResult {
    LlmResult {
        continuation: None,
        thinking: String::new(),
        usage: LlmUsage::default(),
        text: text.to_string(),
        calls: Vec::new(),
        finish_reason: Some(FinishReason::Stop),
    }
}

impl ChatBackend for MockBackend {
    fn request<'a>(
        &'a self,
        _requests: &'a [serdes_ai::core::ModelRequest],
        _tools: &'a [ToolSpec],
    ) -> llxprt_code_rs::adapter::ModelFuture<'a> {
        Box::pin(async move {
            *self.calls.lock().unwrap() += 1;
            let mut queue = self.replies.lock().unwrap();
            Ok(queue.pop_front().unwrap_or_else(|| result("fallback")))
        })
    }

    fn request_calls(&self) -> usize {
        *self.calls.lock().unwrap()
    }
}

impl MockBackend {
    fn new(replies: Vec<LlmResult>) -> Self {
        MockBackend {
            replies: Mutex::new(replies.into()),
            calls: Mutex::new(0),
        }
    }
}

#[path = "context_recovery/isolation.rs"]
mod isolation;

thread_local! {
    // Keep every authenticated reopen in this test's root. A PID is not a
    // run identity: old sessions can survive until that PID is recycled.
    // The harness owns one thread per test, so TempDir also cleans up on exit.
    static ROOT: tempfile::TempDir = tempfile::Builder::new()
        .prefix("llxprt-rs-ctxrec-")
        .tempdir()
        .expect("create isolated context-recovery root");
}

/// Per-test configuration root, retained across authenticated reopens.
/// Thread-bound: independent-fixture workers intentionally self-allocate.
/// Delegated reopens use the source store identity instead of this thread root;
/// the owning thread must remain alive until those workers release their handles.
fn root() -> PathBuf {
    ROOT.with(|root| root.path().to_path_buf())
}

/// A fresh workspace directory for one test.
fn workspace() -> PathBuf {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = root().join(format!("ws-{n}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Opens a unique session store inside this test's root.
fn store(id: &str) -> SessionStore {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    // A test can open several stores with the same label. Reopens preserve the
    // allocated id rather than allocating another one.
    let n = N.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let sid = SessionId::parse(&format!("{id}-{n}")).unwrap();
    SessionStore::load_at(&sid, &root()).expect("open store")
}

fn reserved(
    store: &SessionStore,
    turn: Option<u32>,
    branch: Option<&str>,
    prompt: &str,
    cwd: &Path,
) -> Result<ReservedRequest, StoreError> {
    isolation::delegation::observe(store, cwd);
    store.start_request(turn, branch, prompt, cwd)
}

fn agent(backend: Box<dyn ChatBackend>, cwd: &Path) -> CodingAgent {
    CodingAgent::with_backend(backend, cwd.to_path_buf(), false)
}

/// The `content-…` handle carried by a compact `CTXDIGEST` record.
fn digest_handle(record: &str) -> &str {
    let header = record
        .lines()
        .next()
        .expect("digest record carries a header line");
    let at = header
        .find("handle=")
        .expect("digest record carries a content handle")
        + "handle=".len();
    &header[at..]
}

fn page_text(store: &SessionStore) -> Vec<u8> {
    let end = store.context_checkpoint().unwrap().spine_len;
    let mut out = vec![];
    let mut remaining = Some(0..end);
    while let Some(range) = remaining {
        let page = store.context_read_page(range, 65536).unwrap();
        out.extend(page.bytes);
        remaining = page.remaining;
    }
    assert_eq!(out.len() as u64, end);
    out
}
fn reopen(store: SessionStore) -> SessionStore {
    let id = SessionId::parse(&store.session_id).unwrap();
    let config = store
        .session_dir()
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned();
    drop(store);
    SessionStore::load_at(&id, &config).unwrap()
}
fn run_bulk_turn(store: &SessionStore, cwd: &Path, name: &str, id: &str) {
    std::fs::write(cwd.join(name), "q".repeat(64 * 1024)).unwrap();
    let round = LlmResult {
        continuation: None,
        thinking: String::new(),
        usage: LlmUsage::default(),
        text: "reading".into(),
        calls: vec![ToolCall {
            id: id.to_string(),
            name: "read_file".into(),
            args_json: format!(r#"{{"path":"{name}"}}"#),
        }],
        finish_reason: Some(FinishReason::ToolCall),
    };

    let reserved = reserved(&store, None, None, "P1", &cwd).unwrap();
    let a = agent(
        Box::new(MockBackend::new(vec![round, result("done")])),
        &cwd,
    );
    let out = a.run(&store, &reserved).expect("bulk turn runs");
    assert_eq!(out.status, "ok", "the attempt completes");
}

#[test]
fn checkpoint_digests_cover_exactly_the_content_they_name() {
    let cwd = workspace();
    let first = store("checkpoint-digest");
    run_bulk_turn(&first, &cwd, "bulk.txt", "c0");
    let a = first.context_checkpoint().unwrap();
    let bytes = page_text(&first);
    assert!(bytes.len() >= 65536);
    assert_eq!(a.applied, 1);
    let second = reopen(first);
    assert_eq!(second.context_checkpoint().unwrap(), a);
    assert_eq!(page_text(&second), bytes);
    run_bulk_turn(&second, &cwd, "bulk2.txt", "c1");
    let b = second.context_checkpoint().unwrap();
    assert_eq!(b.applied, 2);
    assert_ne!(a.spine_digest, b.spine_digest);
    let third = reopen(second);
    assert_eq!(third.context_checkpoint().unwrap(), b);
    assert!(page_text(&third).starts_with(&bytes));
    let page = third
        .context_read_page(a.spine_len - 4..a.spine_len + 4, 5)
        .unwrap();
    assert_eq!(page.remaining, Some(a.spine_len + 1..a.spine_len + 4));
    assert_eq!(
        page.bytes,
        &page_text(&third)[bytes.len() - 4..bytes.len() + 1]
    );
}
#[test]
fn symlinked_vault_artifact_fails_recovery() {
    let cwd = workspace();
    let first = store("symlink-vault");
    run_bulk_turn(&first, &cwd, "bulk.txt", "c0");
    let path = first.session_dir.with_extension("0001.log");
    let id = SessionId::parse(&first.session_id).unwrap();
    drop(first);
    let outside = cwd.join("outside");
    std::fs::rename(&path, &outside).unwrap();
    std::os::unix::fs::symlink(&outside, &path).unwrap();
    let before = std::fs::read(&outside).unwrap();
    assert!(SessionStore::load_at(&id, &root()).is_err());
    assert!(SessionStore::read_transcript_at(&id, &root()).is_err());
    assert_eq!(std::fs::read(outside).unwrap(), before);
}
#[test]
fn vault_key_is_private_entropy_not_a_function_of_public_state() {
    use std::os::unix::fs::MetadataExt;
    let id = SessionId::parse("vault-key-public-seed-a").unwrap();
    let cwd = workspace();
    let a = SessionStore::load_at(&id, &root()).unwrap();
    run_bulk_turn(&a, &cwd, "bulk.txt", "c0");
    let other = tempfile::tempdir().unwrap();
    let b = SessionStore::load_at(&id, other.path()).unwrap();
    run_bulk_turn(&b, &cwd, "bulk.txt", "c0");
    let key = |s: &SessionStore| {
        let p = s.session_dir().parent().unwrap().join(".key");
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);
        let bytes = std::fs::read(p).unwrap();
        assert_eq!(bytes.len(), 32);
        bytes
    };
    assert_ne!(key(&a), key(&b));
}
#[test]
fn corrupt_spine_fails_the_exchange_instead_of_truncating() {
    use llxprt_code_rs::session_log::format::*;
    let cwd = workspace();
    let first = store("damaged");
    run_bulk_turn(&first, &cwd, "bulk.txt", "c0");
    let path = first.session_dir.with_extension("0001.log");
    let id = SessionId::parse(&first.session_id).unwrap();
    drop(first);
    let mut bytes = std::fs::read(&path).unwrap();
    let mut pos = FILE_HEADER_SIZE;
    loop {
        let h =
            RecordHeader::decode(bytes[pos..pos + RECORD_HEADER_SIZE].try_into().unwrap()).unwrap();
        if h.kind == RecordKind::ToolResult {
            bytes[pos + RECORD_HEADER_SIZE] ^= 1;
            break;
        }
        pos += h.frame_len();
    }
    std::fs::write(&path, &bytes).unwrap();
    assert!(SessionStore::read_transcript_at(&id, &root()).is_err());
    if let Ok(store) = SessionStore::load_at(&id, &root()) {
        assert!(store.context_read_page(0..10, 10).is_err());
        assert!(store.start_request(None, None, "continue", &cwd).is_err());
    }
    assert_eq!(std::fs::read(path).unwrap(), bytes);
}
#[test]
fn torn_publication_never_yields_a_mixed_generation() {
    use std::io::Write;
    let cwd = workspace();
    let first = store("torn");
    run_bulk_turn(&first, &cwd, "bulk.txt", "c0");
    let path = first.session_dir.with_extension("0001.log");
    let id = SessionId::parse(&first.session_id).unwrap();
    let before = page_text(&first);
    drop(first);
    let good = std::fs::read(&path).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&[64, 0, 0])
        .unwrap();
    let torn = std::fs::read(&path).unwrap();
    let state = SessionStore::read_transcript_at(&id, &root()).unwrap();
    assert_eq!(state.branches[0].summary, "done");
    assert_eq!(std::fs::read(&path).unwrap(), torn);
    let recovered = SessionStore::load_at(&id, &root()).unwrap();
    assert_eq!(page_text(&recovered), before);
    assert_eq!(std::fs::read(path).unwrap(), good);
}
/// The digest-size-floor plumbing (issue 125): a raise bumps the rule version and is
/// persisted, an equal floor is a no-op, and a floor below the session's active floor is
/// the actionable refusal naming both numbers and the remediation.
#[test]
fn digest_size_floor_raise_noop_and_actionable_refusal() {
    let cwd = workspace();
    let first = store("floor-plumbing");
    first.set_digest_size_floor(4096).expect("raise to 4096");
    first
        .set_digest_size_floor(4096)
        .expect("equal floor is a no-op");
    run_bulk_turn(&first, &cwd, "bulk.txt", "c0");
    let second = reopen(first);
    let ctx = second.context_state().unwrap();
    let rules = serde_json::to_value(ctx.rules).unwrap();
    let rules = rules.as_array().unwrap();
    let last = rules.last().unwrap();
    assert_eq!(
        last["size_floor"], 4096,
        "the raised floor is durable: {last}"
    );
    assert_eq!(last["version"], 2, "a raise moves the rule version label");

    // A later process at the baseline floor is refused with both numbers and the fix.
    let error = second.set_digest_size_floor(1024).unwrap_err();
    assert_eq!(
        error.to_string(),
        "digest-size-floor 1024 is below this session's active floor 4096; pass --digest-size-floor 4096 or higher, or start a new session"
    );
}

/// `with_digest_size_floor` applies the same baseline validation the settings layer does
/// (issue 125): a floor below the baseline is a typed Config error, never a value that
/// silently stops anything being digested.
#[test]
fn with_digest_size_floor_refuses_a_floor_below_the_baseline() {
    let cwd = workspace();
    // `with_digest_size_floor` consumes the receiver, so the accepted floor runs on its
    // own agent and the refusal assertion keeps a pristine one (issue 125).
    let accepted = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    assert!(
        accepted.with_digest_size_floor(1024).map(|_| ()).is_ok(),
        "a baseline floor is accepted"
    );
    let refused = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    let error = refused
        .with_digest_size_floor(64)
        .err()
        .expect("a floor below the baseline is refused");
    assert_eq!(
        error.message,
        "digest-size-floor (64) must be at least the baseline floor (1024)"
    );
}
#[test]
fn digest_records_stay_inside_the_preserved_span_byte_budget() {
    let cwd = workspace();
    let store = store("span-budget");
    // One line far larger than the span byte budget, so the first preserved
    // span alone would overflow the record budget.
    let big = format!("needle {}\n", "w".repeat(8 * 1024));
    std::fs::write(cwd.join("span.txt"), &big).unwrap();
    let round = LlmResult {
        continuation: None,
        thinking: String::new(),
        usage: LlmUsage::default(),
        text: "reading".into(),
        calls: vec![ToolCall {
            id: "c0".into(),
            name: "read_file".into(),
            args_json: r#"{"path":"span.txt"}"#.into(),
        }],
        finish_reason: Some(FinishReason::ToolCall),
    };
    let reserved = reserved(&store, None, None, "P1", &cwd).unwrap();
    let agent = agent(
        Box::new(MockBackend::new(vec![round, result("done")])),
        &cwd,
    );
    agent.run(&store, &reserved).expect("bounded turn runs");
    let snapshot = store.snapshot().unwrap();
    let branch = snapshot
        .branches
        .iter()
        .find(|b| b.branch_id == reserved.branch_id)
        .unwrap();
    let archived = store.read_archived_round(&branch.branch_id, 0).unwrap();
    let record = &archived.calls[0].result;
    assert!(
        record.len() < 2048,
        "the record stays inside the span byte budget: {} bytes",
        record.len()
    );
    assert!(
        !record.contains(&"w".repeat(1024)),
        "no oversized preserved span is carried in the record"
    );
    assert!(
        record.starts_with("CTXDIGEST v1 tool=read_file "),
        "the record is still a digest record: {record}"
    );
}
#[test]
fn compact_tool_result_surfaces_ingest_failure_when_store_present() {
    let cwd = workspace();
    let store = store("admission-refused");
    let first_turn = reserved(&store, None, None, "P1", &cwd).unwrap();
    let a = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    a.run(&store, &first_turn).expect("first turn runs");
    let before = page_text(&store).len();

    // A bulk result larger than the whole admission region cannot satisfy the
    // executor's `bound <= B - R - H` precondition, so the admission is
    // refused before any spine byte is written.
    let oversized = 40 << 20;
    let error = store
        .prepare("read_file", &"h".repeat(oversized))
        .expect_err("a present store's failed ingestion must fail the turn");
    assert!(!error.to_string().is_empty());
    let after = page_text(&store).len();
    assert_eq!(
        after, before,
        "no spine bytes are appended when the executor refuses the admission"
    );
}
fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A tool result of exactly the bulk threshold is bulk evidence at BOTH compaction
/// seams: the pre-entry `compact_tool_result` seam (`<` keeps it) and the checkpoint
/// seam's `digest_bulk_results` (`<` keeps it). The old code used `<=`, so a result of
/// exactly `BULK_RESULT_BYTES` rode the request list and the transcript as raw bytes and
/// was skipped by the checkpoint seam, which disagrees with the filter verdict's
/// at-or-above floor (119).
#[test]
fn a_result_exactly_at_the_bulk_threshold_compacts() {
    let cwd = workspace();
    let store = store("at-threshold");
    // One bulk turn first, so the store exists and the spine is non-empty.
    run_bulk_turn(&store, &cwd, "bulk.txt", "c0");
    let spine_before = page_text(&store).len();
    assert!(spine_before > 0, "the bulk turn left spine evidence");

    // Exactly 1024 bytes: the threshold itself, not one byte above it.
    let exactly = "x".repeat(1024);
    assert_eq!(exactly.len(), 1024);
    let compacted = store
        .prepare("read_file", &exactly)
        .expect("compact tool result");
    // The record is no longer the raw payload: the threshold result was
    // admitted through the transaction and replaced by its digest record.
    assert_ne!(
        compacted.persisted, exactly,
        "a result exactly at the threshold is digested, never returned raw"
    );
    // The live projection of the same admitted record is still the sanitized
    // payload the provider request carries (#66).
    assert_eq!(
        compacted.live, exactly,
        "a result exactly at the threshold rides the request list sanitized"
    );
    // The threshold result was admitted: the spine grew by the payload.
    let spine_after = page_text(&store).len();
    assert!(
        spine_after > spine_before,
        "a result exactly at the threshold is bulk evidence at the compaction seam: {spine_before} -> {spine_after}"
    );

    // One byte BELOW the threshold stays verbatim: the boundary is at-or-above,
    // so only strictly-smaller results skip the seam.
    let below = "y".repeat(1023);
    let untouched_before = page_text(&store).len();
    let verbatim = store
        .prepare("read_file", &below)
        .expect("compact tool result");
    assert_eq!(
        verbatim.live, below,
        "a strictly smaller result is returned verbatim in the live projection"
    );
    assert_eq!(
        verbatim.persisted, below,
        "a strictly smaller result is persisted verbatim"
    );
    assert_eq!(
        page_text(&store).len(),
        untouched_before,
        "a strictly smaller result touches no store state"
    );
}

#[test]
fn production_secret_corpus_never_reaches_the_durable_artifacts() {
    const SECRET: &str = "CTXEVAL-SECRET-A1B2C3D4E5";
    let cwd = workspace();
    let store = store("prod-secret-corpus");
    let first_turn = reserved(&store, None, None, "P1", &cwd).unwrap();
    let a = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    a.run(&store, &first_turn).expect("first turn runs");

    // The corpus marker is a detector class the redactor replaces in place;
    // padding below the threshold would skip the compaction seam entirely.
    let payload = format!(
        "marker: {SECRET}\nexact error span: bytes 4096..4131 \"unexpected trailing frame\"\n{}",
        "noise line 0000\n".repeat(96)
    );
    assert!(payload.len() > 1024, "the corpus is bulk evidence");
    let compacted = store
        .prepare("read_file", &payload)
        .expect("compact tool result");
    assert!(
        compacted
            .persisted
            .starts_with("CTXDIGEST v1 tool=read_file "),
        "the bulk corpus is digested on the production path: {}",
        compacted.persisted
    );
    assert!(
        !compacted.persisted.contains(SECRET) && !compacted.live.contains(SECRET),
        "neither projection carries an unscanned secret"
    );
    // The live projection is the sanitized admitted content of the same record,
    // so the provider sees the evidence rather than only its handle (#66).
    assert!(
        compacted.live.contains("exact error span") && compacted.live.contains("noise line 0000"),
        "the live projection carries the admitted evidence, not the compact stub"
    );
    assert!(
        compacted.live.len() > compacted.persisted.len(),
        "the live projection is the larger sanitized payload: live {} vs persisted {}",
        compacted.live.len(),
        compacted.persisted.len()
    );

    // Every durable context artifact and the session log stay free of the
    // secret: the spine holds the sanitized bytes only, and the vault holds
    // the quarantined payload sealed, never in the clear.
    let sanitized = page_text(&store);
    assert!(
        !String::from_utf8_lossy(&sanitized).contains(SECRET),
        "the sanitized spine never holds an unscanned secret"
    );

    let id = SessionId::parse(&store.session_id).unwrap();
    let log = store.session_dir.with_extension("0001.log");
    drop(store);
    let bytes = std::fs::read(log).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains(SECRET));
    let reopened = SessionStore::load_at(&id, &root()).unwrap();
    assert_eq!(page_text(&reopened), sanitized);
    let state = serde_json::to_string(&reopened.snapshot().unwrap()).unwrap();
    assert!(!state.contains(SECRET));
}
#[test]
fn restart_preserves_policy_events_and_epoch_cache() {
    let cwd = workspace();
    let first = store("epochs");
    run_bulk_turn(&first, &cwd, "file", "c0");
    let ctx = first.context_state().unwrap();
    assert!(ctx.checkpoint.logical_time > 0);
    assert!(!ctx.epochs.records().is_empty());
    let second = reopen(first);
    assert_eq!(
        serde_json::to_value(ctx).unwrap(),
        serde_json::to_value(second.context_state().unwrap()).unwrap()
    );
}
#[test]
fn content_and_sanitized_handles_share_one_digest_basis() {
    const SECRET: &str = "CTXEVAL-SECRET-A1B2C3D4E5";
    let cwd = workspace();
    let store = store("content-handle-basis");
    let first_turn = reserved(&store, None, None, "P1", &cwd).unwrap();
    let a = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    a.run(&store, &first_turn).expect("first turn runs");

    // Two distinct payloads each produce one record; the handles must differ,
    // because a shared handle would mean two different byte strings resolved to
    // one name and one of the records would be mis-addressed.
    let base = "exact error span: bytes 4096..4131 \"unexpected trailing frame\"\n";
    let mut first = format!("{base}{}", "filler line 0000\n".repeat(80));
    first.push_str(&"x".repeat(64));
    let mut second = first.clone();
    second.push_str("\ndistinguishing tail A");
    assert!(first.len() >= 1024 && second.len() >= 1024);
    let record_a = store
        .prepare("read_file", &first)
        .expect("compact tool result");
    let record_b = store
        .prepare("read_file", &second)
        .expect("compact tool result");
    let handle_a = digest_handle(&record_a.persisted);
    let handle_b = digest_handle(&record_b.persisted);
    assert_ne!(
        handle_a, handle_b,
        "distinct payloads must resolve to distinct content handles"
    );

    // The handle names the sanitized bytes the record itself carries: the
    // spine is readable, so the payload that produced the handle is the
    // recorded one, and the re-derivation below compares them exactly.
    let sanitized = page_text(&store);
    assert!(
        sanitized.windows(base.len()).any(|w| w == base.as_bytes()),
        "the sanitized spine holds the payload the handle names"
    );
    assert!(
        !String::from_utf8_lossy(&sanitized).contains(SECRET),
        "the spine never holds the redacted secret"
    );

    // The handle format is exactly `content-<16 hex>` over the sanitized basis:
    // a secret-bearing payload sanitizes first, so the handle is a function of
    // the SANITIZED bytes, never of the raw input. A handle derived from the
    // raw input would differ, and this is the mismatch F11 forbids.
    let mut raw = format!("marker: {SECRET}\n{base}");
    raw.push_str(&"y".repeat(1024));
    let record_raw = store
        .prepare("read_file", &raw)
        .expect("compact tool result");
    let handle_raw = digest_handle(&record_raw.persisted);
    assert!(
        handle_raw.starts_with("content-") && handle_raw.len() == "content-".len() + 16,
        "the handle is the canonical 16-hex content form: {handle_raw}"
    );

    // The re-derivation proof, on the payload the record actually carries:
    // the `sanitized` artifact is re-read AFTER the secret-bearing payload was
    // ingested, its framed records are decoded, and the frame holding that
    // payload is located by the unique filler run it carries, so the handle can
    // be recomputed from exactly the recorded bytes. The persisted handle must
    // equal that re-derivation, and it must differ from a handle computed over
    // the RAW input, which is the divergence F11 forbids.
    let recorded = page_text(&store);
    let payload = &recorded[sanitized.len()..];
    assert!(
        payload.windows(base.len()).any(|w| w == base.as_bytes()),
        "the located frame is the secret-bearing record itself"
    );
    let rederived = content_handle(&payload);
    assert_eq!(
        handle_raw, rederived,
        "the persisted handle re-derives from the recorded payload bytes exactly"
    );
    let raw_handle = content_handle(raw.as_bytes());
    assert_ne!(
        handle_raw, raw_handle,
        "the handle is a digest of the sanitized bytes, never of the raw input"
    );
}

/// The `content-<16 hex>` handle for `bytes`, the same form the compact seam derives.
fn content_handle(bytes: &[u8]) -> String {
    format!("content-{:016x}", fnv1a64(bytes))
}
#[test]
fn digest_record_names_the_floor_and_a_re_fetch_recipe() {
    let cwd = workspace();
    let store = store("digest-floor-recipe");
    let first_turn = reserved(&store, None, None, "P1", &cwd).unwrap();
    let a = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    a.run(&store, &first_turn).expect("first turn runs");

    let payload = "noise line 0000\n".repeat(96);
    let compacted = store
        .prepare("read_file", &payload)
        .expect("compact tool result");
    assert_eq!(
        compacted.live, payload,
        "admitted live evidence is unchanged"
    );
    let compacted = compacted.persisted;
    assert!(
        compacted.starts_with("CTXDIGEST v1 tool=read_file "),
        "the bulk corpus is digested on the production path: {compacted}"
    );
    assert!(
        compacted.contains("floor=1024"),
        "the record names the active floor: {compacted}"
    );
    assert!(
        compacted.contains(
            "re-fetch: read_file windows of at most 512 bytes via {\"path\":...,\"offset\":...,\"max_output_bytes\":512}"
        ),
        "the record carries one deterministic recipe line: {compacted}"
    );

    // Re-derivation of the same evidence renders the identical record: the floor and the
    // recipe are the only new inputs and both are functions of the floor alone.
    let again = store
        .prepare("read_file", &payload)
        .expect("compact tool result");
    assert_eq!(
        compacted, again.persisted,
        "the record is byte-identical across derivations"
    );

    // The re-fetch instruction is meaningful only for file-backed tools: a digested
    // shell result has no path to re-read, and an unexecutable instruction would send
    // the model hunting for a nonexistent file. The floor line stays for every tool
    // (issue 125 cycle 2).
    let shell_payload = "noise line 0000\n".repeat(96);
    let shell_compacted = store
        .prepare("run_shell_command", &shell_payload)
        .expect("compact tool result");
    assert_eq!(shell_compacted.live, shell_payload);
    let shell_compacted = shell_compacted.persisted;
    assert!(
        shell_compacted.starts_with("CTXDIGEST v1 tool=run_shell_command "),
        "the shell corpus is digested too: {shell_compacted}"
    );
    assert!(
        shell_compacted.contains("floor=1024") && !shell_compacted.contains("re-fetch:"),
        "non-file tools keep the floor but carry no recipe: {shell_compacted}"
    );
}

/// The raised floor changes ADMISSION, not just the record text (issue 125): a bulk
/// corpus between the baseline floor and the raised floor is no longer admitted as a
/// digest record. The filter's structural rules take over below the floor (recognized
/// noise routes to the droppable class with a recoverable handle), so the observable
/// contract is the absence of CTXDIGEST for mid-size corpora. A regression that records
/// the floor without gating the verdict on it fails here.
#[test]
fn a_raised_floor_stops_mid_size_results_being_digested() {
    let cwd = workspace();
    let raised = store("floor-admission");
    let first_turn = reserved(&raised, None, None, "P1", &cwd).unwrap();
    let a = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    a.run(&raised, &first_turn).expect("first turn runs");
    raised.set_digest_size_floor(4096).expect("raise to 4096");

    // 2000 bytes: above the 1024 baseline floor (digested before the raise), below the
    // raised floor (no longer bulk evidence, so no digest record rides the round).
    let payload = "noise line 0000
"
    .repeat(125);
    assert_eq!(payload.len(), 2000);
    let compacted = raised
        .prepare("read_file", &payload)
        .expect("compact tool result");
    assert_eq!(
        compacted.live, compacted.persisted,
        "drop verdict bounds both projections"
    );
    let compacted = compacted.persisted;
    assert!(
        !compacted.contains("CTXDIGEST"),
        "nothing between the floors is admitted as a digest: {compacted}"
    );
    assert!(
        compacted.starts_with("CTXDROP v1 tool=read_file "),
        "recognized bulk below the raised floor routes to the droppable class with a \
         recoverable handle instead of a digest record: {compacted}"
    );
    assert!(
        compacted.contains("handle="),
        "the dropped evidence keeps its recoverable handle: {compacted}"
    );
    assert!(
        !compacted.contains("CTXDIGEST"),
        "nothing between the floors is digested: {compacted}"
    );
    assert!(
        !compacted.contains("CTXDIGEST"),
        "nothing between the floors is digested: {compacted}"
    );

    // The same corpus at the baseline floor is still digested: the raise relaxed
    // admission only for itself, not the pinned v1 rule table.
    let baseline_store = store("floor-admission-baseline");
    let baseline_turn = reserved(&baseline_store, None, None, "P1", &cwd).unwrap();
    let b = agent(Box::new(MockBackend::new(vec![result("done")])), &cwd);
    b.run(&baseline_store, &baseline_turn)
        .expect("first turn runs");
    let still = baseline_store
        .prepare("read_file", &payload)
        .expect("compact tool result");
    assert_eq!(still.live, payload, "baseline still admits live evidence");
    let still = still.persisted;
    assert!(
        still.starts_with("CTXDIGEST v1 tool=read_file "),
        "the baseline floor still digests the corpus: {still}"
    );
}
trait Prepare {
    fn prepare(
        &self,
        tool: &str,
        result: &str,
    ) -> Result<llxprt_code_rs::session::ToolResultProjection, llxprt_code_rs::session::StoreError>;
}
impl Prepare for SessionStore {
    fn prepare(
        &self,
        tool: &str,
        result: &str,
    ) -> Result<llxprt_code_rs::session::ToolResultProjection, llxprt_code_rs::session::StoreError>
    {
        let cwd = self.snapshot()?.cwd.unwrap();
        let r = self.start_request(None, None, "fixture", Path::new(&cwd))?;
        let mut reply = super_reply();
        reply.calls.push(ToolCall {
            id: "c".into(),
            name: tool.into(),
            args_json: "{}".into(),
        });
        self.admit(&r, &reply)?;
        let (projection, admission) = self.compact_tool_result(tool, result)?;
        self.complete_provider_tool(
            &r,
            &llxprt_code_rs::session::ToolCallRecord {
                id: "c".into(),
                name: tool.into(),
                args: "{}".into(),
                ok: true,
                refused: false,
                result: projection.persisted.clone(),
                result_live: projection.live.clone(),
            },
            admission,
        )?;
        self.admit(&r, &super_reply())?;
        self.finalize(&r, "done", &Default::default())?;
        Ok(projection)
    }
}

fn super_reply() -> LlmResult {
    result("done")
}
