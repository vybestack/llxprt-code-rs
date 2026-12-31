# llxprt-project · catalog and finite runner

[Headless delegation trial (R6 · #573, draft)](R6.md) uses the fixed R5 writer.

[Managed writer trial (R5 · #572)](R5.md) extends the discussion contract below.

Independent Unix Rust workspace and lockfile. One request, one JSON reply, exit.
No resident daemon or checkout allocation. Registration records a
session ID, **not** ownership of any native history or an execution grant.

## Reproduce from checkout root

```sh
# Rust 1.89+ and a C compiler, no registry access or system SQLite needed.
export LIBSQLITE3_SYS_USE_PKG_CONFIG=0 CARGO_NET_OFFLINE=true CARGO_BUILD_JOBS=4
export CARGO_TARGET_DIR="$PWD/llxprt-project/target"
export CARGO_HOME="$CARGO_TARGET_DIR/cargo-home" TMPDIR="$CARGO_TARGET_DIR/tmp"
mkdir -p "$CARGO_HOME" "$TMPDIR"
python3 scripts/verify-registry-vendor.py
bash scripts/verify-vendor-licenses.sh
cargo build --offline --locked --bin llxprt-code-rs
cd llxprt-project
cargo build --offline --locked
cargo test --offline --locked --test catalog demo_restart_order_and_stale_write -- --exact --nocapture
cargo test --offline --locked --all-features -- --nocapture
cargo clippy --offline --locked --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
```

The demo uses one temporary catalog, two projects in the same existing directory,
six independent processes, a move, restart lookup, stale write and final list.
It probes only its own child groups. Tests create scratch directories here and
remove them on return. `LLXPRT_PROJECT_TEST_ROOT` selects an isolated account
home in debug or `--features fixtures` builds only. The tests clear the child
environment; absent any profile directory selector or home variable the fixture
also supplies the config directory. Use the feature
for optimized tests. A production release rejects the fixture variable.

## Detached discussions

Build both binaries in the same target directory as above. With that environment,
from `llxprt-project`, run `cargo test --locked --offline --test runtime -- --nocapture`.
`demo_detach` holds two loopback requests until both submitters exit, observes
from new processes, compares native history and waits for the group to exit.
`loss_eof_and_no_replay` kills the isolated runner while both requests are open.
The worker is required, not skipped. Installations must keep the two regular
executables together in a trusted directory (owner or root, no group/other writes).

Each line below represents a separate `llxprt-project request --json` invocation.
Substitute the IDs returned by creation and submission. Bind a current saved UI
profile with a positive decimal revision first; only new native journals and
continuations from a verified managed cursor are accepted.

```json
{"v":1,"op":"session.submit","key":"ask-1","project":"PROJECT","session":"SESSION","tools":"none","prompt":"Explain this approach","wall_ms":60000}
{"v":1,"op":"run.get","run":"RUN"}
{"v":1,"op":"run.events","run":"RUN","after_seq":0}
```

Submission stores the receipt before launch. `wake` is a fresh observation,
not part of the receipt: `started`, `active`, `idle` or `wake_failed`. Retry
with the same key and identical input to wake without duplicating work. Read
current state by run ID. Attaching to outstanding work can start a new owner;
unconfirmed dispatches become interrupted, never automatically replayed.
`managed_active` rejects a second submission without an explicit predecessor;
`external_busy` ends the run without waiting on another native writer. Tools
remain disabled, including during recovery.

The transition gate locks a read-only handle to the pinned catalog key. The
runner holds an exclusive lock on the pinned catalog directory until the final
idle check under that gate. The `owner` PID file is diagnostic, not an election
token. Losing the startup ACK reader does not abandon committed work. The epoch
fences claims and progress updates; observing an interrupted run does not resend it.

The owner checks capacity every 50 ms while active, admitting four discussions
with one per session, at most 32 waiting or 8 MiB of prompts. Submit wire limit
1 MiB, decoded prompt 512 KiB; wall budget 1–900000 ms from submission (default max), including queue waits and pauses.
Legacy R3 rows without a stored expiry retain their claim-relative cap.

**Upgrading R3 histories:** R3 heads lack a generation file device/inode.
`run.get` still reads the old snapshot, but `session.submit` returns
`unverified_cursor` (exit 4) before creating a continuation. An already queued
R3 continuation fails with the same snapshot reason before worker launch.
Keep the old history for inspection and use `session.register` with a fresh
session ID and current profile for new work. This starts a separate history;
there is no automatic rebind, replay or trust in the file now at that path.

The worker negotiates `managed_jsonl:1` and `managed_controls:1` before `ui --api-version 1 --jsonl`.
Its private stdin remains open until completion; owner EOF cancels the turn.
Activity is provisional. Use `next_seq` to page (64 KiB replies, 32 retained
events); on `gap` refresh from `snapshot`. Missing rows inside the retained
window instead fail with `protected_state`. Success requires matching final and
exit, and includes a bounded native history tail or gap, not a second transcript.

First submission extends the catalog. Run IDs, session relation, status, epoch,
lengths and sequence are visible. Specs, snapshot and event bodies are sealed;
success clears the spec. Run observations also verify the scheduling digest,
so their cost includes scanning the catalog. Use matching binaries after upgrade.

## Queue and control from a fresh process

Send each example separately. Use the actual run IDs and the **observed**
`run.get` epoch, not an epoch from a previous run or a submit receipt.

```json
{"v":1,"op":"session.submit","key":"ask-2","project":"PROJECT","session":"SESSION","predecessor":"A","prompt":"Next question","tools":"none"}
{"v":1,"op":"run.nudge","key":"steer","run":"A","epoch":1,"text":"Check the width too"}
{"v":1,"op":"run.cancel","key":"stop","run":"B","epoch":1}
{"v":1,"op":"run.get","run":"A"}
{"v":1,"op":"run.get","run":"A","control":"UNSENT_ID"}
{"v":1,"op":"queue.resume","key":"continue","run":"A2","predecessor":"A"}
```

* Supply the final expanded UTF-8 prompt. The catalog seals those literal bytes,
  target and workspace identity, profile revision, lineage and wall budget;
  dispatch never expands files or grants tools. While work is outstanding,
  append only at that session's tail. Waiting (including paused) is capped at
  8 entries or 2 MiB per session and 32 or 8 MiB overall. A successful parent
  supplies the next native cursor. A failed, cancelled or interrupted parent
  pauses its successor. Use `queue.resume` **only** for that paused successor,
  naming its direct parent. If a client reconnects after an unsuccessful run
  with no successor, it can name that last run as `predecessor` on a new
  submit. Check `run.get` for `paused`, then resume explicitly. Resume does
  not reset the deadline, retry the parent or adopt an
  unrelated head. A stale binding or foreign journal can still block dispatch.
* Only nudge a running attempt with `snapshot.nudges:true`. New managed logs
  use format 20. A keyed receipt returns an ID and `pending`, not delivery.
  Poll `controls` in `run.get`: `forwarding` means a possible pipe handoff,
  `received` means CLI acceptance, `incorporated` means journaled, `sent`
  requires dispatch evidence. At most eight IDs per attempt, 8192 bytes each.
  `unsent` text is recoverable one ID at a time with `control` after settlement;
  submit it again only by explicit choice. `unknown` is not proof of non-delivery.
  Late and duplicate ACKs cannot undo `sent` or recreate a draft. Reusing a
  wire sequence fails the exchange without discarding earlier valid ACKs.
  No ID carries forward. A final answer does not trigger an extra request.
* Cancel queued or paused work with epoch 0. A running cancellation returns
  `stopping`; check the final state separately. Intent alone never overwrites
  a confirmed failure or success, or resolves an interruption. `cancelled`
  requires a stop before dispatch or a matching cancellation final and exit.
  Worker shutdown allows five seconds
  for cooperation, then TERM, two seconds before KILL and a bounded reap.
* On owner loss a new lock holder checks the native journal read-only against
  the saved session, file, journal, branch, turn and attempt. Evidence may
  restore dispositions and a cursor for explicit resume, not manufacture a
  successful exit. Missing evidence stays uncertain. No PID or elapsed time
  authorizes takeover. Queue links and cancel/resume flags are visible;
  control bodies are sealed and covered by the catalog digest. While active,
  the owner polls controls about every 50 ms per worker and rechecks before
  writing the initial frame, including partial writes; digest work scales
  with catalog size. Recovery can spawn a short-lived inspection child per
  orphan. No extra resident process is required.

### R4 review fixtures

After building both binaries above, from `llxprt-project` run
`cargo test --offline --locked --test runtime r4_ -- --nocapture --test-threads=4`.
The fixtures use isolated roots and loopback, not an account profile.

Independent dirty-tree review on `05328c1112`: 17 R4 tests passed (none
ignored). Three regression tests failed before the fixes:
`r4_cancel_at_first_write_prevents_dispatch` and `r4_wait_does_not_reset_deadline`
each observed a provider connection and now observe none for the cancelled
or expired instruction. `r4_queue_after_lost_reply_requires_explicit_resume`
previously returned `stale_revision`; it now verifies pause and turn 2 after
explicit resume from matching journal evidence.

| Check | Test and expected observation |
|---|---|
| Queue | `r4_waiting_limits_and_cancel_before_launch`, `r4_waiting_byte_limits`, `r4_stale_binding_pauses_only_one_chain`, `r4_foreign_head_cannot_advance_frozen_queue`, `r4_resume_across_cancelled_middle_uses_successful_ancestor`: reject excess and stale work; resume only from the verified chain. |
| Reconnect | `r4_demo_epoch_queue_and_cancel`: A received then unsent, B cancelled, A2 turn 2, three requests and idle. `r4_final_and_exit_win_cancel_before_settlement` checks the late-cancel race. |
| Recovery | `r4_crash_at_dispatch_no_replay_and_resume`: kill before launch/write, after write, or before final settlement. Expect 0/0/1/1 requests before explicit resume, interrupted parent and paused successor. Last case drops a disposition ACK and recovers unsent from the journal. `r4_stopped_owner_not_replaced`, `r4_storage_outage_before_dispatch` and `r4_key_outage_stops_worker` check fencing and storage loss. |
| Transport | `r4_real_managed_epoch_and_sequence` exercises actual managed frames. `r4_controlled_round_trip` uses a deterministic pipe peer for FIFO and sent ACKs, **not** a real managed tool round. From the checkout root run `cargo test --locked --offline -p llxprt-code-rs --test runtime_r1` for real standalone `paused_tool` and `finishing`. Integrated managed multi-round delivery remains required in R5. |

### #571 blocker retest on `302bd06a24` plus working-tree changes

Run the `r4_` command above (23 runtime tests) and
`cargo test --offline --locked --lib r4_unverified_r3_cursor_refused_before_admission`.

| Regression | Before → after |
|---|---|
| `r4_failure_wins_late_cancel`, `r4_unconfirmed_survives_late_cancel` | Both settled as cancelled → HTTP 400 stays `failed/model-permanent`; missing final stays `interrupted/unconfirmed`. `r4_cancel_does_not_resolve_owner_loss` verifies `interrupted/owner_lost` despite intent and a recovered head. |
| `r4_sent_survives_*` | A fresh observer saw `sent` regress to `unsent` on `too_late`; a duplicate batch could fault the owner. Now both IDs stay `sent`, draft lookup returns `not_found`, and no final means interruption. Repeating the last sequence previously lost a buffered `sent` to `unknown`; the valid prefix now survives. |
| R3 upgrade | Scratch Rust clients used both binaries built from `runtime/r3` (`40a9900670`) to commit a loopback success and, separately, leave a continuation queued. R4 read the sealed head (`generation`, `identity`, `journal`, `next_branch`, `tip`; no `file`). Both paths previously reached worker `managed_mismatch`. Both now report `unverified_cursor`, zero continuation requests. A fresh session succeeded and the R3 snapshot remained unchanged. |

The cross-version builds and catalogs were temporary; the library test seals
that legacy head shape locally. No new tables, processes or polling loops.
Debug binaries on this host: project 7,331,744 → 7,335,328 bytes; worker
unchanged at 53,225,280 bytes.

## Machine contract

`llxprt-project request --json` takes a single UTF-8 object (≤64 KiB except submit) on stdin
through EOF. The library accepts `Request::parse` or typed `Request`/`Command`
through `Catalog::execute`. Example shape (replace the canonical workspace):

```json
{"v":1,"op":"project.create","key":"create-1","name":"Editor","workspace":"/absolute/checkout","defaults":{"coordinator":"lead","project":"dev"}}
```

Every request needs `v:1` and `op`. Persist a unique `key` per mutation before
sending. Keys are scoped to this account's local host client. Same key and
normalized request (including `expected_rev`) replay the original receipt;
changed input conflicts. `expected_rev` is mandatory for updates, optional for
creation, registration, runtime commands and snapshot reads. Start at revision 0. Success returns
`ok:true`, `catalog_rev`, and on mutation `op` (the key) and affected IDs. Failure
returns `ok:false,error`; exit 2 for invalid or denied requests including conflicts,
3 for stale revisions, 4 for unavailable, identity, format or integrity failures.
No error includes user data.

| op | Fields besides envelope; `?` optional |
|---|---|
| `project.create` | `name,workspace,session?,defaults?,profile?,launch?` creates the project and coordinator together; returns `project,session,rank` |
| `project.list` | `search?,offset?,limit?` ordered by manual rank |
| `project.get` | `project` returns name, rank, coordinator ID, workspace and defaults |
| `project.move` | `project,rank` zero-based target position |
| `project.defaults` | `project,defaults` replace defaults for future members |
| `profiles.set` | `profiles` replace host-supplied map of profile alias to opaque revision string, **not credentials** |
| `session.register` | `project,name,session?,profile?,launch?` omit ID to generate; supplied worker IDs match `[A-Za-z0-9_-]{1,64}` |
| `session.get` | `project,session` returns role, archive flag and binding |
| `session.list` | `project,archived?,search?,offset?,limit?` ordered by stable session ID |
| `session.designate` | `project,session` choose an unarchived member without changing bindings |
| `session.archive` | `project,session,archived` boolean; designate another coordinator before archiving the current one |
| `session.bind` | `project,session,profile` explicitly select current revision; null clears |

List replies contain `projects` or `sessions` and `next_offset` (null at end).
Use the first page's revision on later pages. Limit defaults to 50, maximum 100.
Search matches ID or name by lowercase substring, scanning sealed catalog rows
in memory. An unfiltered page fetches only the requested IDs plus one lookahead.

Profile aliases follow the worker’s named `--profile` alphabet `[A-Za-z0-9_-]`,
limited here to 128 characters. Keys and revision references also allow `.` and
`:`. None may be empty. Unknown fields and duplicate aliases are rejected.
Resolve explicit profile → new coordinator default → project default → named
launch alias. Stop at the first selection even if missing. Missing revisions stay
unbound; changed or removed revisions are stale. Restoring the same revision
after a change does not reactivate a binding: use `session.bind` explicitly.
Supplying a new snapshot never rewrites a session. Hosts must refresh this reference inventory; R2 does not
load credential files, import trial UI preferences, or inspect external locks.

## Storage

`Catalog::local()` uses the effective account's home from the OS, not `HOME` or
cwd. First create or profile snapshot initializes `.llxprt-project` there. The
existing canonical config directory (`LLXPRT_CONFIG_HOME`, `LLXPRT_CONFIG_DIR`,
otherwise the worker’s platform config directory) is pinned by path and
device/inode. Use local storage only. SQLite is built from the vendored
amalgamation. WAL, FULL sync, foreign keys, five-second busy timeout and
immediate write transactions protect the catalog. A deferred composite foreign
key makes the coordinator a required member of its own project.

The separate 0600 random key inside the 0700 root has independent 32-byte halves
for XChaCha20-Poly1305 and HMAC-SHA256. Record identity/version and relevant
clear metadata authenticate each sealed field. IDs, rank, membership and archive
flags are visible; labels, paths, profile references and receipts are not.
The header verifies file identities and row counts; bodies authenticate when
read. Each mutation additionally verifies and refreshes a sealed digest of the
ordered catalog rows, including receipt lookup tokens. This adds linear work
per write but keeps paged reads independent of the total ciphertext size.
Missing files in an existing root, wrong format and integrity failures do
not trigger repair or migration. This is not rollback protection or a boundary
against code running as the same OS user. Keep the key and consistent SQLite
state together; do not delete a failed initialization to retry automatically.
