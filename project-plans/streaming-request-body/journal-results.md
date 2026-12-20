# Journal implementation: measured results

Measurements of the format 13 journal on `local/428-activation`, taken on 2026-12-19
on an APFS USB SSD (macOS, ARM64). Baseline is format 12 at `8852db73` (release
sha256 `8d417f04…2fee`). Candidate release `d98f18c8…7971` was built at `b06c3a83`.
Later commits on the branch change only format refusal and documentation. Raw
outputs stay outside the repository with the private fixtures. They are cited
here as `evidence/<dir>`.

## Verification at `b06c3a83`

Formatting, `cargo xtask quality` (408 production files, 0 violations), compat,
coupling check against `724b93d1` and Clippy with `-D warnings` passed. The full
suite with four test threads ran 90 binaries: 2,438 passed, 4 failed, 10 ignored.
The four failures are wall-clock limits in `summary_caller` (3 s elapsed) and
`turn_deadline` (1 s teardown, 10 s connect). They pass when run serially. In two
alternating rounds under the same load, the baseline failed one of these tests in
each round and the candidate failed `budget_followup_shares_the_turn_deadline_and_preserves_prefix`
in both. Treat these as load-sensitive tests whose margin the candidate has not
fully recovered.

## Durable syncs

Counted with a `DYLD_INSERT_LIBRARIES` interposer on the summary-caller deadline
fixture (`evidence/regressions`).

| Build | `F_FULLFSYNC` calls | Sync time |
|---|---:|---:|
| Format 12 baseline | 218 | about 830 to 860 ms |
| Format 13 before fixes (`04da41ea`) | 390 | about 1,520 ms |
| One write per changed page per transaction (`e5b28c0c`) | 309 | about 1,360 ms |
| Reuse of a handle's reserved nonce range (`76e3efdb`) | 237 | about 890 to 1,000 ms |

The candidate still issues 19 more full syncs than format 12 on this fixture.

## Disk inventory

`disk-probe/disk_probe.py` with both release binaries, 64 B fixture, isolated
config home (`evidence/disk`). POST lengths match (4,229 and 4,653 B). Digests
differ because request bodies carry session identifiers.

| Prior turns | Build | Files after seed | Bytes after seed | Files at exit | Bytes at exit | New files in the resumed turn |
|---:|---|---:|---:|---:|---:|---:|
| 1 | format 12 | 20 | 7,678 | 30 | 55,263 | 7 |
| 1 | format 13 | 28 | 16,912 | 88 | 271,521 | 43, of which 36 journal objects (182,041 B) |
| 4 | format 12 | 35 | 56,696 | 45 | 104,590 | 7 |
| 4 | format 13 | 112 | 290,211 | 208 | 577,060 | 72, of which 65 journal objects (196,064 B) |

Journal objects are immutable and copy-on-write. Nothing removes unreachable
objects, so the store grows with every transaction. The plan accepts disk growth
until a retention policy is approved. In the heap matrix fixture (8 KiB tool output
and 8 KiB answer per turn) `journal-pages/` held 770,537 B for four active turns,
13,320,445 B with 40 inactive siblings and 26,281,955 B with 80: about 324 KB and
109 objects per inactive sibling turn.

## Heap: inactive siblings

`tests/journal_memory.rs`, release binary, five pairs per depth, each pair a store
with four active turns against the same store plus inactive sibling branches.
Dechunked POSTs were byte-identical within every pair (71,491 and 80,052 B).
Numbers are the extra live Rust heap of the retained store (`evidence/heap`).

| Inactive siblings | Max extra live, any phase | Median extra peak during a POST | Median run peak, zero / retained | Extra at `pre_exit` |
|---:|---:|---:|---:|---:|
| 40 | 65,731 B | 71,134 B | 396,005 / 475,717 B | 5 B |
| 80 | 137,203 B | 142,392 B | 396,005 / 567,941 B | 5 B |
| 161 | 277,384 B | 460,422 B | 396,007 / 889,862 B | 6 B |

The live-heap limit is 262,144 B, so depth 161 fails the gate. Format 12 held
5,447,375 B extra before the first POST with 161 inactive turns
([heap map](heap-map.md)). The 640 depth was not reached; see below.

### Where the remaining growth is

An attribution run on clones of the matrix stores (232 inactive branches) placed
the whole difference in context-store recovery at CLI start, not in the journal:

| Point | Zero siblings | 232 siblings | Difference |
|---|---:|---:|---:|
| Session store opened | 33,290 B | 33,322 B | 32 B |
| After context recovery | 46,667 B | 532,991 B | 486,324 B |
| `pre_exit` | 3,723 B | 3,727 B | 4 B |

Inside recovery, the spine keeps about 390 B of fragment metadata per branch and
`PrefixStore::recover` keeps about 1.7 KB per branch: every row of
`request-prefix-index.bin` decoded into a map, plus every branch's head,
dictionary and branch entry. Removing this needs the context store to verify
inactive records on access instead of authenticating and indexing all of them
when the session opens. The plan lists that as a decision to approve.

### Seed turns slow down as history grows

Seeding the retained store took about 13 minutes for 40 sibling turns at the start
and about 2 to 8 minutes per turn near 305 siblings, on a host at load average
about 41 from unrelated jobs. The run was stopped at 309 siblings, so depth 640
has no measurement. A 10 s `sample` of one seed turn at that depth
(`evidence/heap/seed-sample-309.txt`, 8,136 main-thread samples):

| Cost | Samples |
|---|---:|
| `openat` (top of stack) | 3,352 |
| `renew_lease`, inclusive | 2,787 |
| `fcntl` (top of stack, includes full syncs) | 913 |
| `write` (top of stack) | 811 |
| `recover_provider_turns`, inclusive | 555 |
| `nonce_reservation::read_root`, inclusive | 413 |

Every page lookup opens its object by name in `journal-pages/`, which then held
37,421 files in one directory. Each lease renewal commits a directory transaction
that splits, seals and syncs page objects, where format 12 appended one small
event. The vault root key is read from disk again for each seal. Format 12 was
not seeded to the same depth under the same load, so there is no baseline for
this row.

## Live smoke

Release `d98f18c8`, profile `glimmer-mi300x` with `socket-timeout` removed (the
stock profile fails to load under the rule from #418 that `socket-timeout` and
`stream-first-response-timeout-ms` must agree). Fresh session, two turns, no tools:
both exited 0 with one model call each; the second returned the first turn's
sentinel exactly; both used journal `initial`, generation 0, session format 13,
telemetry version 3 (`evidence/smoke-final-20261219-234906`).

## Open items

- Context-store recovery grows with inactive branches (above). Gate fails at 161.
- Unreachable journal objects are never removed.
- 237 against 218 full syncs on the deadline fixture.
- Per-turn cost grows with history: page lookups open files in one large
  directory, and lease renewals rewrite and sync directory pages.
- The Stage 3 publication fault matrix (process kills, lost unsynced writes) is
  not implemented. Fault hooks in `src/session/journal.rs` are no-ops.
- Stock Qwen and glimmer profiles fail to load under the #418 timeout rule.
