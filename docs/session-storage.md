# Session storage format 19

A session has one encrypted, append-only log per generation. Every generation
stays on disk, unchanged, after a compression. For example, after one
successful compression the configuration home contains:

```text
code-rs-sessions/
  .key
  demo.0001.log
  demo.0002.log
```

`.key` is shared by sessions in this root. Back it up securely with the logs.
Losing it makes the records unreadable. Anyone who can read it and the logs can
read the session. When a log already exists, a missing key is an error. The
writer does not silently generate a replacement.

Use `llxprt-code-rs --session-state-versions` to check support without opening
a session. This build reads and writes only format 19. It refuses an existing
session directory before creating a key or repairing a log. Use a matching
build to read older sessions, or start a fresh session under another name.
There is no conversion on open. The envelope's `session_dir` remains the
logical path `<config>/code-rs-sessions/demo`; the CLI does not create it.

## Tool permissions on resume

When the user changes tool permissions, the worker records a `SystemHead`
policy change and the replacement system message before the first send.
The selected branch inherits the latest such message on its parent chain.
It keeps the other messages, including compression summaries and tool results,
and starts a new cache epoch. A change to the nonzero call limit alone keeps
the existing instructions. Reading a history page or estimating a draft never
publishes a change.

## Discovery and ownership

A CLI session name is 1 to 64 ASCII letters, digits, hyphens or underscores.
File generation numbers start at 1, in decimal with at least four digits. The
store discovers files by name, checks the spelling and numeric order, and
accepts any run of one or more consecutive generations. A file's header must
agree with its name. The request's logical generation starts at zero. Journal
IDs, branch labels such as `b3` and provider tool IDs are independent of byte
offsets.

The writer creates the root with mode `0700` and files with mode `0600`.
It opens files relative to a directory descriptor without following symlinks.
Logs and the key must be regular files owned by the effective user, with one
link and no group or other permissions. The open descriptor must still match
the directory entry. New headers and keys are written to private temporary
files, synced and renamed without replacement, then the directory is synced.

The CLI takes a nonblocking exclusive advisory lock on the generation file and
keeps it through the turn, tool execution and terminal output. A newly created
log is locked before publication. `transcript` and `verify` also need exclusive
locks, even though they open read-only. A competing open returns `session busy`.
Process exit releases the lock. No timeout or periodic renewal transfers it.

## Bytes on disk

[The format definitions](../src/session/log_file/format.rs) use little-endian
integers. Each file begins with this 64-byte header:

| Byte offsets, inclusive | Contents |
| --- | --- |
| 0..7 | ASCII `LLXSLOG` and a zero byte |
| 8..9 | Version 19 (`u16`) |
| 10..15 | Zero |
| 16..31 | Random 16-byte file salt |
| 32..39 | File generation (`u64`, nonzero) |
| 40..47 | Creation time in Unix seconds (`u64`) |
| 48..63 | Zero |

Each record starts with a 28-byte clear header. Offsets below are relative to
that record. A frame occupies `N + 52` bytes, where `N` is the encrypted body
length. There is no padding between frames.

| Bytes | Contents |
| --- | --- |
| 0..3 | `N` (`u32`), at most 64 MiB |
| 4 | Record kind (`u8`) |
| 5..7 | Zero |
| 8..15 | Logical back link (`u64` absolute file offset, zero if absent) |
| 16..27 | Random 12-byte nonce |
| Next `N` | Encrypted JSON body |
| Next 16 | AES-256-GCM authentication tag |
| Last 8 | `N` again (`u32`), then ASCII `SL19` |

The repeated length and magic allow a backward walk from the end. A nonzero
back link points to an earlier record in the same file. For example, a
`TurnStart` links to the selected parent, which can skip intervening attempts.
The physical authentication chain always follows append order, across branches.

[Key derivation](../src/session/log_file/key.rs) uses HKDF-SHA256 with the
32-byte user key, the file salt and the info bytes `llxprt/session-log/v19`
followed by a zero byte and the session name. Each record gets a new OS-random
nonce. [The codec](../src/session/log_file/frame.rs) authenticates the file
header, record header, absolute record offset (`u64`) and preceding physical
tag, in that order. The first record uses 16 zero bytes for the preceding tag.
The trailer is checked against the header. Names, sizes, kinds, offsets and
creation times remain visible. Encryption does not hide access patterns.

