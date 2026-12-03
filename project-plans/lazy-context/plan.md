# Lazy context loading plan

## 1. Target and baseline mapping

Keep the agent-owned live heap independent of accumulated history. Define:

- `R`: maximum live heap needed to read and adapt one stored record, including its decoded representation. The record limit is enforced before allocation; today the session frame payload cap is `MAX_SESSION_BYTES + 1 MiB` (33 MiB), in `src/session/log.rs:16`.
- `N`: maximum live heap for the current, not-yet-committed round, including its new model/tool data. Preserve the existing 32 MiB outgoing-request guard in `src/agent/request_budget.rs:34-43`; define and enforce a matching aggregate bound for new round data if current paths can exceed it.
- `F`: fixed agent/provider state, bounded page and index caches, one bounded transport channel, and runtime overhead. Cache sizes are configured constants, not functions of record count.

The app-owned target is `M <= 2R + 2N + F`: at most one source record and its provider projection, plus the current round and its append/serialization representation. Streaming transport adds only a fixed-size buffer already included in `F`. No `Vec<RoundRecord>`, whole-history `Vec<ModelRequest>`, full snapshot, or history-sized in-memory index is permitted. Session metadata and all index pages in RAM are bounded; total history remains on disk. This is a design bound, not a claim that the benchmark already meets it.

This directly targets the increasing `reservation_complete`, `tool_exec_after`, `model_call_before` at `call_index=1`, and `session_written` phases in `baseline.md`. The biggest payoff is removing whole-session replay/snapshots and full-history request materialization: the 20-turn cases reached 124.55-132.73 MiB peak RSS, while the 7-turn, 64 KiB cases reached 61.06-70.89 MiB. Provider-body streaming is useful but secondary: the measured final request estimate is 0.385-0.395 MiB at 20 turns and 0.908-0.973 MiB at 7 x 64 KiB.

## 2. On-disk layout and recovery

Use append-only framed data streams plus copy-on-write, disk-backed B-tree indexes. A small `CURRENT` manifest names the committed end offset and digest-chain head for each stream, the index roots, generation, and store version. A 4 KiB index page has a fixed maximum resident cache; a cached leaf entry is 64 bytes: `key[16]`, offset `u64`, length `u32`, flags `u32`, digest `[u8; 32]`. Full indexes live on disk. At most a configured number of 4 KiB pages are resident, regardless of history. The 64-byte key is an opaque ID or composite epoch/ordinal key, not conversation text.

### Session log

Replace large event batches/checkpoints that embed all rounds with independently framed event and round-part records. A frame contains magic, format, sequence, transaction ID, kind, payload length, previous-frame digest, payload, and SHA-256 frame digest. Large rounds are split into bounded parts; a small commit frame records the part count and aggregate digest. The index maps `(branch, round/event ID)` to the first/last frame offsets and digest. The active agent state keeps only current branch/session metadata and handles, not all round bodies.

This replaces `EventBatch`/`Checkpoint { rounds: Vec<RoundRecord> }` and full-segment materialization in `src/session/log.rs::encode_frame`, `read_replay_bytes`, and `replay_read_mode` (see `src/session/log.rs:183-200, 264-285`), plus replay into all branches in `src/session/replay.rs`. Existing frames already link to the preceding digest; retain that property and verify frames in bounded reads. Replay scans committed bytes with a fixed page and one record at a time. The session index is updated in the same transaction as frame data.

### Sanitized spine

Store one framed sanitized record per append: version, sequence, opaque handle, length, previous digest, payload, and frame digest. The disk B-tree maps handle to offset, length, and digest; one cached entry is 64 bytes. `read_page(handle, range, limit)` reads at most the caller's fixed page limit. Appends write only the new sanitized frame and index pages. The spine remains sanitized; it does not become a transcript store.

This replaces `Spine { bytes: Vec<u8>, records: Vec<SpineRecord> }`, its whole-file `encode`, and load paths in `src/context_store/spine.rs` (`SpineRecord`, `Spine`, `Spine::append`, `Spine::encode`, `Spine::load_typed`). The current frame is `[u32 length][bytes][u64 digest]`; new frames use the common sequence and chain fields.

