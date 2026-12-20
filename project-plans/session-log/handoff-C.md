# Stage C cutover, 2026-12-20, third session

Stage C remains open on `feat/session-log`. No push or fixture regeneration. The older sections below are historical, not a failure list for this revision. Use the worktree and environment in the first command block below. Run one Cargo command at a time. Logs named here are in `target/tmp`.

## Checks by code revision

* `4296eb57`: `cargo build --offline --locked -j4 --all-targets` exited 0 with warnings (`c3-build`). The resulting executables passed issue215_single_turn_compaction 21/21, but context_recovery was 18/19. `torn_publication_never_yields_a_mixed_generation` at tests/context_recovery.rs:284 returned `incomplete append at Offset(143337)` on the read-only transcript. The damaged evidence tip case passed.
* `2f066dc0` changes, before storage edits: agent::over_limit_tests 29/29 (`c3-unit`). The Cargo parent was stopped after linking to free the slot. Its `EXIT=143` precedes the still-running test executable's final two passes and `test result: ok. 29 passed`. This was not a successful Cargo exit.
### Final code results

`dfc2ef2f` is the last code change. `d3a62e1c` and this final update change only this handoff. The six integration targets ran together at `dfc2ef2f` with `cargo test --offline --locked -j4 --no-fail-fast` and one `--test` per target, `-- --test-threads=4` (`c3-gate`, exit 0). At `d3a62e1c`, `cargo build --offline --locked -j4 --all-targets` passed with warnings (`c3-build-dfc`). The two unit filters ran directly on that build's `target/debug/deps/llxprt_code_rs-cc3ead3a5f818c7c` (`c3-final-unit`, both exits 0).

| Target or filter | Passed | Failed |
| --- | ---: | ---: |
| agent::over_limit_tests | 29 | 0 |
| prompt_cache_overflow | 20 | 0 |
| phase2 | 31 | 0 |
| context_recovery | 19 | 0 |
| telemetry | 26 | 0 |
| issue215_single_turn_compaction | 21 | 0 |
| session_format_guard | 2 | 0 |
| session_log::tests::recovery | 5 | 0 |

No remaining failures or unfinished cases in these targets. The oversized search, both issue215 regressions and the long assistant turn completed. Counts include the loopback helpers. No full Stage C suite or lint result for this code.

## Changes and test disposition

`2f066dc0` keeps a strictly smaller but oversized candidate for the terminal diagnostic, without promoting it or sending again. `dfc2ef2f` uses u128 for log token sums so two valid u64 reports cannot block tool or terminal persistence. The cache aggregate still reports invalid totals on overflow. Workspace mismatch takes precedence over a second reservation on a pinned store. Transcript inspection bounds its view at a checked partial frame under lock. Verify remains strict. Writer repair reports actual header and block reads separately from probes, authentication and replay, without counting them twice. `persisted_layout_changes_require_a_store_version_bump` uses the version 14 left value from `c3-left`, `efdf5eff98ec65fab9b9b5c0bbcd5bfc650cd4ef820e69eb047b2ccf1a84d9b1`, including session_log and the still-disconnected session sources.

No test lost an assertion. These are the fixture and contract changes, relative to the second session:

* Decisions 1, 2 and 4: a no-tool assistant answer needs an actual summary follow-up before another checked send. The prior-turn helper now publishes that sequence for `over_limit_preflight_compacts_once_and_proceeds`, `over_limit_provider_verdict_is_returned_without_compaction_or_replay`, `reduced_but_oversized_preflight_names_both_estimates`, `explicit_request_uses_existing_compactor_but_idle_turn_does_not_cut`, `genuine_history_shrink_retains_unaffected_metadata_and_is_idempotent`, `one_recovery_keeps_reducing_oldest_batches_until_the_complete_guard_fits` and `marginal_narration_savings_do_not_buy_a_checkpoint`. `mandatory_history_rejection_calls_backend_exactly_once` now pins 100 real completed turns and checks all 202 messages instead of editing only the history cursor.
* Decisions 2 and 4: `latest_mandatory_mass_fails_without_dropping_new_calls` and `reduced_but_oversized_live_request_keeps_latest_result_and_checkpoint` run the outer failure close with telemetry before checking the archived failure, and assert generation zero. `assistant_dominated_long_turn_compacts_under_guard_and_continues` checks zero before the run and the same advanced generation on the live and reopened handles. It still checks multiple cuts, all 25 rounds and the resumed prefix.
* Decisions 2, 3 and 11: `compaction_does_not_refund_live_output_usage_under_backpressure` and `current_tool_history_compacts_at_the_owning_request_source` capture the pre-cut journal ID and drop before reopen. `aggregate_overflow_keeps_one_terminal_envelope_and_replayable_tool_history` releases the reader before CLI replay and reloads for byte and round comparisons. `output_budget_exhaustion_fails_the_next_call_before_execution` drops before authenticated reopen. No lock bypass. The secure mode and admitted-byte path fixes were already present at the starting revision.

