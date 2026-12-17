# Empirical disk operations for a resumed synthetic turn

This file supplements the [source I/O map](disk-map.md) with file inventories. The probe seeds a new session in an isolated config home, then uses `--turn 2` for the measured resume, so both depth trials use only turn 1 as parent. Both measured turns made exactly two OpenAI Chat POSTs with no retry, ran `read_file` on the 64-byte fixture, and completed with final text. `--mem-profile` was enabled for the seeds and measured turns.

## History depth and wire bytes

| Completed turns before resume | Config/session files at start | Journal segment | Provider ledger files | Round archive/index files | Context and prefix files | POST 1 / POST 2 body bytes | Profile request estimates, calls 0 / 1 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 24 | 11,770 B | 2, 2,775 B | 3, 1,366 B | 10, 3,023 B | 4,162 / 4,586 B | 11,546 / 13,378 B |
| 4 | 39 | 45,998 B | 2, 10,271 B | 12, 5,411 B | 13, 6,512 B | 4,162 / 4,586 B | 11,543 / 13,375 B |

File totals include one profile JSON. The four-turn run starts with 15 more files and a journal 34,228 B larger. Corresponding POST lengths match, but the SHA-256 digests differ across runs. This is a same-lineage, equal-length comparison, not a byte-identical wire control. The profile request estimates are a separate gauge, not network payload lengths. Two earlier one-turn runs had the same file-count pattern but different byte totals, with POST lengths of 4,172 and 4,596 B. The raw evidence does not isolate which fields account for the differences.

## File changes around each POST

All byte counts below are logical file lengths from the same one-prior-turn run, `llxprt-disk-cfsw9h90`. The peer inventories after receiving each full body and before sending its response. The last inventory is after CLI exit. The scope is regular files under the isolated config home, not the workspace, profile log outside that home, staged files that came and went, or directories. Growth means same path and inode with increased length. Inode replacement means the same path had a different inode. No deletions or other same-inode content changes were observed in these intervals.

| Interval ending at | Files visible; total B | Growing paths; increase B | Replaced paths; old to new B | New paths; total B |
| --- | ---: | ---: | ---: | ---: |
| Resume start (baseline) | 24; 20,010 | n/a | n/a | n/a |
| POST 1 body received | 26; 23,840 | 2; +2,797 | 9; 2,472 to 2,997 | 2; 508 |
| POST 2 body received | 31; 37,735 | 2; +11,274 | 9; 2,997 to 3,250 | 5; 2,368 |
| Process exit, after POST 2 reply | 31; 55,337 | 3; +17,241 | 12; 4,544 to 4,905 | 0; 0 |
| Start to exit, endpoints only | 31; 55,337 | 2; +31,098 | 10; 2,619 to 3,548 | 7; 3,300 |

- Before POST 1 the journal grew 2,065 B and the provider ledger 732 B. A new 508 B prefix pack and a zero-byte interruption signal appeared.
- Between POSTs the journal grew 7,814 B and the ledger 3,460 B. New files were a 778 B pack, a 4 B cleared tool marker, and three round data/index files totaling 1,586 B.
- After POST 2 the journal grew 15,244 B, the ledger 1,783 B, and the round data 214 B. The existing policy log and two round indexes were replaced in addition to the same nine paths seen earlier. The final reply did not create a third outgoing prefix pack.

The recurring nine replacements were seven context/prefix metadata files, the provider ledger manifest and the nonce high-water mark. The four-turn trial had the same counts per interval, with visible file totals of 39, 41, 46 and 46 (69,268, 73,096, 87,034 and 104,621 B). Its journal grew 2,068 B, 7,854 B and 15,241 B across the three intervals.

## What the counts mean

The per-interval counts are exact for the visible changes at those boundaries. They are lower bounds on changed paths and replacement instances over the work that occurred inside an interval, since intermediate changes can disappear. Several replaced paths can be installed by one context directory swap. Nine replacements do not mean nine generation publications or nine rename or sync calls. The endpoints-only row is not a sum: for example, a new round file between POSTs can grow or be replaced before exit and still counts as just one new path from start to exit.

There was no syscall trace. File sizes and growth describe visible logical bytes, not cumulative bytes written or physical I/O. The snapshots omit repeated rewrites, transient temp files, directory operations and reads. The observer reads files to hash them; those reads are not CLI reads. Source inspection explains which operations write, sync and rename, but does not give measured byte traffic or syscall counts. The phase profile independently confirms two calls, one tool execution, a 122 B persisted tool-result gauge and successful completion. It is not an I/O trace.

## Reproduction and evidence

Run [`disk_probe.py`](disk-probe/disk_probe.py) from a fresh shell using the verified local release binary. Each run creates and retains its own private `/tmp` scratch directory, uses only a loopback fixture with a dummy key, and starts with an empty config home and workspace. Profile logs are outside the inventory scope. `LLXPRT_BIN` may select a trusted local executable; it defaults to the path below.

```sh
umask 077
python3 project-plans/streaming-request-body/disk-probe/disk_probe.py
DISK_PROBE_SEED_TURNS=4 python3 project-plans/streaming-request-body/disk-probe/disk_probe.py
```

The tables use `/tmp/llxprt-disk-cfsw9h90/disk-probe.json` and `/tmp/llxprt-disk-6byx63gp/disk-probe.json`, with the corresponding `resume-mem-profile.jsonl` files. Earlier one-turn repeats are under `/tmp/llxprt-disk-dncoojez` and `/tmp/llxprt-disk-g2w55e8n`. The isolated-env reproduction was smoke-tested at both depths using new synthetic sessions; it did not replace these artifacts.

The measured ARM64 release executable was `/tmp/llxprt-release-target/release/llxprt-code-rs`, SHA-256 `9564d1ecf5b2c250c121ddd0fa1577629a1fdeb3d0218eb218b0c12c48e06bb0`. Its reported build revision is `48c135a8`, the direct parent of source reference `e09e7c7a`. That later commit changes only Codex profile code and its tests. The [heap probe](heap-map.md) used this same executable on a different fixture, with a byte-identical short/long comparison. The [volume timing trial](disk-map.md#separate-volume-timing-evidence) is also separate from these file inventories.
