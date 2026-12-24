# Session storage format 14

The shared journal reader changes sources covered by the session format guard.
That requires a new version even though the record layout has not changed.

Format 14 keeps historical rounds, branch records, provider transitions and replies,
sanitized spine payloads, policy events and the sent request prefix on disk rather than
retaining them in each turn process. Branch records and provider-turn facts are rows of
encrypted, content-addressed journal objects reached from one authenticated root, and a
session can roll over into a new journal when a request reaches the context limit. There is
no reader or migration for format 13 or older. The CLI refuses those sessions without
changing their stored bytes, with this message and a nonzero exit:
`Session uses storage format 13, but this build supports only format 14. Start a new
session or use a format-13 build to open this session. No files were changed.` A format
mismatch is reported apart from corruption, and no replacement session is created at that
ID. Before repinning workers for this release, run `llxprt-code-rs --session-state-versions`
and require exactly `{"session_state_versions":[14]}`.

## Files in a session directory

The session directory is under `<config>/code-rs-sessions/<id>`. Its top level holds the
session lock, the journal locator and the first journal, whose ID is `initial` and whose
generation is 0. Each rollover adds a child journal directory named `j` followed by 24
hexadecimal digits. Every journal, the first included, has its own copy of the per-journal
files below, its own root secret and its own nonce frontier. Round archive data and index
names include branch identifiers and sequence values.

Session level:

| File or directory | Purpose | Write pattern | Read bound |
| --- | --- | --- | --- |
| `.lock` | Serializes session-store operations across processes, for every journal. | Persistent lock file. | One small lock file. |
| `journal-locator` | Names the active journal: ID, generation, the branch, turn, round count and request count at the cut, a promotion tag and a binding to the journal directory, under an HMAC-SHA256 tag. | Created with the first journal. A rollover writes `.locator-<id>`, syncs it, renames it over the locator and syncs the session directory. | 4 KiB. |
| `j<hex>/` | A child journal created by a rollover. | Built in `.stage-j<hex>/`, synced, then renamed into place before the locator names it. | Opened only as the active journal or when named by `transcript --journal`. |

Per journal (the session directory itself for `initial`, `j<hex>/` for a child):

| File or directory | Purpose | Write pattern | Read bound |
| --- | --- | --- | --- |
| `journal-parent` | Child journals only: the parent journal's head, tagged like the locator. | Published once, before the child is renamed into place. | 4 KiB. |
| `session.manifest.json`, `snapshot-*.json`, `segment-*.log` | Journal format, the current and retained snapshot sets, the session header, the directory root and one authenticated commit record per transaction. | Append one commit frame per transaction. A new snapshot and segment start when the active segment would pass 240 KiB or holds 128 transactions. The manifest is replaced atomically and carries an HMAC-SHA256 `authentication` tag. | 256 KiB per manifest and per snapshot; 256 KiB and 128 transactions of active segment; 16 KiB per commit record. |
| `journal-pages/` | Immutable sealed journal objects: radix index pages, row values too large to inline, the sealed session header and staged provider replies. Each file is named by the SHA-256 of its stored bytes. | Each new object is written to `.page.tmp`, synced, renamed and the directory synced. Objects are never rewritten. | 16 KiB of plaintext per index page, 128 KiB per session header, 32 MiB per separate value or reply. |
| `journal-round-stage.json` | Names, under an HMAC tag, the branch whose round frames the latest round-appending transaction staged. | Replaced before that transaction writes round frames. | 1 KiB. |
| `round-data-*-s*.dat`, `round-index-*-head.json`, `round-index-*-p*.json` | Round payload frames and branch/ordinal index pages. | Append immutable round chunks; publish copy-on-write index pages of up to 40 rounds and a head. | Bounded frames/chunks and index pages; readers fetch selected rounds by index. |
| `provider-turn-ledger.log`, `provider-turn-ledger.manifest` | Provider send intent, stage, admission, rejection, completion and recovery transitions. A stage transition records the reply identity; the reply bytes are a separate journal object. | Append framed transitions, then publish the ledger manifest. Format 14 does not rotate the ledger; a journal keeps one ledger. | Bounded ledger frames and manifest; provider facts name the frames they need. |
| `context/committed/` | Active context generation: `manifest.json`, `sanitized` spine, policy/checkpoint data, `vault-manifest.json`, vault slot files, `request-prefixes.json`, `request-prefix-index.bin` and immutable `prefix-data-<n>.bin` packs. | Write a complete `.stage` generation, then rename it into `committed`; unchanged spine, policy log and vault files can be hard-linked from the prior generation. | Read limits include a 32 MiB spine, 32 MiB per vault slot, 100,000 vault slots, 8 MiB vault manifest, 1 MiB request-prefix metadata, 7 MiB request-prefix index (65,536 rows of 112 bytes), 64 packs and 2 GiB of pack data, 8 MiB policy events and checkpoints, and a 1 MiB context manifest. |
| `context/.prev/`, `context/.stage/` | Previous generation retained during publication, and unpublished work in progress. | `.prev` is moved aside as `.stage` is published; `.stage` is discarded on failed publication. | Recovery considers `committed` and `.prev`; it does not load `.stage`. |
| `context-vault-key` | Private per-journal root secret for deriving purpose-specific subkeys. | Created before the journal's first manifest. | 32 bytes. |
| `.context-nonce.lock`, `context-nonce-high-water` | Stable interprocess lock and authenticated next-unused counter. Outside all generation, retention and pruning paths. | Advance in blocks of 64 before sealing. | 44-byte versioned record, including its HMAC-SHA256 tag. |