## Next steps

Run the complete Stage C gate from implementation.md on one revision before considering D. Start with unchanged wire identity, Codex restart, cache and compaction checks, then verify the read-only and failure paths across generations. Keep the earlier audit list for non-gate ports, reducer negatives, management and eval, format 13 refusal, coverage and performance. Do not bless wire fixtures.

---

# Stage C test cutover, 2026-12-20, second session

**Still open. No push.** Worktree `/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log`, `feat/session-log`. Set TMPDIR and jobs as below. Never bless wire fixtures. Earlier handoff follows this update.

## Checkpoints and build

- `7533517e` ports fixture publication to checked send/reply/result/terminal transitions, reconnects metadata validation without snapshot replacement, removes obsolete page probes and heartbeat tests, starts the integration ports. `348e356f` switches unit probes to log views and retained generations.
- `90dd1d34` fixes turn-gap handling and direct agent instructions, updates transcript inventories and unmatched-start reporting. `a6bef101` persists late-bound root instructions before the first send, projecting them before the user across restart. This fixed the Codex second-turn tool budget difference (4875 vs 4944 bytes). `8ce74491` ports admission, isolation and damage probes and keeps unexecuted tool batches out of transcript rounds. Final checkpoint checks the newest admission before reservation, uses a partial length for a torn append and sets a provisional 14 fingerprint including session_log.
- First all-target build failed at private finalize in transcript_store; keep-going showed 14 integration targets and 223 lib test errors. `cargo build --offline --locked -j4 --all-targets` succeeded after the unit ports and again at 90dd1d34 (`target/tmp/build14`, `build90`, warnings remain). All-target check also passed before 8ce74491 (`checkend`). The last **full build at HEAD is unverified**. Later builds hit lock contention. A final targeted rerun (`endtests`) timed out at compile/link without a test summary. Do not infer green from earlier binaries.

## Gate evidence (pass/fail, not one run of HEAD)

Logs in target/tmp. g1.it: cli_contract 31/0, old context_recovery 5/35 (mostly removed files or second live handle), effective_compaction timed out. g2: effective_compaction 20/0 on retry, wire_identity 20/0, journal_projection 7/0, prompt_cache 21/0, request_calibration 24/0, stream_retry_transcript 1/0, transcript_reasoning 21/0, envelope_schema 4/0, envelope_serialization 4/0, session_state_versions 9/0. g3: transcript_cli 26/0 after path correction. Earlier failures included missing workspace in Codex, context_eval 61/2 (stale epoch and grader setup), envelope_process_cases 22/1 (exit 5 instead of 6), turn_deadline 23/1 (pending vs interrupted), transcript_cli 23/3 (missing directory), telemetry 25/1 and tool_interruption 19/4 (sidecar paths).

`g6.*.log` used available target/debug/deps test executables directly after Cargo contention. They are of mixed vintage. production_codex_wire_bodies_match_fixtures_across_agent_restart 1/0, context_eval 63/0, forced_context 20/0, turn_deadline 24/0, envelope_process_cases 23/0. prompt_cache_overflow 19/1, telemetry 25/1. Partial only: phase2 26/4 with oversized_search_output_is_bounded_before_retention unfinished; agent::over_limit_tests 17/11 with assistant_framing::assistant_dominated_long_turn_compacts_under_guard_and_continues unfinished; issue215_single_turn_compaction 19/0 with issue215_single_turn_latest_result_cannot_fit_reports_identical_measured_sizes and issue215_single_turn_observed_results_shrink_at_original_guard unfinished. The 75s limit stopped these. Earlier contention also timed out multiple cargo invocations.

