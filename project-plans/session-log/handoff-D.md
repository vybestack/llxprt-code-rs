# Stage D: old store removal, 2026-12-20

Worktree `/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log`, branch `feat/session-log`, started at `7fea7b9d`. All eight requested gates passed. No push, wire fixture regeneration or user session changes.

## Changes

`7a7124ee` moves negative checks to the compiled inspection and log tests. They exercise the maximum branch depth, cycles, duplicate IDs, totals, bounds, retry records, lifecycles, invalid replies and tool identity. The new format 13 directory refusal test checks bytes, modes and the absence of replacement files. `04b3c97b` deletes the disconnected stores and repins format 14. `514da468` updates the storage, interruption, telemetry and CLI guides and removes the obsolete heartbeat guide.

Counts are for tracked files below `src/session/`, excluding the sibling `src/session.rs`. Lines use `wc -l` semantics. The one non-Rust fixture had no trailing newline.

| Revision | Files | Rust files | Lines |
| --- | ---: | ---: | ---: |
| `7fea7b9d` | 121 | 120 | 30,398 |
| `04b3c97b` | 52 | 52 | 8,689 |
| Net reduction | 69 | 68 | 21,709 |

I checked module declarations from the library and binary roots, nested test modules, path and include references, and the library test compiler dependency list. The removed session files covered directory, journal, pages, snapshot, log and round archive, prefix, provider turn and context, request epoch, context persistence/publication/recovery, management gateway, policy and spine disk, nonce reservation, payload crypto, interruption, tool lease, replay, history, reservation and lifecycle. This includes their disconnected tests, the old validation tests, publish-link and vault-entropy tests and the log-only telemetry JSON fixture. Outside that directory, `src/process/cancellation_record.rs` was also disconnected. Total: 70 source-tree files removed.

The active `stream_retry.rs` validates the inspection view. `keyed_digest.rs` still supplies HKDF. I removed the unused digest writer adapter, context store file and manifest APIs, vault publication counter, gateway snapshot validator and unused loader wrapper. The standalone in-memory store and executor fencing remain. The integration heartbeat suite was already gone. No integration file needed deletion. Cache-output probes now cover the shared key and generation logs. The retired-name search under `src`, `tests` and `docs` finds only directory refusal tests and their fixtures.

## Verification

Runs used `TMPDIR` set to the worktree's `target/tmp`, `CARGO_BUILD_JOBS=4`, offline Cargo and one command at a time. Logs are in `target/tmp/d`. `left.log` reported the new source fingerprint after deletion. `tests/session_format_guard.rs` pins version 14 to `3ef6212b30ab36514a01d3d8b17ee4d73da3c4243d3b513d35c6b36a37805d88`. The framing, payload encodings and KDF inputs did not change.

| Command | Result at the code checkpoint `04b3c97b` |
| --- | --- |
| `cargo build --offline --locked -j4 --all-targets` | Passed |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy --offline --locked -j4 --all-targets -- -D warnings` | Passed |
| `cargo xtask quality` | Passed, 383 production Rust files |
| `cargo xtask compat` | Passed, 383 files, no exceptions |
| `cargo xtask coupling-check --base-ref 724b93d176212d4fa0fe46ddc483ee9f5b279f65` | Passed, 36 modules, 151 dependencies, no feedback edges or ledger entries |
| `cargo test --offline --locked -j4 --test session_format_guard` | 2 passed |
| `cargo test --offline --locked -j4 --lib session::` | 71 passed |

`gates.log` records exit codes. `extra.log` also passed `cache_output_store` (24), `journal_store` (5) and `session_state_versions` (9).

## Remaining work

The plan also calls for a full suite. I started `cargo test --offline --locked -j4 --no-fail-fast -- --test-threads=4` at `04b3c97b` with `nohup`. At 23:19:19 UTC, 49 completed targets had 1,745 passes, zero failures and 10 ignored tests. `phase2` had passed and `process` was in progress. The wait for the log timed out, not the Cargo command. Do not count this as a full pass or start another Cargo job before `target/tmp/d/full.log` shows `FULL_EXIT=`. Run `python3 /Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log/target/tmp/d/report.py` to total the unfiltered summaries. On `FULL_EXIT=0`, record the final totals and proceed to the Stage E measurements. On a nonzero exit, inspect the first failure and rerun the affected target with the same environment and flags before changing code.

The Stage C follow-ups on management integration, evaluation fault injection and coverage parity still need review. Existing tests of the standalone management protocol do not prove an end-to-end session adapter. The disconnected implementation and its tests remain available in Git at `7fea7b9d`. Stage E cost, crash and concurrency evidence is outside this cleanup.