The round archive, ledger and journal objects are separate from the transaction log.
Commit records bind them to session commits. Look-back reads archived rounds by branch and
ordinal. Branch records and provider-turn facts are read by key from the radix index. The
saved request prefix is not in the vault. See "Request prefixes" below.

## Journal objects and the directory index

Branch records, round frontiers and provider-turn facts are rows of two copy-on-write radix
indexes, `branches` and `provider`. The directory root holds both index roots with the
branch count, pending count, byte and tool totals, the latest completed branch and the ID
of the sealed session header. A row key is the SHA-256 of its JSON encoding, and the index
branches 16 ways on successive four-bit digits of that key. A leaf holds at most 24 rows
and 16 KiB; a larger leaf splits into a node. An encoded value of up to 4,096 bytes is
stored inline in its leaf. A larger value is sealed as its own object when it is put.

Each object is sealed with AES-256-GCM under a journal-object subkey derived from the
journal's `context-vault-key`, with a nonce from the reservation described below. The file
name is the SHA-256 of the nonce, ciphertext and tag. A reader checks the length bound, the
digest against the name and then the GCM tag before decoding. A transaction keeps the rows
it puts in memory. When it commits, it writes each changed page on the paths to those rows
once and returns the new root. Objects written before the commit record is durable are not
reachable from any committed root.

The `branches` index holds, per branch, the branch record with its round frontier, the round
frontier alone, an ordinal row, the highest attempt per turn, and a row from parent, turn
and prompt digest to the branch. A transaction loads only the branch it changes. An
explicit transcript read expands every branch.

The session header (session ID, format, provider epoch, the journal's first turn, working
directory with its device and inode, render contract publications and the next branch
sequence) is sealed as a control object when a branch is reserved or reclaimed, when a
render contract is published and when a snapshot is replaced. Replay takes the header from
that object.

The `provider` index holds one fact per send: the intent, its status, its ledger stage
reference with the reply object ID, and the number of ledger transitions, plus one row per
transition naming its ledger frame. Other rows count sends per branch, map tool call IDs to
sends, and keep calibration observations and the last admitted call per branch. A reply is
read from its object only when a caller needs it, after the referenced stage frame is
authenticated and shown to carry the same identity and no payload. Provider recovery for a
branch reads that branch's facts and the ledger frames they name. Transcript reads and the
retained-set check replay the whole ledger and compare each send with its fact.

When a send is rejected, or recovery marks an unfinished send indeterminate, its reply
object is listed as retired. The next snapshot rotation moves that list to expired. The
rotation after it deletes the expired objects once its manifest is published, because the
retained snapshot set can no longer reach them.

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
for example after an interruption between the two renames. `.stage` is never treated as
committed data. A missing committed manifest or invalid retained generation fails recovery
rather than silently resetting the context. Session-log and sidecar publication also syncs
data before publishing references or heads.

