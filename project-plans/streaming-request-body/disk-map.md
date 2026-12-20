# Disk I/O map for a resumed Chat turn

Source: `e09e7c7a`. This is the application I/O path for the successful two-POST OpenAI Chat turn. See the [lifecycle](session-lifecycle.md) for source locations and [disk operations](disk-operations.md) for measured file changes. The Codex Responses HTTP route also supports a record feed, but neither probe used it.

## What gets read

| Phase | Reads |
| --- | --- |
| Open existing store and reserve | Check the session manifest. Recover context and publish the digest-floor policy before reservation loads the journal snapshot and replays the active tail. Replay validates the transaction chain and referenced sidecar frames. Context recovery validates the committed spine, policy, vault and the prefix proof/index, including reachable records from inactive heads. It does not retain a vector of decoded prefix or archived round payloads. |
| Prepare POST 1 | Read the parent's final indexed round and scan the selected saved prefix for sizes and shapes. Initial provider calibration replays the full committed provider ledger into the store cache. |
| Prepare and send each POST | The gateway uses fresh passes over the selected inherited records for quoting, tool pairing, hashing and any eligible baseline check. Chat reads them again as it serializes the `messages` array. On this path, the saved origin comes from the pinned packs and the current turn's tail comes from RAM. POST 2 sends the same selected history plus the assistant call and tool return. |
| Between POSTs and at completion | Warm journal operations catch up to new segment frames and still validate sidecar evidence. Warm provider-cache reads check the ledger and decode only its new committed suffix unless the generation changes or the cache resets. Finalization rereads the previously checkpointed round to validate that it has not changed. Context publication can also reread or copy old context artifacts. |

## What causes writes

| Operation | Writes and ordering |
| --- | --- |
| Reserve and renew the branch; update render contract, retry evidence or telemetry; complete the branch | Commit framed transactions to the active session segment. A frame uses a checked append offset and identity, `write_all`, file `sync_all`, then installed identity and length checks. An append to an existing segment needs no directory sync for a new name. Journal rotation, when triggered, publishes a recovery set with a new snapshot and segment and rotates the provider ledger. |
| Provider `Intent`, `Stage`, `Admit` and tool `Complete` | Stage and sync the encrypted ledger transition, append and sync its reference in the main journal, then verify and publish the ledger manifest. `Intent` precedes HTTP. `Stage` stores the validated reply; `Admit` makes it and any execution intents usable. The tool result commits before the next send. |
| Tool checkpoint and final round | Append and sync encrypted payload frames, stage the ordinal index page, commit journal references, then publish the archive head. The tool checkpoint and completion also publish context. Previously committed rounds are checked, not rewritten. |
| Context setup, prefix seal, provider boundary, usage observation, exchange checkpoint and wrap-up | Stage and publish a consistent context generation. Prefix seal normally writes a new immutable pack for the new tail and links existing packs, while re-encoding the heads and index. Unchanged artifacts can be linked; some paths verify, copy or repack prior bytes. File publication through `safe_file::publish_artifact` writes and syncs a temp file, renames it and syncs its parent. The context directory swap has separate syncs. |
| Nonce allocation and interruption evidence | Reserve and publish nonce high-water marks before use. Create a signal file and publish, then clear, in-flight tool evidence. The workspace `read_file` operation itself only reads. |

The [lifecycle write map](session-lifecycle.md#disk-write-map) and [read map](session-lifecycle.md#disk-read-map) give the precise paths and exceptional cases. The upload itself reads records and emits socket bytes; its surrounding preparation and reply handling do the writes. There is no general journal rewrite at process exit.

## Why one append and one row read are insufficient

The main journal commits state transitions, the provider ledger records send and execution outcomes, the round archive holds transcripts, and prefix packs supply authenticated request records. Each serves a different reader. A pending request intent must survive a crash before the send; a reply must be admitted before the tool can run; the tool result must be recoverable before the next send; the transcript must become visible at completion. With separate files, the durable payload must precede the committed reference. Recovery needs a verified snapshot and tail, plus enough sidecar and prefix evidence to trust those references. Reading a single record is already possible for indexed data, but it neither replaces these checks nor supplies a stateless API with the rest of its selected history.

## Separate volume timing evidence

The earlier synthetic Chat volume comparison used one run per volume with concurrent compilation. Store open to reservation measured 148 ms internal and 24,039 ms external. Launch to first POST measured 369 ms internal and 45,121 ms external. Both completed two POSTs without retries, with the first response deliberately withheld for 2,002 ms. A four-second external process sample included `File::sync_all` under `session::context_recover::write_artifact`. The 348 `__fcntl` samples are not a count of sync calls, and the sample does not explain the entire volume gap. See the [probe notes](disk-probe/README.md) for the private evidence paths. These are separate timing trials, not the history-depth file snapshots or the heap experiment.

## Potential next targets

Measure repeated context publication, full-spine verification/copying and index re-encoding by call site. Check whether unchanged artifacts can be reused without weakening generation integrity or sync ordering. Measure warm sidecar checks separately from cold recovery and from older-round rereads during finalization. The main journal already uses a bound snapshot with suffix replay; do not count adding that mechanism as an improvement. See the [overview](session-map.md#next-targets) for the heap and selected-prefix targets and the invariants to preserve.
