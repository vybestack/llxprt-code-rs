# Session storage format 11

Format 11 keeps historical rounds and provider transitions on disk so each turn process
can read the records it needs without loading the full transcript into memory. There is no
reader or migration for format 10 or older. The CLI refuses those sessions without changing
their stored bytes. Use a new session or keep the older worker for its existing sessions.
Before repinning workers for this release, run `llxprt-code-rs --session-state-versions`
and require exactly `{"session_state_versions":[11]}`.

## Files in a session directory

The session directory is under `<config>/code-rs-sessions/<id>`. Names below are the
format-11 artifacts; round archive data and index names include branch identifiers and
sequence values.

| File or directory | Purpose | Write pattern | Read bound |
| --- | --- | --- | --- |
| `.lock` | Serializes session-store operations across processes. | Persistent lock file. | One small lock file. |
| `session.manifest.json`, `snapshot-*.json`, `segment-*.log` | Session format, snapshots, branch metadata and committed event references. | Append framed events; publish snapshot/segment manifest generations. | Session-log frames and snapshots are bounded by the session-store limits. |
| `round-data-*-s*.dat`, `round-index-*-head.json`, `round-index-*-p*.json` | Round payload frames and branch/ordinal index pages. | Append immutable round chunks; publish copy-on-write index pages and a head. | Bounded frames/chunks and index pages; readers fetch selected rounds by index. |
| `provider-turn-ledger.log`, `provider-turn-ledger.manifest`, later `provider-turn-ledger-<generation>.log` and `.manifest` | Provider send, reply, execution and completion transitions. | Append framed transitions, then publish the ledger manifest; each snapshot rotation starts a new generation from the current provider state. | Bounded ledger frames and manifest; transitions replay from the saved cursor. |
| `context/committed/` | Active context generation: `manifest.json`, `sanitized` spine, policy/checkpoint data, `vault-manifest.json`, vault slot files and `request-prefixes.json`. | Write a complete `.stage` generation, then rename it into `committed`; unchanged vault files can be hard-linked from the prior generation. | Read limits include a 32 MiB spine, 32 MiB per vault slot, 100,000 vault slots, 8 MiB vault manifest, 8 MiB request-prefix metadata, 8 MiB policy events and checkpoints, and a 1 MiB context manifest. |
| `context/.prev/`, `context/.stage/` | Previous generation retained during publication, and unpublished work in progress. | `.prev` is moved aside as `.stage` is published; `.stage` is discarded on failed publication. | Recovery considers `committed` and `.prev`; it does not load `.stage`. |
| `context-vault-key` | Private per-session root secret for deriving purpose-specific subkeys. | Created before the first session manifest. | 32 bytes. |
| `.context-nonce.lock`, `context-nonce-high-water` | Stable interprocess lock and authenticated next-unused counter. Outside all generation, retention and pruning paths. | Advance in blocks of 64 before sealing. | 44-byte versioned record, including its HMAC-SHA256 tag. |

The round archive and ledger are separate from the session event log. Event references
bind them to session commits. Look-back reads archived rounds by branch and ordinal.
Provider recovery reads the ledger incrementally from its cursor. The saved request prefix
is stored as branch deltas in `request-prefixes.json` and its referenced vault slots; a
matching branch prefix can be reused without rebuilding prior requests.

## Publication and recovery

A context writer prepares the files in `context/.stage/`, syncs the artifacts, writes the
generation manifest, then moves `committed` to `.prev` and `.stage` to `committed`. Recovery
validates the committed generation and can use a valid `.prev` generation if the committed
generation is torn. `.stage` is never treated as committed data. A missing committed
manifest or invalid retained generation fails recovery rather than silently resetting the
context. Session-log and sidecar publication also syncs data before publishing references
or heads.

Each session snapshot records how far the round archive and provider ledger were
committed: the ledger generation, end offset, sequence and head digest, and for each branch
the round count, a rolling digest of the round index and the last round's location.
Session-log references advance that frontier. Recovery scans the snapshot and log without
writing, compares every installed round head and the ledger manifest with the frontier the
scan proved, and only then applies repairs:

- Data past the proved frontier with no log reference is an unfinished append and is
  removed, together with a torn active-log tail.
- A head that lags a complete log reference is published, but only after the active log is
  synced once and the same frames are read and checked again.
- A head ahead of the proved frontier, a head behind the snapshot, a missing ledger manifest
  over a nonempty ledger, or a digest or location mismatch is reported as corruption, and
  nothing is written.
- The retained snapshot set is used only when the current set cannot be read, and only if it
  proves exactly the installed frontier.

A failed append, including a full write whose sync fails, discards the in-memory state and
returns a "durability unknown" error without publishing anything; the next open resolves it.
Round heads also keep file metadata stamps for sealed index pages and segments, so a missing
or replaced older file triggers a full audit of that branch while a clean open reads only
the rounds referenced by the active log.

## What is encrypted and what remains plaintext

Vault slot payloads, including request-prefix segments and quarantined ingress, use
AES-256-GCM with a format-11 subkey derived from `context-vault-key`. Copying both the
session and its root secret does not protect the slot contents.

Before issuing any new nonce from a range, the writer takes the stable lock, syncs a
private file containing the new upper bound, renames it over the mark, and syncs the
session directory. Each nonce is the four bytes `56 31 31 00` followed by an unsigned
64-bit big-endian counter. The allocator stops at 2^24 reserved counters per root secret,
including unused counters. Failed publication, crashes and dropped ranges do not refund
counters. Reads and links of existing slot files do not advance the mark. An initialized
session with missing or invalid reservation metadata cannot seal new data.

This guarantee covers crash recovery on the same durable store. Do not roll back the
reservation mark independently. A restored or forked directory that includes an old root
secret and mark must not be used for writes under that secret. The local MAC cannot
detect a replay of an older authentic mark; there is no restore or rekey workflow.

The round archive, provider-turn ledger, sanitized spine, session metadata and context
metadata remain plaintext on disk. This includes prompts, serialized round content, provider
replies and transition data where present. Encryption of the round archive, ledger and spine
is not implemented. Main also does not encrypt those records. Treat the session directory
as sensitive data and apply the same access controls as the workspace.

## Memory per turn process

A process retains a session spine, policy events, a provider-turn cache and the outgoing
request list while it runs. It also needs provider conversion and quoting working data.
Rounds and provider transitions are read on demand instead of keeping the complete history
resident. The outgoing request list and provider request body are still sized with the
selected conversation.

The memory report measured peak RSS for a process handling 8 KiB of tool output per turn:

| Turns | Peak RSS |
| ---: | ---: |
| 5 | 14.6 MiB |
| 20 | 19.3 MiB |
| 80 | 36.3 MiB |
| 160 | 61.9 MiB |

These are the OpenAI measurements on the lazy-context branch. The report says main fails to
reopen at about 21 to 22 turns with 8 KiB per turn because the context vault exceeds its
read bound. The branch's peak live heap at 80 turns was 15 MiB, with a 1.5 MiB request.

## Known limits and follow-ups

- Encryption of the round archive, provider ledger and spine is not implemented. Main
  leaves these records unencrypted too.
- Vendored SerdesAI still constructs the provider request body in memory. Provider message
  values and the serialized body can coexist during a request.
- The spine and policy event history are loaded into memory for the process rather than
  read on demand.
- Allocator retention: asking the macOS allocator to release free pages
  (`malloc_zone_pressure_relief`) after setup, between model rounds, or before exit released
  nothing measurable at 5, 20 or 80 turns, so no such call is made. An alternative allocator
  has not been tried.
- Cleared provider replies stay on disk until the next two snapshot rotations. Each rotation
  starts a new ledger generation from the current provider state, in which cleared replies
  are already empty, and generations that no retained snapshot set references are deleted.
  This matches main's retention boundary.
