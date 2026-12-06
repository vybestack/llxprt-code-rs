# Session storage format 10

Format 10 keeps historical rounds and provider transitions on disk so each turn process
can read the records it needs without loading the full transcript into memory. There is no
reader or migration for format 9 or older. The CLI refuses a v9 session; start a new
session.

## Files in a session directory

The session directory is under `<config>/code-rs-sessions/<id>`. Names below are the
format-10 artifacts; round archive data and index names include branch identifiers and
sequence values.

| File or directory | Purpose | Write pattern | Read bound |
| --- | --- | --- | --- |
| `.lock` | Serializes session-store operations across processes. | Persistent lock file. | One small lock file. |
| `session.manifest.json`, `snapshot-*.json`, `segment-*.log` | Session format, snapshots, branch metadata and committed event references. | Append framed events; publish snapshot/segment manifest generations. | Session-log frames and snapshots are bounded by the session-store limits. |
| `round-data-*-s*.dat`, `round-index-*-head.json`, `round-index-*-p*.json` | Round payload frames and branch/ordinal index pages. | Append immutable round chunks; publish copy-on-write index pages and a head. | Bounded frames/chunks and index pages; readers fetch selected rounds by index. |
| `provider-turn-ledger.log`, `provider-turn-ledger.manifest` | Provider send, reply, execution and completion transitions. | Append framed transitions, then publish the ledger manifest. | Bounded ledger frames and manifest; transitions replay from the saved cursor. |
| `context/committed/` | Active context generation: `manifest.json`, `sanitized` spine, policy/checkpoint data, `vault-manifest.json`, vault slot files and `request-prefixes.json`. | Write a complete `.stage` generation, then rename it into `committed`; unchanged vault files can be hard-linked from the prior generation. | Read limits include a 32 MiB spine, 32 MiB per vault slot, 100,000 vault slots, 8 MiB vault manifest, 8 MiB request-prefix metadata, 8 MiB policy events and checkpoints, and a 1 MiB context manifest. |
| `context/.prev/`, `context/.stage/` | Previous generation retained during publication, and unpublished work in progress. | `.prev` is moved aside as `.stage` is published; `.stage` is discarded on failed publication. | Recovery considers `committed` and `.prev`; it does not load `.stage`. |
| `context-vault-key` | Private per-session key material for vault encryption, stored beside `context/`. | Created once for the session. | Fixed-length key file. |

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

<!-- update when B3/B4 and B8 land -->
The round archive and provider ledger rely on session-log references and their published
sidecar heads/manifests to identify committed records. Recovery checks frame structure,
references and bounds, but the branch is still adding an independent durable sidecar
commit frontier for every crash and fallback case. Until that work lands, corruption or
ambiguous recovery can be refused; do not assume every damaged-sidecar scenario can be
repaired automatically.

## What is encrypted and what remains plaintext

Vault slot payloads are encrypted with AES-256-GCM. A private key file named
`context-vault-key` is stored beside the session context directory. This protects slot
contents when read through the vault. Copying both the session and its key does not provide
separation between them.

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
- Durable nonce reservation is not implemented. The vault's nonce allocation behavior is
  inherited from main, including its rollback and abandoned-publication limitation.
- Vendored SerdesAI still constructs the provider request body in memory. Provider message
  values and the serialized body can coexist during a request.
- Request quoting still creates a copy of the outgoing request list. A quoting refactor could
  reduce this overlap.
- The spine and policy event history are loaded into memory for the process rather than
  read on demand.
- Allocator retention has not been separately optimized or tested with an alternative
  allocator.
<!-- update when B3/B4 and B8 land -->
Provider-ledger compaction for cleared reply payloads is still being completed. Until it
lands, cleared replies may remain in older ledger bytes; do not treat a logical clear as
physical removal from the file.