## Records and limits

The [typed payloads](../src/session/log_file/records.rs) have these limits on
encoded JSON, including escaping. A provider response that fits its transport
limit can still be too large when encoded in a record.

| Kind | Body limit | Purpose |
| --- | ---: | --- |
| 1 `Seed` | 64 MiB | Predecessor name and final tag, active turn, carried rounds, IDs, counters, policy and context at a cut |
| 2 `TurnStart` | 4 MiB | Branch, parent, turn, attempt, prompt, settings and workspace identity |
| 3 `Message` | 64 MiB | System, user, assistant or tool-return message for request history, and the positions of tool arguments that were raw text |
| 4 `SendIntent` | 8 KiB | Request identity, hashes, class, allowance, prefix and retry ordinal |
| 5 `Reply` | 64 MiB | Admitted response, usage, ordered execution intents, and the serving and failed OAuth bucket names |
| 6 `ToolStart` | 4 KiB | Call ID, name, argument digest and read-only flag |
| 7 `ToolResult` | 64 MiB | Tool outcome, optional compact text and any sanitized admission with checkpoint and events |
| 8 `Policy` | By payload | Render binding, digest floor, checkpoint, epoch, usage or copied evidence |
| 9 `Telemetry` | 1 MiB | Terminal observations or tagged retry and rejection entries |
| 10 `TurnEnd` | 8 MiB | Outcome, totals and links for the attempt |
| 11 `Head` | 256 KiB | Current and completed tips, next branch sequence, workspace, policy and context |

A policy value is limited to 64 KiB, a [tagged policy delta](../src/session/log_file/policy.rs)
to 64 KiB plus 64 bytes, and a [copied sanitized span](../src/session/log_file/evidence.rs)
to 64 MiB. The prompt limit is 512 KiB. The reducer accepts up to 4,096 calls
in a reply, with IDs of at most 256 bytes and tool names of at most 64 bytes.
The `SessionState` view validator allows up to 4,096 branches and 20,000 tool
entries. The [turn byte budgets](../src/limits.rs) allow 1 MiB each of assistant
content and arguments, and 16 MiB of tool output. Raw quarantine bytes never
enter the log. The return `Message` stores the live text. Its `back` link points
to the `ToolResult`, which stores compact text only when the two differ.
Evidence reads follow the admission chain to each return `Message`, then its
authenticated `back` link to the admission metadata. A drop verdict keeps the
sanitized evidence in the admission because the message contains only a stub.

## Container sessions

The host reserves the first generation path as a private directory for a
container session. For session `review`, `review.0001.log/binding.json` names
the environment and generation. The directory contains its own
`code-rs-sessions` store. Both execution modes use the format 19 journal.
Local sessions keep their original paths and keys. A client without container
support cannot open a directory as a writable generation file.

Keep the whole directory when backing up a container session. An incomplete
claim or an unreadable binding stops the turn. Transcript and verify resolve
the private journal without consulting the container runtime.

### Check compatibility with the pre-container clients

Run from the repository root. Set `PROOF_DIR` to a fresh absolute directory
outside the workspace with room for both archived sources and their builds.

```sh
set -eu
mkdir -p "${PROOF_DIR:?set PROOF_DIR}"
cargo build --offline --locked --bin llxprt-code-rs --target-dir "$PROOF_DIR/candidate"
export LLXPRT_CANDIDATE_BIN="$PROOF_DIR/candidate/debug/llxprt-code-rs"
for rev in f186f6cfa91126370898fc49b0264e37add6c00c d53396ca3722ff1eda3b4d65ab1ebce3e2558caa; do
  old="$PROOF_DIR/$rev"
  mkdir "$old"
  git archive "$rev" | tar -x -C "$old"
  cp scripts/container-session-proof.rs "$old/tests/container_session_proof.rs"
  (cd "$old" && cargo test --offline --locked --target-dir "$old/target" --test container_session_proof)
done
```

