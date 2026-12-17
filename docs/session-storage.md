# Session storage format 12

Format 12 keeps historical rounds, provider transitions, sanitized spine payloads,
policy events and the sent request prefix on disk rather than retaining them in each turn
process. There is no reader or migration for format 11 or older. The CLI refuses those
sessions without changing their stored bytes, with this message and a nonzero exit:
`Session uses storage format 11, but this build supports only format 12. Start a new
session or use a format-11 build to open this session. No files were changed.` A format
mismatch is reported apart from corruption, and no replacement session is created at that
ID. Before repinning workers for this release, run `llxprt-code-rs --session-state-versions`
and require exactly `{"session_state_versions":[12]}`.

## Files in a session directory

The session directory is under `<config>/code-rs-sessions/<id>`. Names below are the
format-12 artifacts; round archive data and index names include branch identifiers and
sequence values.

| File or directory | Purpose | Write pattern | Read bound |
| --- | --- | --- | --- |
| `.lock` | Serializes session-store operations across processes. | Persistent lock file. | One small lock file. |
| `session.manifest.json`, `snapshot-*.json`, `segment-*.log` | Session format, snapshots, branch metadata and committed event references. | Append framed events; publish snapshot/segment manifest generations. | Session-log frames and snapshots are bounded by the session-store limits. |
| `round-data-*-s*.dat`, `round-index-*-head.json`, `round-index-*-p*.json` | Round payload frames and branch/ordinal index pages. | Append immutable round chunks; publish copy-on-write index pages and a head. | Bounded frames/chunks and index pages; readers fetch selected rounds by index. |
| `provider-turn-ledger.log`, `provider-turn-ledger.manifest`, later `provider-turn-ledger-<generation>.log` and `.manifest` | Provider send, reply, execution and completion transitions. | Append framed transitions, then publish the ledger manifest; each snapshot rotation starts a new generation from the current provider state. | Bounded ledger frames and manifest; transitions replay from the saved cursor. |
| `context/committed/` | Active context generation: `manifest.json`, `sanitized` spine, policy/checkpoint data, `vault-manifest.json`, vault slot files, `request-prefixes.json`, `request-prefix-index.bin` and immutable `prefix-data-<n>.bin` packs. | Write a complete `.stage` generation, then rename it into `committed`; unchanged spine, policy log and vault files can be hard-linked from the prior generation. | Read limits include a 32 MiB spine, 32 MiB per vault slot, 100,000 vault slots, 8 MiB vault manifest, 1 MiB request-prefix metadata, 7 MiB request-prefix index (65,536 rows of 112 bytes), 64 packs and 2 GiB of pack data, 8 MiB policy events and checkpoints, and a 1 MiB context manifest. |
| `context/.prev/`, `context/.stage/` | Previous generation retained during publication, and unpublished work in progress. | `.prev` is moved aside as `.stage` is published; `.stage` is discarded on failed publication. | Recovery considers `committed` and `.prev`; it does not load `.stage`. |
| `context-vault-key` | Private per-session root secret for deriving purpose-specific subkeys. | Created before the first session manifest. | 32 bytes. |
| `.context-nonce.lock`, `context-nonce-high-water` | Stable interprocess lock and authenticated next-unused counter. Outside all generation, retention and pruning paths. | Advance in blocks of 64 before sealing. | 44-byte versioned record, including its HMAC-SHA256 tag. |

The round archive and ledger are separate from the session event log. Event references
bind them to session commits. Look-back reads archived rounds by branch and ordinal.
Provider recovery reads the ledger incrementally from its cursor. The saved request prefix
is not in the vault. See "Request prefixes" below.

## Request prefixes

A saved prefix is the neutral request list a branch last sent. Each request is one record:
its compact JSON, split into frames of at most 64 KiB (84 bytes of overhead per frame),
each frame sealed with AES-256-GCM under its own reserved nonce. Frame associated data
binds the session, the branch and epoch that sealed the record, its index and the digest of
the previous record; each frame header also carries the digest of the previous frame of the
same record. Reordering, dropping, truncating or splicing frames or records, or moving a
record to another chain, branch, epoch or session, fails authentication.

Records live in immutable packs. `request-prefix-index.bin` lists every distinct reachable
record in fixed 112-byte rows sorted by record digest (digest, predecessor, branch handle,
epoch, index, pack, offset, length). `request-prefixes.json` holds the pack lengths, a
branch dictionary and one head per saved branch: epoch, record count, JSON array length and
the digest of the last record. The context manifest carries an HMAC over both files for the
generation, so the index and heads cannot be swapped under a chosen head. Counts, lengths,
origins and sharing stay visible; payloads and their digests do not reveal plaintext. This
is not rollback protection against replacing a whole authentic generation.

- An append seals only new records. The first one names the previous tail digest.
- A checkpoint allocates a new epoch, reuses the longest unchanged leading run at its
  original coordinates and seals everything from the first change. A shortened or unchanged
  cut seals nothing.