Each transaction appends one commit record to the active segment: the new directory root,
any provider-ledger reference, the round references it adds and the branch's round
frontier before them. The frame chains the previous frame digest, and the record carries
an HMAC-SHA256 tag over the session ID, sequence, previous digest and that content. The
snapshot records the directory root, the ledger frontier (generation, end offset, sequence
and head digest) and the session header. Each branch's round frontier (round count, a
rolling digest of the round index and the last round's location) is a row of the radix
index. The manifest names the snapshot by digest and each sealed segment by length and
digest. Recovery scans the snapshot and log without writing, checks every commit tag,
compares the round head of the branch named by `journal-round-stage.json` and the ledger
manifest with the frontier the scan proved, and only then applies repairs:

- Data past the proved frontier with no log reference is an unfinished append and is
  removed, together with a torn active-log tail.
- A head that lags a complete log reference is published, but only after the active log is
  synced once and the same frames are read and checked again.
- A head ahead of the proved frontier, a head behind the snapshot, a missing ledger manifest
  over a nonempty ledger, round references with no stage marker, or a digest or location
  mismatch is reported as corruption, and nothing is written.
- The retained snapshot set is used only when the current set cannot be read, and only if it
  proves exactly the installed frontier.

A failed append, including a full write whose sync fails, discards the in-memory state and
returns a "durability unknown" error without publishing anything; the next open resolves it.
An open inspects only the branch named by the stage marker. A full audit of a branch's
round archive (every index page and payload) runs when its head lags the proved frontier
or a retained set is used, when an explicit snapshot read finds a changed file stamp, and
at reservation and before each provider intent for the branch lineage the request builds
on.

## Journal rollover

When a request is over the context budget, or the provider reports a context-limit error,
the agent compacts the provider context. If the compacted request list fits the budget and
is smaller than before, the store promotes the session to a new journal. Otherwise the
locator is not changed and the turn fails with the context-limit error. A request is cut at
most once: the locator records the branch, round count and request count of the cut, and a
retry of that seed does not cut again.

Promotion runs under the session lock. It requires the transaction-log position read before
compaction to be unchanged, exactly one pending reservation, and every provider send of the
branch in the current journal to be rejected, or admitted with all tool executions
complete. It then:

1. Creates `.stage-j<hex>/` and writes a fresh journal there, with its own root secret,
   nonce mark and object directory. It holds only the continuing branch, under a new owner
   with no parent link and zeroed counters, and its provider epoch is one higher.
2. Copies the rounds the turn has completed so far, without thinking or continuation data,
   and records the compacted request list as the journal's first saved prefix.
3. Publishes `journal-parent` in the child and syncs the child directory.
4. Renames `.stage-j<hex>` to `j<hex>` and syncs the session directory.
5. Checks that the branch is still live in the old journal, writes and syncs
   `.locator-j<hex>`, renames it over `journal-locator`, marks the old handle stale and
   syncs the session directory. A failure after that rename is reported as installed with
   unconfirmed directory durability.

Test builds call a named fault hook after each step; the hook does nothing yet, and release
builds have no hooks. The turn continues on the new journal. Every locked store operation
first checks that its handle is not marked stale and that the locator still names its
journal (`Journal::check`). A process holding the old journal gets `session state changed
since reservation; retry` and cannot write to it.

A normal open reads the locator without taking the session lock and loads only the journal
it names; publication installs and syncs the child before it replaces the locator. Older
journals stay on disk and are read only by
`llxprt-code-rs transcript --session <id> --journal <journal-id>`, which walks back from the
active journal through `journal-parent` records whose tags verify and whose generations
decrease by one. `initial` names the first journal. Transcript JSON reports `journal_id`
and `generation`.

## What is encrypted and what remains plaintext

Vault slots, request-prefix frames, round archive payloads, provider ledger transitions,
sanitized spine payloads and journal objects (index pages, branch records, provider facts,
the sealed session header and provider replies) use AES-256-GCM. Each purpose has a
separate subkey derived from the journal's `context-vault-key`. Vault slots hold
quarantined ingress. Rounds and spine records can span independently authenticated
fragments. The encrypted frames authenticate framing and position, and the context
manifest authenticates the selected spine's exact stored extent, record count and
ciphertext digest. Checkpoint stamps use a separate derived HMAC over the named logical
prefix.

