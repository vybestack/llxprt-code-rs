# Resumed Chat session: what stays in memory and what gets written

The short and inactive-long heap trials sent byte-identical requests. The long session still held about 5.2 MiB more live Rust allocations before either POST. The largest identifiable sources were the decoded provider ledger and the loaded session state and sidecar frontier. The experiment isolates the selected request, while inactive ledger, branch and context state grow together. See the [heap measurements](heap-map.md) and [collection map](session-lifecycle.md#collection-and-ownership-map).

## What stays live

| Lifetime | Contents |
| --- | --- |
| Open store, including the tool gap | The provider cache keeps decoded send records, admitted reply bytes, execution arguments and committed tool results. The session cache keeps branch metadata, telemetry and sidecar positions and tool IDs. Context keeps branch heads, prefix index rows, pack handles and policy, spine and vault state. Inactive branches contribute here even when the API never sees them. |
| Turn attempt, including both sends | The selected lineage metadata, request shape, origin and current prefix pins, local messages, and accumulated rounds and tool IDs. Sealing the next prefix does not clear those collections. The reservation and attempt release them when their scopes end. |
| A pass or store operation | Decoded inherited requests, cursor scratch, temporary calibration groups and state clones, and upload buffers. These release or reuse storage as the pass advances or finishes. The small calibration facts live with the turn; they do not own the historical replies. |

The CLI drops its store before `pre_exit`. The short and long Rust counters converge at 26,978 B, though RSS does not. The process result, profiler and output handling can still be live. The disk state survives.

## What the API sees and what happens to replies

POST 1 includes the entire selected request history, not inactive siblings. Chat streams the inherited prefix plus the parent's final assistant response and the new user prompt. The complete Chat reply is parsed and validated; the ledger commits it in `Stage`, then `Admit` permits use and tool execution. After `read_file`, the result commits and the tool round is archived. POST 2 resends the selected history plus the assistant tool call and matching tool return. The final reply is admitted and archived before completion. It becomes part of outgoing history on a later turn that selects it. See the [request and reply sequence](session-lifecycle.md#what-the-two-calls-send-and-what-persists).

## Why the file work goes beyond an append and a row read

The journal commits state transitions. It references separate encrypted provider and round payloads, while a separate context generation binds the saved request records. Intent, reply admission, tool completion and finalization have distinct recovery boundaries. Payloads must be durable before their references become visible. Indexed rows already support granular reads, but recovery validates the committed state and Chat needs the whole selected history for each send. Warm validation and fresh pre-send passes add reads even when each cursor only holds one decoded inherited request at a time. See the [source I/O map](disk-map.md) and [measured file changes](disk-operations.md#file-changes-around-each-post).

The disk inventory is a separate experiment with a 64 B fixture and one versus four prior turns. It found 9, 9 and 12 replaced paths across the three intervals, including after POST 2. Those are visible path counts. They do not count directory swaps, syscalls or physical I/O. The two disk trials matched POST lengths but had different digests. The heap trial used an 8 KiB fixture and proved byte equality across histories and capture modes.

## Next targets

1. Separate the provider lookup facts from reply and result bodies. Calibration can use status, identity, ordering and telemetry facts. Baseline verification and reclaim still need authenticated access to selected payloads. Compare live memory at both POSTs and during the tool gap.
2. Measure whole-state clones and warm sidecar validation by caller. Replace clones with scoped reads where ownership permits, and measure the older-round rereads in checkpoint and finalization separately from the recovery scan.
3. Measure context publications and selected-prefix passes independently. Check reuse of unchanged metadata and spine evidence, and whether quoting, pairing, sizing and hashing can share work against the same pinned view. Neither change should send less history or weaken corruption detection.

Keep the same crash and retry outcomes on both sides of the journal commit. Test stale-owner replies, interrupted tool completion, missing or modified payloads, and unchanged request hashes and wire bodies before altering those paths.

## Proposed design: provider-neutral journaling

This is proposed behavior. The sections above describe the current Chat path.

Store opaque reasoning returned by a provider with its source provider and model in record metadata. Request transformers check those tags before reading the payload and skip incompatible reasoning records without loading or decoding them. Provider-neutral messages and matched tool calls and results stay portable and retain their order.

On a provider or model switch, project the request against the target model's context budget after filtering incompatible records. If it fits, switch in the same journal without compression. Only context pressure triggers automatic compression.

Compression starts a new logical journal and conversation seeded with portable compressed history. Do not copy opaque reasoning into the seed or split a tool call from its result. The old journal stays available by explicit reference only. The new conversation and its recovery path do not automatically load or replay it.

Publish the new journal as active only at a committed boundary with no send in flight or unresolved tool call. Make the seed durable before atomically publishing the new active head, and publish only if the source head is still current. If publication is interrupted, recovery uses whichever head was committed. After publication, reject stale continuations from the old head, including late replies and old provider continuation IDs.

Acceptance criteria:

1. A switch that fits keeps the same journal, preserves neutral messages and matched tool pairs in order, and makes no payload reads for incompatible reasoning.
2. A request that exceeds the context budget can trigger compression even without a switch. The new journal starts from the portable seed, contains no opaque reasoning or split tool pair, and does not load the old journal on resume. The old journal remains readable by explicit reference.
3. Interrupt publication before and after the active head changes. Recovery selects the old head before the change and the fully seeded new head after it. A seed built from a stale head cannot publish, and an old continuation cannot advance the new conversation.
