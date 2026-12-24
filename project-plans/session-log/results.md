# Session log results, 2026-12-20

Measured on the format 14 release build from `88f08098` (binary sha256 `3aaddbe3…3b59` for the probes, `5e346574…5e76` for the smoke run after a relink), macOS ARM64, ext3 USB SSD, host load average 30 to 47 from unrelated jobs. Logs are in the worktree's ignored `target/tmp/release-e`, `target/tmp/verify-final` and `target/tmp/smoke-20261220-212417`.

## Files per session

| Session | Format 13 | Format 14 |
|---|---:|---:|
| Glimmer smoke, 2 turns, 1 tool call | 68 files, 320 KB | 1 log (20,608 B) plus the shared `.key` |
| Probe fixture, 4 turns with 8 KB tool output | 265 files, 1.7 MB | 1 log (281,142 B) plus `.key` |
| Same with 310 abandoned retries | about 39,000 files, 213 MB | 1 log |
| Same with 640 abandoned retries | not measured | 1 log (31,869,203 B) plus `.key` |

Each log is exactly 64 + body bytes + 52 bytes per record. The smoke log holds 30 records: 18,984 body bytes and 1,560 bytes of framing. Layout tests check this through three compressions, at most two generation files per session, and mode 0600.

## Cost against abandoned retries

The probe resumes the same four-turn conversation with 0 abandoned siblings and with N abandoned siblings at turn 5, then sends two POSTs (one tool round). Six alternating pairs per depth; both POST bodies are byte-identical between the two stores at every depth.

| Abandoned siblings | Records read | Payload bytes read (0 / N) | Syncs | Bytes written | Extra live heap, median | Extra peak heap, median |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 92 / 92 | 286,620 / 295,014 | 5 / 5 | 27,666 / 27,683 | 4 B | 0 B |
| 40 | 92 / 92 | 286,614 / 295,068 | 5 / 5 | 27,663 / 27,700 | 6 B | 0 B |
| 80 | 92 / 92 | 286,611 / 295,064 | 5 / 5 | 27,664 / 27,711 | 6 B | 37 B |
| 161 | 92 / 92 | 286,620 / 295,083 | 5 / 5 | 27,678 / 27,736 | 8 B | 420 B |
| 310 | 92 / 92 | 286,613 / 295,103 | 5 / 5 | 27,682 / 27,752 | 8 B | 48 B |
| 640 | 92 / 92 | 286,619 / 295,127 | 5 / 5 | 27,674 / 27,752 | 8 B | 0 B |

Live heap is the `pre_exit` paired median; peak heap is the full-run paired median. The maximum live heap over the run is 410.7 KB at every depth, and peak RSS stays at 12.9 MB. Format 13 held 277 KB of extra live heap at 161 siblings and format 12 held 5.4 MB.

The 8.4 KB difference in payload bytes read is the selected chain's longer predecessor at the fork point, the same at every depth. Five syncs is 2 + 3n for one tool round. Metadata read is 6,304 B at every depth.

### Time

Per-phase timestamps show the CLI's own work does not grow with depth. At 640 siblings, open to reservation takes 3 to 42 ms, sending a request takes about 1 ms, and reply handling takes 0 to 67 ms. The probe's total wall time does grow (555 ms to 5,986 ms median at 640), but all of that is the test peer hashing the 31 MB store for its inventory before it releases each reply: 2,290 ms and 3,418 ms in the 640 pair, against 2 to 4 ms for the small store. Format 13 took 2 to 8 minutes per turn near 305 siblings.

## Live smoke

Fresh session, `glimmer-mi300x` through the derived smoke profile. Turn 1 read `codeword.txt` with `read_file` (2 model calls, 1 tool call) and answered with the random word. Turn 2, in a new process, answered the same word without tools. Both exit 0. The sessions root afterwards holds `.key` and `smoke.0001.log` only.

## Gates

fmt, `xtask quality`, `xtask compat`, coupling check (no feedback edges, empty ledger), envelope schema, vendor provenance and all-target Clippy with warnings denied pass at `88f08098`. Full suite results are in the PR.

## Repeated compression

All five sessions passed with 100 compressions per session on `6ad56d20`. The [probe](../../tests/journal_memory.rs) starts a fresh CLI process per turn against a loopback Chat provider. Every pair of cuts uses four pressure turns, a cut, two more turns and a second cut. The next pair branches at the last promoted turn. This keeps the selected history comparable while the same session advances from generation 1 to 101. Without branching, the third cut retained 43 messages. Framing alone cost 35,712 bytes and the retained request needed 50,245 bytes against the 49,152-byte guard.