The journal locator, `journal-parent`, `journal-round-stage.json`, the session manifest and
each commit record carry HMAC-SHA256 tags under keys derived from a root secret; the
locator and parent records use the first journal's. The snapshot and sealed segments are
authenticated through the digests in the manifest. These records are not encrypted. The
snapshot holds the session header in plaintext, including the working directory path, and
commit records and snapshots show object IDs, branch counts, byte and tool totals, the
latest completed branch ID, and ledger and round references.

A store handle keeps the counters it has reserved but not used, keyed by the journal
directory's device and inode and its root secret, and lends them to every seal within one
locked operation. What remains returns to the handle when the operation ends, also when it
unwinds. A range has one holder at a time, and a failed allocation discards the rest of its
range. Every allocation takes the stable lock and checks that the root secret is unchanged
and that the mark has not moved below the range. Before issuing any nonce from a new range,
the writer syncs a private file containing the new upper bound, renames it over the mark,
and syncs the journal directory. Each nonce is the four bytes `56 31 31 00` followed by an
unsigned 64-bit big-endian counter. The allocator stops at 2^24 reserved counters per root
secret, including unused counters. Failed publication, crashes and dropped ranges do not
refund counters. Reading, linking or copying existing ciphertext does not advance the mark.
An initialized journal with missing or invalid reservation metadata cannot seal new data.

This guarantee covers crash recovery on the same durable store. Do not roll back the
reservation mark independently. A restored or forked directory that includes an old root
secret and mark must not be used for writes under that secret. The local MAC cannot
detect a replay of an older authentic mark; there is no restore or rekey workflow.

This protects the named payloads from readers without the root secret and rejects altered
encrypted frames. A copy that also contains the root secret can read them. File names,
identities, counts, lengths, offsets, framing and access patterns remain visible. The
snapshot header, commit metadata, round index heads and pages, policy events, checkpoint
metadata and envelope summaries are outside these codecs. Related content can still appear
in plaintext elsewhere. This is neither whole-session encryption nor rollback protection.
Treat the entire session directory as sensitive data.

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
An unchanged `events.log` can be linked into the staged generation. A publication with an
uncertain outcome invalidates the live context so the next operation reopens from disk.

The open store keeps the session header, the directory root and replay metadata. Branch
rows, provider facts and reply payloads are read from journal objects when needed. The
cold integrity scans still read the active journal's history once, including every
reachable request record, and reservation and each provider intent read and authenticate
every archived round of the lineage they build on. The materialized request list still
uses heap space for routes that have not moved to the prefix cursor, and that list grows
with the selected conversation.

## Store operation telemetry

Telemetry version 3 reports, per locked store operation, the bytes read and written for
snapshots, segments, the manifest and objects. `object_read_bytes` and
`object_written_bytes` count journal objects and round archive segments. Provider ledger
frames are counted with the segment bytes because the ledger file name ends in `.log`. The
locator, parent record, stage marker, nonce mark and round index files are not counted. See
`docs/telemetry.md`.

## Known limits and follow-ups

- Format 14 writes immutable copy-on-write journal objects and nothing reclaims unreachable
  objects yet. On the disk probe fixture (64 B, release builds) the session directory at
  exit was 271,521 B vs 55,263 B for format 12 with one prior turn and 577,060 B vs
  104,590 B with four prior turns.
- On the summary-caller deadline fixture a turn issues 237 full-file syncs vs 218 for
  format 12.
- The Stage 3 publication fault matrix with process kills and a lost-unsynced-write
  filesystem model is not yet implemented. Only fault hooks exist; `fault()` in
  `src/session/journal/tests.rs` is a no-op hook.
- Nothing removes older journals, a `.stage-j<hex>` directory left by an interrupted
  rollover, or an installed `j<hex>` directory that no locator names.
- Retired provider reply objects stay on disk until the second snapshot rotation after
  they are retired.
- Allocator retention: asking the macOS allocator to release free pages
  (`malloc_zone_pressure_relief`) after setup, between model rounds, or before exit released
  nothing measurable at 5, 20 or 80 turns, so no such call is made. An alternative allocator
  has not been tried.