Fresh `late` at 8ce74491: tool_interruption 23/0 (previously exposed an empty running round); context_recovery 17/2 on the rewritten target; session_format_guard 1/1. `corrupt_spine_fails_the_exchange_instead_of_truncating`: reservation succeeded after damaged ToolResult. `torn_publication_never_yields_a_mixed_generation`: b"torn" is a complete invalid length 1852993396. `persisted_layout_changes_require_a_store_version_bump`: old digest. Final edits address all three but require rerun and fingerprint review.

### Other failures, first errors from g6

- `atomic_cwd_pin_conflicts`: tests/phase2.rs:408:18: expected cwd-mismatch, got Err(invalid turn transition)
- `secure_modes`: tests/phase2.rs:552:14: called `Result::unwrap()` on an `Err` value: Os { code: 2, kind: NotFound, message: "No such file or directory" }
- `admitted_live_bytes_are_digest_only_after_authenticated_reopen`: tests/phase2.rs:1460:56: called `Result::unwrap()` on an `Err` value: Os { code: 2, kind: NotFound, message: "No such file or directory" }
- `output_budget_exhaustion_fails_the_next_call_before_execution`: tests/phase2.rs:167:30: open store: session busy
- `agent::over_limit_tests::assistant_pairs::one_recovery_keeps_reducing_oldest_batches_until_the_complete_guard_fits`: src/agent/over_limit_tests/assistant_framing.rs:36:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::diagnostics::reduced_but_oversized_preflight_names_both_estimates`: src/agent/over_limit_tests.rs:120:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::epochs::explicit_request_uses_existing_compactor_but_idle_turn_does_not_cut`: src/agent/over_limit_tests.rs:120:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::findings::genuine_history_shrink_retains_unaffected_metadata_and_is_idempotent`: src/agent/over_limit_tests.rs:120:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::findings::mandatory_history_rejection_calls_backend_exactly_once`: src/agent/over_limit_tests/findings.rs:69:5: assertion `left == right` failed
- `agent::over_limit_tests::over_limit_provider_verdict_is_returned_without_compaction_or_replay`: src/agent/over_limit_tests.rs:120:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::over_limit_preflight_compacts_once_and_proceeds`: src/agent/over_limit_tests.rs:120:47: called `Result::unwrap()` on an `Err` value: invalid turn transition
- `agent::over_limit_tests::diagnostics::reduced_but_oversized_live_request_keeps_latest_result_and_checkpoint`: src/agent/over_limit_tests/diagnostics.rs:170:5: assertion failed: after < before
- `agent::over_limit_tests::boundaries::latest_mandatory_mass_fails_without_dropping_new_calls`: src/agent/over_limit_tests/boundaries.rs:124:5: assertion `left == right` failed
- `agent::over_limit_tests::effective_compaction::current_tool_history_compacts_at_the_owning_request_source`: src/agent/over_limit_tests/effective_compaction.rs:56:86: called `Result::unwrap()` on an `Err` value: session busy
- `agent::over_limit_tests::accounting::compaction_does_not_refund_live_output_usage_under_backpressure`: src/agent/over_limit_tests/accounting.rs:65:90: called `Result::unwrap()` on an `Err` value: session busy
- `aggregate_overflow_keeps_one_terminal_envelope_and_replayable_tool_history`: tests/prompt_cache_overflow.rs:99:5: {"error":{"code":"session","message":"session limit exceeded","retry_attempts":0},"session_id":"overflow","session_state_version":14,"status
- `partial_tail_recovery_is_visible_and_store_reads_are_not_old_prefix_estimates`: tests/telemetry.rs:405:5: assertion failed: operations.iter().any(|o|

## Contracts, gaps and next actions

1. Rebuild all targets and rerun the full gate from one revision. Use the commands below, not overlapping Cargo jobs. Check all failures above, including phase2 path corrections made after its binary was built. Confirm guard hash after reviewing format sources. The pin still covers disconnected session files. Do not advance to D.
2. Fix real transition and budget failures. Inspect fixture rounds in reserve_after_prior and admission limits. Check lock ownership before reopening in accounting and effective_compaction. Preserve every wire, compaction, CLI, cache and transcript assertion. Investigate telemetry measured reads vs file length. The late root prompt projection needs review for raw replay, cost and seed ordering.
3. Finish test disposition against the original files. Coverage is incomplete: restore equivalent reducer negative/overflow tests (including attempt_overflow_is_a_typed_error and branch_seq_overflow_is_a_typed_error), context memory/drop, fit_saturated_wrap_up_refuses_completion, superseded_rate_quiesce_still_completes, policy-event and encrypted evidence checks, and durable prefix comparison in stream_retry projection. Audit the new public fixture-facing methods and remove unnecessary API exposure. Port remaining non-gate paths and transcript_store lock cases. Add 13 refusal byte/mode inventory. Finish previous steps 1 to 3 below including management and eval.

Contract changes: Decision 7 applies to sigterm_retains_shell_evidence, sigint_retains_shell_evidence, sigkill_leaves_pre_dispatch_tool_evidence_without_inventing_signal_marker, sigterm_then_tool_free_continuation_retires_only_current_marker and sigterm_during_provider_request_keeps_existing_signal_exit_semantics. Unmatched actions are interrupted, cancellation.tools replaces signal sidecar and start time; process exit checks remain. Decision 11 replaces renewal and reclaim with exclusive open through drop (exclusive_lock_covers_readers_and_writers_until_drop, active_pending_reservation_cannot_be_executed_and_stale_lease_reclaims). Decision 9 removes vault-file expectations in oversized_search_output_is_bounded_before_retention. Partial_tail telemetry has zero snapshot bytes. Version literals only in the envelope golden. No additional contract change approved.

```sh
R=/Volumes/ext3/acoliver/projects/llxprt-code-rs/session-log
cd "$R"
export TMPDIR="$R/target/tmp" CARGO_BUILD_JOBS=4
unset WIRE_IDENTITY_BLESS
cargo build --offline --locked -j4 --all-targets
cargo test --offline --locked -j4 --test context_recovery --test session_format_guard --test tool_interruption --no-fail-fast
```

---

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

## Stage C continuation from 7a360f2f (2026-12-20)

`089c6155` moved the format 14 store to `session::log_file`. Reply types and neutral requests live in `session::conversation`, with the public adapter exports unchanged. The test helper is a measured `src/log_fixture.rs` module. Removed the disconnected disk spine, nonce reservation and obsolete permit glue. The `constant_time_eq` unit test went with the unused helper; the digest vectors and streaming tests remain. The publication helper used to set up `safe_file` tests now lives only in those tests. `target/tmp/c2/d.log` records passes for fmt, quality, compat, coupling (base 724b93d176212d4fa0fe46ddc483ee9f5b279f65, no cycles or ledger rows), and all-target Clippy with warnings denied.

### Format 14 ports (original names)

- Decision 11: `cross_process_session_lock_times_out_without_mutating_slots` became `cross_process_session_lock_is_immediately_busy_without_mutation`. Hold the generation file, require status 4 and `session busy` in under two seconds, compare all log bytes and check unlock. `read_preserves_all_lineages_and_can_run_concurrently` became `read_preserves_all_lineages_and_refuses_concurrent_writer`: four attempts under a writer must be Busy, then four reads must agree on every parent and leave the tree unchanged. `reader_never_follows_session_symlinks_or_changes_permissions` and `incomplete_active_tail_is_read_without_repair_and_corruption_is_not_hidden` target log files, drop the writer before reading and damage a real frame.
- Decisions 2, 3, 5 and 11: `pressure_publishes_portable_seed_only` removes the predecessor before continuing. `stale_owner_cannot_promote_or_advance` became `successor_lock_excludes_another_owner` (second writer and transcript blocked, successor bytes unchanged, reopen after drop). `publication_fault_matrix` damages the active header and retained predecessor separately. `completed_tools_are_not_dispatched_again` and `older_transcripts_require_journal_id` share the new pressure setup without holding a second store. Replay, execution count and transcript assertions stay in place.
- Decisions 7 and 8: `sigterm_interrupts_retry_after_immediately` and `read_only_transcript_shows_synced_round_before_head_publication` expect Interrupted after writer loss. Keep the process signal, latency, round and no-repair checks.
- Waiting contract: `request_timeout_at_lease_margin_still_fails_validation` and `request_timeout_above_lease_margin_still_fails_validation` now use `explicit_limit` in the names. The exclusive bound remains 3540s. Assert exact request-limit errors and the accepted 3539s boundary.
- Decision 12: inspect generation files instead of the uncreated logical directory in `incomplete_head_after_implementation_edit_preserves_cause_and_timing_without_replay`, `truncated_body_after_implementation_edit_is_not_replayed`, `external_aliased_output_and_absent_config_with_explicit_profile_complete_normally`, `compiled_loopback_overcap_zero_calls_and_33mib_provider_error`, `successful_response_body_exact_cap_and_chunked_cap_plus_one`, `explicit_default_session_resumes`, `omitted_session_is_fresh_and_matches_its_directory`, `provider_reflected_credentials_are_scrubbed_end_to_end` and `provider_state_survives_forced_summary_restart_multiple_rounds_and_retained_history`. `format_12_refusal_leaves_tree_unchanged` asserts the current version is 14, keeping the refusal inventory.
- Decision 11 reopen setup: `mixed_naming_and_bulk_read_keep_live_bytes_but_reopen_digest_only`, `output_exhaustion_keeps_charged_naming_prefix_and_never_executes_suffix`, `socket_name_corrects_to_shell_in_same_turn_with_matching_history`, `bounded_backoff_exhaustion_keeps_partial_response_a_failure`, `original_deadline_bounds_backoff_without_sending_another_request`, `successful_reissue_and_permanent_errors_are_distinct`, `transport_retry_after_tool_checkpoint_keeps_prior_results_without_reexecuting_tools`, `informational_protocol_extensions_do_not_change_completion_or_tools`, `interrupted_tool_reply_is_discarded_and_identical_request_recovers`, `lifecycle_provider_and_post_terminal_failures_never_retry`, `repeated_http_interruptions_exhaust_with_three_durable_retries_and_no_tools`, `semantic_protocol_drift_reaches_terminal_json_without_replay_or_partial_tools`, `sse_provider_categories_reach_terminal_json_without_replay`, `unknown_provider_code_reaches_the_headless_error_message_without_replay`. Drop the writer, retain the independent read and reopen for archived rounds where needed.
- Message fixtures: `a_feed_regenerates_the_same_requests_and_stops_at_a_damaged_record` binds the missing system message before damaging message three. `provider_context_verdict_is_returned_without_a_second_attempt` publishes a follow-up before a second zero-call reply. `naming_failures_obey_existing_round_and_time_limits` uses production preflight. `correction_obeys_request_budget_and_original_turn_deadline` includes the reserved prompt. `later_invalid_call_preserves_executed_prefix` and `turn_byte_caps_keep_their_keys_messages_and_exit_status` call the outer failure close after directly invoking the inner operation, so terminal telemetry and failure publish together. No change to budget, timing, error, tool or release expectations.
- Decision 13 fixture setup: `base_wire_prefix_and_intents_survive_retry_and_bound_recovery`, `send_borrows_history_and_budget_scratch_is_request_local` and `cancellation_and_pre_admission_refusal_restore_the_raw_prefix` publish the render binding and completed read represented in the pinned input. Compare provider counts against that read, verify no extra admitted round on refusal and keep the wire and intent fixtures unchanged. `Script` and `Wire` attest stateless requests for the stream tests listed above, including `refusal_to_persist_retry_stops_before_any_reissue`; production defaults remain at-most-one-attempt. `a_feed_regenerates_the_same_requests_and_stops_at_a_damaged_record` uses the saved shape constructed by the cursor instead of calling resident-only reindex.