The older clients write formats 17 and 18. The candidate must refuse each local
journal without changing any files, and the client that wrote it must still be
able to replay it. Neither old client may append a local turn to a container
session.

## When a turn becomes durable

The [turn writer](../src/session/log_file/turn.rs) checks transitions before
appending. The normal sync boundaries are:

1. `TurnStart`, initial messages and any staged policy changes share the first
   `SendIntent` sync. Each provider send requires a fresh synced intent before
   dispatch. A scheduled stream retry shares the next send's sync.
2. A tool-bearing `Reply`, its assistant `Message` and all `ToolStart` records
   in the batch sync together before the first tool runs.
3. Each `ToolResult` and its return `Message` sync together before continuing.
4. A final no-tool reply and message need no separate sync. Terminal telemetry,
   `TurnEnd` and `Head` close the turn with one sync, including on failure.

A successful text-only turn uses two turn syncs. With `n` single-tool rounds
followed by a final answer it uses `2 + 3n`, excluding initialization, retries,
repair and compression. An uncertain write or sync stops the writer. Reopen to
resolve what reached disk before attempting more work.

## Compression and restart

A successful compression creates a successor. Ordinary appends and ineffective
reductions do not rotate the log. The writer syncs the current file and syncs
the directory before creating the successor. It retains the current lock while
it writes the new `Seed`, selected messages, policy and `Head`, then syncs the
successor and directory before switching. Earlier rounds and older tool output
are not copied. The successor refers to them by generation and offset, so a
session needs all of its log files and reports the name of a missing one when
it has to read it. Older generations stay on disk, unchanged. The seed must
match the predecessor's name and final tag. A writer can discard an unfinished
successor without a `Head` when the predecessor is available. Transcript reads
report the incomplete rollover rather than repairing it.

[Recovery](../src/session/log_file/recovery.rs) checks the tail and scans back
to `Head`. A backward scan is bounded by two maximum frames, or
`2 * (64 MiB + 52 bytes)`. The writer reserves room for the closing records
when checking the turn budget. A plausible incomplete final append can be
truncated to the last checked boundary and synced by a writer. Encountering a bad complete
frame, authentication failure or exceeded scan limit fails the open. The
transcript can preview the checked prefix of a torn append without changing it.

The store [replays the suffix](../src/session/log_file/recover.rs) after the
last head. A valid `TurnEnd` missing its `Head` needs only that head. An
unresolved send or tool start yields an interrupted attempt. A `ToolResult`
without its return `Message` leaves the call pending and publishes no evidence. Recovery never
reissues the old permit or invents a tool result. A complete, nonblank
conversation stop and its message without terminal telemetry can be finalized
locally by a matching turn, parent and prompt. Otherwise the writer closes an
abandoned attempt as interrupted. Read-only inspection computes its view in
memory. A completed matching turn replays without a network request only on
the selected lineage. Select a sibling explicitly with `--branch`.

## What gets checked

```sh
llxprt-code-rs transcript --session demo --json
llxprt-code-rs transcript --session demo --previous
llxprt-code-rs verify --session demo
```

Normal access authenticates the records it reads. Opening checks the active
tail, head, recovery suffix and applicable generation link. Request history
follows the selected chain and authenticates messages as it reads them. A
random read uses the preceding tag bytes without recursively reading every
earlier body. Damage in an unselected branch can therefore go unnoticed.
Listing all attempts can read branches a normal turn skips. `--previous` reads
the immediate predecessor. `--journal ID` searches every older generation for
the journal with that ID.

[`verify`](../src/session/log_file/verify.rs) walks every generation from
byte 64 in physical order. It checks framing, lengths, kinds, reserved bytes,
all authentication tags, back links to known earlier frame starts and
generation links. It rechecks the file list and reports incomplete tails rather
than repairing them. It checks physical integrity, not every application-level
transition or the effects of a command. Changed, moved, swapped or missing
interior records break authentication. Without an external record of the last
known state, a valid suffix truncation or rollback to a whole older valid copy
can escape detection.