### Vault and request prefixes

The vault is an append-only stream of `PUT` and `ERASE` frames. A `PUT` contains handle, sequence, nonce, length, previous digest, and AES-256-GCM ciphertext/tag; associated data binds store ID, handle, sequence, and operation. A `ERASE` contains only the referenced handle and chain metadata. The B-tree maps each handle to its latest live/tombstoned record, with a bounded 64-byte-entry cache. Reads decrypt one sealed record only. No plaintext is put in an index or manifest.

Reserve each AES-GCM nonce counter durably before encrypting: atomically advance and fsync a small nonce high-water file, then use the reserved counter with the persisted nonce prefix. Crashes may waste counters but cannot reuse them. A single-writer lock serializes reservations. This retains the current nonce-plus-counter intent in `src/context_store/vault.rs::Vault::put`, while avoiding the whole `HashMap<String, Slot>` and hex-encoded `VaultSnapshot` in `Vault::snapshot/restore` and `src/session/context_persist.rs`.

Store each request-prefix item as its own encrypted `PREFIX_ITEM` frame keyed by `(branch, epoch, ordinal, provider/schema identity)`. Keep the serialized `ModelRequest` bytes inside the ciphertext, with an item digest for exact comparison after decrypting that one item. A separate prefix index provides count and item offsets. Appending a continuation decrypts and compares one stored item at a time against the new leading item, then writes only the suffix. This preserves exact equality semantics without making a whole-history `Vec<ModelRequest>`; a digest is a fast reject, not the sole proof of equality. An epoch cut appends a tombstone/cut record and publishes the new root. Recovery validates the frame chain and index but does not decrypt every prefix into memory.

This replaces `RequestPrefix` whole-vector sealing and `is_append` over two full vectors in `src/session/request_epoch.rs::resume_request_prefix`, `record_request_prefix`, and `is_append` (`:53`, `:93`, `:237`), plus the eager `materialize_requests` argument in `src/agent/over_limit.rs:92-109`.

### Publication, crash safety, and torn tails

All changed streams and index roots publish through one generation manifest:

1. Under the session writer lock, reserve any vault nonce and fsync its high-water file before encryption.
2. Append data frames and copy-on-write index pages. Each record carries a sequence and previous digest; finish the transaction with its commit frame. `sync_all` every modified stream and index file.
3. Write the new manifest to a temporary file, `sync_all` it, atomically rename it to `CURRENT`, then fsync the containing directory. The manifest points only to data/index offsets already made durable.

A crash before step 3 leaves the previous manifest authoritative; uncommitted bytes/pages beyond its offsets are ignored and may be truncated before the next append. Recovery verifies every frame and chain through the committed end using bounded pages. A partial final uncommitted frame may be truncated to the committed boundary and synced, matching the current active-tail repair behavior in `src/session/log.rs::repair_tail` (`:334-342`). A bad digest, malformed index, or incomplete frame inside committed data fails closed; no silent rebuild or fallback reader is added. This keeps the staged-generation/atomic-publish intent in `src/session/context_publish.rs::persist_context` (`:19-77`) while avoiding full artifact rewrites in `src/session/context_persist.rs` and full artifact loads in `src/session/context_recover.rs`.

An append-only vault tombstone makes an erased record inaccessible through the store but cannot overwrite old ciphertext bytes in place. If policy requires physical erasure rather than logical erasure, use per-entry encrypted files or per-entry data keys plus key destruction/compaction; see reviewer questions.

## 3. Request assembly and provider send

Represent history as a cursor of `RequestHandle`s backed by session/spine indexes. At send time, read one `ModelRequest` at a time, apply the existing tool-return quoting transform to that record, and feed it through the selected provider adapter. Current `quote_requests` clones the complete slice (`src/context_kernel/security/quoting.rs::quote_requests`, called in `src/agent/gateway.rs:8-40`). Its transform is per `ToolReturn`; the streaming version preserves the same JSON envelope, error/content behavior, and idempotence while holding only one record.