Each measured turn advanced one generation, kept at most two logs plus `.key`, and sent two POSTs. The first contained the checkpoint, expected prompts and paired tool history without the narration. The second preserved that prefix and added one read and its result.

Heap in bytes per compression across 500 cuts. The last two columns show the largest increase within a session from cuts 1 to 10 to cuts 91 to 100. The preflight peak includes building and publishing the seed.

| Measurement | Median | Maximum | Median increase | Maximum increase |
|---|---:|---:|---:|---:|
| Live at exit | 27,026 | 27,026 | 4 | 4 |
| Live before POST 1 | 167,972.5 | 175,781 | 19.5 | 14 |
| Live before POST 2 | 203,612 | 213,249 | 52 | 32 |
| Peak during call 1 | 286,427 | 318,067 | 1,035 | 25,061 |
| Peak during call 2 | 310,524 | 335,334 | 7,967 | 7,420 |
| Preflight peak | 467,818 | 511,922 | 78 | 95 |
| Full process peak | 467,818 | 511,922 | 78 | 95 |

The median growth limits are 256 KiB live, 512 KiB for each call and the full process peak, and 1 MiB for preflight. Maximum growth limits are twice those amounts. The per-generation readings and captured requests are in the worktree's ignored `target/tmp/issue-432/release.log` and `target/tmp/issue-432/release/`.

### Linear sessions after folding older turns (#435)

With older completed turns folded into the checkpoint, the probe no longer branches. Five linear sessions each ran 100 compressions (generation 2 to 101) in release. POST bodies grew from 6,347 B and 6,974 B at the first cuts to a fixed 15.4 KB and 16.0 KB once the 8 KiB fold cap filled, and stayed there through generation 101. Live heap at exit was 27,136 B for every cut, the peak during preflight and compression stayed at 425.3 KB to 425.4 KB, and the call peaks stayed at 272.8 KB and 289.7 KB. Log: the worktree's ignored `target/tmp/release-435/run.log`.

## Active history (streamed upload)

`active_input_scaling` grows the selected history and sends one request per size, in release on `024cc429`. Five alternating repeats per size; medians.

| Route | Target tokens | POST bytes | Live heap before POST | Peak during call | Peak RSS |
|---|---:|---:|---:|---:|---:|
| OpenAI Chat | 32,768 | 56,004 | 350,082 | 518,055 | 12.4 MB |
| OpenAI Chat | 131,072 | 272,370 | 597,666 | 772,416 | 12.7 MB |
| OpenAI Chat | 245,760 | 532,020 | 821,644 | 1,003,448 | 12.9 MB |
| OpenAI Responses | 32,768 | 55,763 | 348,633 | 509,357 | 12.6 MB |
| OpenAI Responses | 131,072 | 270,879 | 596,127 | 763,648 | 12.9 MB |
| OpenAI Responses | 245,760 | 529,029 | 820,122 | 994,700 | 13.0 MB |

The send itself streams: the extra memory during the call stays at 168 KB to 182 KB while the body grows from 56 KB to 532 KB. Live heap before the POST grows about one byte per byte of body, because a reservation loads every earlier turn's prompt and final answer (`prior_turns`), and this fixture puts the padding in those answers. With those prompts and answers read on demand (`72074caf`), live heap before the POST is 306,615 B, 374,133 B and 381,986 B for Chat at the three sizes (305,163 B, 375,686 B and 380,459 B for Responses), and the call peak is 447 KB to 614 KB. The paired median growth from the smallest to the largest history fell from 471,600 B to 75,372 B. Anthropic waits for its OAuth route (#439). Codex over WebSocket sends a delta within one process, but the first send of each process builds the whole active history as one frame of at most 128 MiB.

## Known gaps

- Each turn caches up to 128 frames (256 KiB) authenticated on first read. Later passes replay those bytes unchanged; the next disk read of a damaged record (including a new turn, reopen or read-only view) and `verify` detect the damage.
- Disk per abandoned sibling turn is about 49.8 KB for roughly 17 KB of prompt, tool output and answer, because a tool result is stored in both its `ToolResult` and its history `Message`, and an answer in both `Reply` and `Message`. This is 14 times smaller than format 13 (about 690 KB per sibling) and does not affect turn cost, but it can be halved by storing the history entry by reference.
- Deadline tests with tight wall-clock limits (`process::descendant_pipes_past_deadline_return_timed_out`, `turn_deadline::cli_initial_silent_request_emits_timeout_and_releases_session`) failed once under load average 47 and pass serially.
- Detection does not cover replacing a whole log with an older valid copy or cutting a valid suffix, which needs state outside the file.
