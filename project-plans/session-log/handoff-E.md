# Stage E: session log cost, recovery and concurrency

Worktree `/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log`, branch `feat/session-log`, started at `f839c362`. The code checkpoint is `b216e7a8`. This follow-up also kills a high-level store writer after each of its five durability boundaries. No push, release build, release measurement or live provider call.

## What changed

The first debug comparison read 704 records without siblings and 706 with eight. The two POST bodies already matched. A replacement prompt at the completed tip now uses the authenticated last attempt and parent in `Head` rather than reading the abandoned summary and prompt. Matching prompts still take the replay path. Explicit branch selection still authenticates that branch.

The initial read budget check measured 2,367,546 payload bytes for 150,087 encoded input bytes across two sends. Projection, request checks, hashing and transport repeatedly read the same history. The store now shares at most 128 authenticated frames and 256 KiB of bodies for an active turn. It clears the set on reservation, close and rollover. Public history cursors still authenticate each message directly, including on repeated passes. The source guard fingerprint changed to `81667a77511f47347cb9c0380eb49ccd438c05bcd85d5a2d9a4c4b565780fed4`. No disk encoding or format number changed.

The CLI profile already reported successful and attempted log syncs at exit. The model call sample now includes the counters immediately before and after provider dispatch. On a previously created session, one answer took two syncs and one tool plus answer took five. The counts stayed at one during the first wait and four during the second. Written bytes stayed fixed during both waits. Creation and generation publication are separate from these ordinary turn costs.

The layout test inventories a fresh CLI process per turn, including a turn-two replacement and restart. Pressure produced generations 2, 3 and 4. Each inventory checked exact names, mode 0600, the 32-byte `.key`, frame lengths, trailer magic, and every byte of file length. Verification passed after each cut. A second CLI returned exit 4 and `session busy` with no connection or log change while the owner waited on its provider. A fresh CLI resumed after both normal exit and SIGKILL.

## Cost evidence

`tests/journal_probe` seeds four selected turns with the compiled CLI and appends completed turn-five siblings through `SessionStore` in the harness process. Both ignored matrices use five alternating pairs per depth at 1, 40, 80, 161, 310 and 640. They check both dechunked bodies byte for byte and keep the original cwd-normalized pins. A separate copy corrupts every sibling body except the final `Head`. Verification must fail on that copy while normal selection still produces the same two requests and read counts.

The old probe expected fields the format-14 producer never emitted. It now requires real `journal_io` counters, checks the unchanged byte prefix and every appended frame, and charges all payload reads to the selected Message budget. A and N come from a separate authenticated walk after CLI exit. A counts Message bytes once per POST that needs them and N counts new Message bytes. The bounds remain `3A + 64 KiB` and `3N + 256 KiB`. Metadata, payload, total read and write growth each have a 128 KiB limit. The memory probe keeps 256 KiB live and 512 KiB peak paired median limits, twice those maxima, and the 1.5 MiB second-call check at 161.

Example reduced debug pair from `target/tmp/e/pin2.log` before the source repin, with the same production code:

| Siblings | Records read | Metadata bytes | Payload bytes read | Bytes written | Sync attempts / successes |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 0 | 92 | 6,304 | 286,358 | 27,663 | 5 / 5 |
| 8 | 92 | 6,304 | 294,804 | 27,653 | 5 / 5 |

## Recovery

`tests/session_log_crash.rs` generates a checked tool turn using `SessionStore`. The byte-cut child reseals those same records through `LogFile::append` under a fresh key. Reusing the exact encoded bodies avoids changes in digest lengths shifting a cut. The child alone sets `RLIMIT_FSIZE` for real short writes, checks the exact cut and dies by SIGKILL with the lock held. The matrix covers every complete frame, every body midpoint and additional partial header, tag and trailer writes. The high-level child independently stops on return from each durable operation. Both paths check the acknowledged prefix, run verification after the first open and require byte stability and no store sync on the second. The shell counter covers an interruption before execution and one after execution but before durable result. Neither runs the command on recovery.

## Verification and remaining work

Debug only, rustc 1.99.1, `/Volumes/ext3`, `TMPDIR` in the worktree's `target/tmp`, four build jobs, offline locked Cargo, one command at a time. Logs are in `target/tmp/e`. `gates1.log` records formatting, all-target Clippy with warnings denied, `cargo xtask quality` (383 production files) and the seven integration targets at the code checkpoint. `pin2.log` includes 71 passing session unit tests and the expected fingerprint mismatch before repinning. `regression.log` records 145 passes across effective compaction, journal projection and store, process, request calibration, reservation, tool interruption, turn deadline and wire identity. Both timing failures in the Stage D full run passed on rerun. `ack.log` records both crash tests. `gates2.log` is the final gate run, including the high-level crash checks.

Run the ignored matrices and active-input scaling serially in release on the measurement host. Capture toolchain, filesystem, paired raw data and wire artifacts. The reduced tests do not establish release performance. Wall deltas include loopback inventories and have no calibrated zero/zero noise threshold. There are no dedicated retired-open or whole-state-clone counters. The direct evidence covers root contents, append traffic, skipped sibling bodies and bounded heap growth.

The full non-ignored suite was not repeated in this session. The wider plan also calls for live smoke, fault injection during repair and generation publication, disk-full and failed-sync cases, contention during tools and publication, creation races and a separate integrity matrix. The provider-wait and turn-write tests here do not claim those results.
