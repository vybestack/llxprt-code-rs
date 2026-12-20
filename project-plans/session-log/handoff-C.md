# Stage C cutover, 2026-12-20

Continue on `feat/session-log` in `/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log`. The production library builds. Stage C is still open. No push. Read `implementation.md`, especially the final Decisions and caller inventory. Keep the disconnected format 13 files until D. Do not regenerate wire fixtures.

## Reproduce the checkpoint

```sh
R=/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log
export TMPDIR=$R/target/tmp CARGO_BUILD_JOBS=4
cd "$R"
unset WIRE_IDENTITY_BLESS
cargo build --offline --locked -j4 --lib
cargo test --offline --locked -j4 --test one_command_mission --test wire_identity --test journal_projection
```

At `d546fb5e`, the final library build exited 0: **0 errors, 13 warnings. First errors: none.** See `target/tmp/stage-c-final.log`. First warnings: unused `materialize_requests`, `compact_provider_context`, `publish_artifact`. An earlier invocation timed out, then the final run finished. The unchanged integration targets passed: 28 one-command, 20 wire identity and 7 journal projection tests, including loopback helpers (`target/tmp/c13-tests.log`). The wire test first caught an omitted system prompt. The mission test first caught a refused batch recorded as a tool round. Both passed after fixing production code. These results do not cover all targets, the Codex restart fixture, lint, performance or the full Stage C gate. No test port or format pin update in this session.

## Approach and commits since 9946520d

- `dbbc6469`: `SessionStore` owns one locked format 14 Store. The CLI passes a separate RunGuard through output, reads the checkpoint for declarations and keeps session_dir logical. Old directories are refused before writer creation. `ReservedRequest` wraps a log request without ownership or expiry. Signal handling retains process group cleanup without sidecar writes.
- `a82e4455`: send permits, admitted replies, tool completions, rejection and terminal telemetry use the log. Close the active reservation once, except replay or uncertain durability. No heartbeat. `ce0e75eb`: shared `Arc<Mutex<Store>>` lets generation-pinned cursors read selected messages without holding the mutex across transport. Rollover replaces the request on the same store. Logical journal, branch and zero-based generation remain separate from offsets. Retry, recovery, epoch and follow-up paths use the log.
- `468c40ef`: TranscriptView, previous generation, verify, initial read-only evaluation adapters and measured log traffic. `93ce82ec`: bulk ingress runs the controller, fenced executor and filter. A ToolResult carries compact and sanitized projections, checkpoint and events together. Raw quarantine stays in turn memory. No production feature requiring raw retrieval after restart was found. `ae5e8361`: CLI supplies the system message at a lineage root.
- `b235175a`: context_read_page follows authenticated admission links in publication order. Promotion copies sanitized spans as Policy frames and relinks them locally. `d546fb5e`: derived snapshot/read_transcript_at, mission refusal before admission, and a host answer checked against the successful shell result without a fake provider reply.

## Next steps in order

1. Start with the remaining unchanged wire, restart, cache and pressure gates. Check direct CodingAgent callers too: only CLI setup currently sets Store.system_message. Compare replay target switches, raw argument kinds, generation changes, calibration, explicit cuts and retries. Check the interrupted-seed retry history issue in handoff-B. Verify no permit reuse or execution after an unmatched start. Exercise SSE exhaustion, rate limits, forced summary and truncated sends.
2. Exercise ingress across reopen, forks and two cuts. Check threshold, floor refusal, quarantine, drop stubs, page boundaries and corrupt links, region accounting, policy event restoration and terminal fit. Review session/ingress.rs failure close and quiesce handling. The internal compact_tool_result now prepares a projection plus admission; only matching completion persists it. Audit retention and memory cost of carrying every session-wide span. Verify snapshot counts against authenticated totals, especially private continuation bytes omitted by display views.
3. Port the disconnected `session/management_gateway.rs` and its public export to the new protocol. Remove remaining old owner assumptions in context_gateway without touching unrelated executor fencing. Replace context_eval/inject.rs directory faults and old manifest predicates with log faults and record evidence. Some grader capabilities remain unsatisfied. The ingress eval asks for vault evidence; use sanitized receipts only, never persist raw bytes. Complete missing journal_io counters from actual operations, including selected versus inactive reads and per-POST byte counts.
4. In the test-port session run `cargo build --offline --locked -j4 --all-targets` and inventory stale cfg(test) references, legacy fixtures and version literals. Follow the plan's test matrix. Check 10 through 13 refusal with byte/mode inventory, busy through output, read-only transcript/verify and no repair, crash boundaries and five syncs for a single tool. Keep negative assertions and fixture bytes. Finish the Stage C gates, resolve warnings, review the format fingerprint and pin 14 before D. No legacy writer, lease emulation or arbitrary snapshot replacement.
