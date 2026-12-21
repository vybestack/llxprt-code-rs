# Issue 435: finish gate verification

The local deadline checkpoint on `fix/bounded-cuts` includes the implementation and tests. No push or wire fixture update. Formatting, Clippy with warnings denied, quality, compat and coupling passed. The new unit regression passed. The linear debug CLI control failed at 50,231 bytes before the fix and passed all four cuts after it, retaining two prior tool groups each time.

The serial gate runner is still active. Do not start a second Cargo job. Next command:

```sh
cd /Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log && export TMPDIR="$PWD/target/tmp" CARGO_BUILD_JOBS=4 && waitfor --log "$TMPDIR/gates435b.log" --until '^gates-status=0$' --fail '^gates-status=[1-9]' --timeout 45 --tail 25
```

Repeat if it times out. `effective_compaction` and `forced_context` passed. Check the remaining integration results for `issue215_single_turn_compaction`, `journal_memory`, `prompt_cache_overflow`, `session_format_guard` and `wire_identity`. The script then runs `cargo test --offline --locked -j4 --lib agent::over_limit`. Verify `mandatory_history_rejection_calls_backend_exactly_once` in particular: the earlier run tried to send an unpublished test projection. The test now checks folding and idempotence separately and sends the original pinned input to the backend. The ignored release matrix is outside the requested gates.

If the status is zero, report both suites as passed. Otherwise inspect the first failure, correct it and rerun all gates serially from the same directory with the environment above:

```sh
nohup bash "$TMPDIR/gates435.sh" > "$TMPDIR/gates435c.log" 2>&1 < /dev/null &
```

Use the same wait command with `gates435c.log`. Commit any follow-up locally after the gates pass. Do not push.