- A fork starts from its parent's exact head and shares its records by reference.
- A publication that seals writes one new pack and hard-links unchanged packs (or copies
  them byte for byte when a link fails). Packs no record reaches are dropped. Past 64 packs
  or 2 GiB the reachable records are copied, checked against the index, into one pack.
- Recovery verifies the proof, checks every head chain and extent, then authenticates each
  reachable record once without keeping any payload.

Readers pin one head (`pin_prefix(branch, epoch, tail)`): the pin holds the ordered rows and
open pack handles, so later publication or cleanup cannot change what it reads. Its cursor
yields one request at a time and authenticates each record before yielding it; any failure
poisons the cursor and it never skips a record. Per cursor, at most 32 MiB of encoded
record and one 64 KiB frame are held while a record is assembled, plus a 64 MiB decode
budget (an estimate made before allocation from encoded bytes and a fixed cost per JSON
value, not a measurement of the parser), regardless of prefix length: 96 MiB plus 64 KiB.
Limits: 32 MiB of JSON per record, 16,384 records and 512 MiB of array bytes per branch and
epoch, 65,536 distinct records per generation. The writer applies the same decode budget, so
it cannot commit a record the reader must refuse.

Callers that still need a vector (the provider routes that have not moved to the cursor, and
compaction) collect up to 128 MiB of estimated decoded history; compaction charges its
candidate and at most 32 MiB of compaction facts separately, and refuses the send without a
checkpoint when a cap is exceeded.

## Publication and recovery

A context writer prepares the files in `context/.stage/`, syncs the artifacts, writes the
generation manifest, then moves `committed` to `.prev` and `.stage` to `committed`. Recovery
validates the selected generation. It considers `.prev` only when `committed` is absent,
for example after an interruption between the two renames. `.stage` is never treated as committed data. A missing committed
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

Vault slots, request-prefix frames, round archive payloads, provider ledger transitions and
rotated bases, and sanitized spine payloads use AES-256-GCM. Each purpose has a separate
format-12 subkey derived from `context-vault-key`. Vault slots hold quarantined ingress. Rounds, ledger bases and spine records can span independently
authenticated fragments. The encrypted frames authenticate framing and position, and
the context manifest authenticates the selected spine's exact stored extent, record
count and ciphertext digest. Checkpoint stamps use a separate derived HMAC over the
named logical prefix.

Before issuing any new nonce from a range, the writer takes the stable lock, syncs a
private file containing the new upper bound, renames it over the mark, and syncs the
session directory. Each nonce is the four bytes `56 31 31 00` followed by an unsigned
64-bit big-endian counter. The allocator stops at 2^24 reserved counters per root secret,
including unused counters. Failed publication, crashes and dropped ranges do not refund
counters. Reading, linking or copying existing ciphertext does not advance the mark. An initialized
session with missing or invalid reservation metadata cannot seal new data.

This guarantee covers crash recovery on the same durable store. Do not roll back the
reservation mark independently. A restored or forked directory that includes an old root
secret and mark must not be used for writes under that secret. The local MAC cannot
detect a replay of an older authentic mark; there is no restore or rekey workflow.

This protects the named payloads from readers without the per-session root secret and
rejects altered encrypted frames. A copy that also contains the root secret can read
them. File names, identities, counts, lengths, offsets, framing and access patterns
remain visible. Session and transcript files, references, policy events, checkpoint
metadata and envelope summaries are outside these codecs. Related content can still
appear in plaintext elsewhere. This is neither whole-session encryption nor rollback
protection. Treat the entire session directory as sensitive data.

## Context history and memory

Context recovery verifies the selected spine frame by frame and retains a file descriptor,
logical ranges and fragment metadata rather than historical payloads. After this scan, a
page read fetches and authenticates only the fragments covering that page, even if the
generation path has since rotated. A publisher links an unchanged verified spine or copies
the verified ciphertext prefix and seals only the appended records. It switches the live
reader to the new generation only after publication succeeds.

Recovery also streams and validates `events.log` within its 8 MiB read bound, restoring
the maximum logical time without replaying events into the governor. Epoch accounting and
the terminal outcome are restored separately. Publication preserves the existing event bytes
and appends only pending events, which are discarded from memory after a successful commit.
An unchanged journal can be linked into the staged generation. A publication with an
uncertain outcome invalidates the live context so the next operation reopens from disk.

The cold integrity scans still read the history once, including every reachable request
record. The provider-turn cache and the materialized request list still use heap space for
routes that have not moved to the prefix cursor, and that list grows with the selected
conversation.

## Known limits and follow-ups

- Allocator retention: asking the macOS allocator to release free pages
  (`malloc_zone_pressure_relief`) after setup, between model rounds, or before exit released
  nothing measurable at 5, 20 or 80 turns, so no such call is made. An alternative allocator
  has not been tried.
- Cleared provider replies stay on disk until the next two snapshot rotations. Each rotation
  starts a new ledger generation from the current provider state, in which cleared replies
  are already empty, and generations that no retained snapshot set references are deleted.