Run `legal_requests` as a streaming state machine. Keep only currently pending tool calls in memory; keep the all-seen tool-call IDs in the disk B-tree so duplicate checks do not grow with history. This preserves the current transition/identity checks in `src/context_gateway/render.rs::legal_requests` without an unbounded set. Keep the current saturating/conservative byte-estimate rules in `src/agent/request_budget.rs`, but count each transformed record as it is emitted and reject at the existing request cap before sending. Compute the existing context request hash by serializing the same tuple `(context-request, contract_hash, version, requests)` through a SHA-256 counting writer; `src/context_gateway/render.rs::request_hash` currently serializes the entire tuple to a `Vec` (`:62-?`). For exact `Content-Length`, use the same provider serializer in a first count/hash pass, then stream it again for send. This uses bounded memory at the cost of rereading disk.

For prefix-append validation, walk the old encrypted prefix and new handle cursor in lockstep. Decrypt one old item, compare canonical serialized bytes (or digest then bytes on a digest match), release it, and stop at the old prefix length. Append only the suffix. Preserve the current branch/epoch cut and recovery rules in `src/session/request_epoch.rs`; no whole conversation is materialized for the check.

Keep all four existing adapter mappings and their field/order/omission rules:

- OpenAI Chat: stream the `messages` array of `ChatMessage`s; current owned `ChatCompletionRequest.messages: Vec<_>` is in `vendor/serdes-ai-models/src/openai/types.rs:15-19`, and conversion is in `openai/chat.rs::convert_messages`.
- OpenAI Responses: stream `ResponseInput` entries in order; the current request has `input: Vec<ResponseInput>` (`openai/responses.rs:217`).
- Codex Responses: stream `InputItem`s into the existing Codex request envelope; `CodexRequest.input: Vec<InputItem>` is in `chatgpt_oauth/types.rs:127-130`.
- Anthropic Messages: stream the same top-level fields and ordered message/content blocks, preserving system placement, tool-use/result grouping, and reasoning blocks. Current `MessagesRequest.messages` is a `Vec` (`anthropic/types.rs:15-19`); keep only serializer state for the current message/group.

All four clients currently require an owned whole-request value and then serialize a whole body: OpenAI Chat/Responses and Anthropic call `serde_json::to_vec(&body)` before `.body(bytes)` (`openai/chat.rs:596-599`, `openai/responses.rs:1314-1317`, `anthropic/model.rs:610-613`); Codex passes `.json(&request)` (`chatgpt_oauth/model.rs:401`). The baseline's request-estimate proxy puts one serialized request at roughly 0.4 MiB for 20 x 8 KiB and 0.9-1.0 MiB for 7 x 64 KiB. Those estimates are not allocator measurements and exclude object overhead; current clients can hold the owned request plus an approximately request-sized serialized body. The smallest vendor change is an additional typed streaming-body send method: a provider request view serializes the same envelope/arrays incrementally into a bounded channel of fixed-size `Bytes`, and reqwest sends that stream. Use a blocking serializer worker for disk-backed synchronous iteration so it cannot block the async executor. Existing APIs can remain for other callers. Do not first construct the full `Vec` request and merely stream its serialization; that would not meet the target.

## 4. Byte-identity tests

For each provider, build a local loopback capture test. Feed the same persisted conversation through the current materialized serializer and the new handle/stream serializer, capture the raw HTTP JSON body, and assert byte-for-byte equality, not parsed-JSON equality. Fixtures cover role order, Unicode/escaping, tool calls and returns, quoting/idempotence, optional fields, empty content, and provider-specific grouping. Include a restart/recovery fixture with a stored prefix plus appended continuation; include Responses/Codex reasoning items and continuation identifiers/signatures so reasoning replay is compared byte-for-byte too. Test both the first send and the second call after a tool round. Keep golden/materialized-path tests until the streaming path has shipped; no live provider credentials or network calls.

## 5. Store format

Current `src/session.rs:20` sets `STORE_VERSION` to 9. Bump it to 10 for the target manifest, indexes, and framed stores. Freeze all v10 on-disk schemas before the first format-changing commit; that commit updates `tests/session_format_guard.rs` with the new versioned fingerprint from the format fixture. Later commits implement those same bytes. If an implementation step must alter durable bytes, bump the version and fingerprint again in that commit; never read both formats. Version 9 stores are rejected as unsupported. Do not add a legacy reader, migration, or silent fallback.

## 6. Ordered implementation steps

Each step is a separate conventional commit. Run `cargo fmt`, `cargo clippy --offline --locked --all-targets --all-features -- -D warnings`, and only tests covering that step; do not run the full suite per commit.

1. **Bounded session log and round index.** Files: `src/session/log.rs`, `replay.rs`, `records.rs`, `reserve.rs`, a new session index/manifest module, `src/session.rs`, `tests/session_format_guard.rs`, session replay tests. Add the new frame/transaction/index format and v10 guard, stream replay by bounded pages, and retain handles instead of all `RoundRecord`s. Tests: multi-segment replay, each torn-tail/corrupt-committed case, digest-chain continuity, interrupted publication, branch/round lookup, and format rejection. Expected effect: largest reduction in `reservation_complete` and `session_written`, then `tool_exec_after`; also lowers later `model_call_before`. Risk: highest crash-consistency and transaction-boundary risk.
2. **Disk-backed sanitized spine and vault publication.** Files: `src/context_store/{spine,vault,store,ops,erasure}.rs`, `src/session/{context_persist,context_publish,context_recover}.rs`, new index/manifest support, context-store and recovery tests. Append frames and index pages; publish root references rather than rewriting snapshots; read/decrypt one record per access. Tests: paged reads, index growth with bounded cache, vault nonce reservation across crash/reopen, put/erase/reopen semantics, encrypted bytes, failed fsync/rename boundaries, and digest/torn-tail behavior. Expected effect: `reservation_complete` and especially `session_written`; reduces `tool_exec_after` if it previously copied artifacts. Risk: high, with privacy and durability consequences.
3. **Per-item request-prefix storage.** Files: `src/session/request_epoch.rs`, prefix/index storage module, context persistence/recovery and request-epoch tests. Persist sealed request items and cuts; lockstep exact append comparison; make recovery and append incremental. Tests: exact equality and suffix append, mismatch at each position, epoch cut, encrypted restart, partial prefix transaction. Expected effect: `reservation_complete` and `model_call_before` at call 1. Risk: medium-high; prefix identity and reasoning replay must not regress.
4. **Handle-based request view and streaming policy checks.** Files: `src/agent/{over_limit,gateway,request_budget}.rs`, `src/context_gateway/{render,protocol}.rs`, `src/context_kernel/security/quoting.rs`, request/session tests. Add the history cursor, record-local quoting, external duplicate-ID lookup, counting/hash writers, and one-record prefix comparison. Tests: quote equivalence/idempotence, legal/illegal transitions, checked estimate boundaries, old/new request-hash equivalence, prefix checks without a history-sized allocation. Expected effect: strongest reduction in `model_call_before` at call 1, plus `tool_exec_after` and reservation. Risk: medium; escaping, legality order, and overflow behavior are compatibility-sensitive.
5. **Provider streaming bodies and byte identity.** Files: `vendor/serdes-ai-models/src/{openai,anthropic,chatgpt_oauth}/...`, provider adapter glue, loopback wire-identity tests. Add bounded body-stream methods and migrate the four history arrays without changing request shape. Tests: raw-byte equality for each provider, continuation/reasoning replay, fixed channel bound, and an error during source iteration. Expected effect: remaining `model_call_before` peak and duplicate serialized-body allocation; smaller than steps 1-4 at current benchmark sizes. Risk: medium-high; custom serialization and reqwest streaming behavior must preserve exact bytes and fail on read errors.

## 7. Reviewer decisions

1. Does tombstone-based logical erasure satisfy the current privacy contract, or is physical ciphertext removal/key destruction required?
2. Is a two-pass disk walk acceptable to retain exact `Content-Length` and hashing, or should sending use chunked transfer for providers that permit it?
3. What aggregate cap should apply to the new round if tool/model output can exceed the existing 32 MiB outgoing-request bound?
4. Are disk-backed B-tree index pages acceptable, or is there an approved storage primitive already available in the project? The in-memory alternative cannot retain one entry for every historical record while meeting the stated bound.
