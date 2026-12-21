# Issue 443: per-request Codex OAuth failover

Branch `feat/bucket-failover` starts at `fa7fa971` on `fix/profile-auth-block`. The work is local to `/Volumes/ext3/acoliver/projects/llxprt-code-rs/failover`. Nothing was pushed.

## Design and implementation

[Issue 443](https://github.com/vybestack/llxprt-code-rs/issues/443) and the [profile rules](https://github.com/vybestack/llxprt-code/blob/main/docs/cli/profiles.md#multi-bucket-failover) define selection. `construct_codex` resolves names for an explicit OAuth policy. The agent starts selection after reservation, when the selected branch is known. The request visits the last serving name first if present, then the remaining names in profile order. Missing and expired entries cost no send. A source failure stops selection. Profiles without `auth` retain their existing single-credential path.

`BucketControl` passes through both backend wrappers. `ResponsesBackend` reads the active pair for each attempt and checks replies against it. The vendored Codex HTTP client copies the stateless configuration and replaces both headers together. The SSE decoder distinguishes quota codes from throttling. Only the HTTP fold can attest zero translated events. Partial quota errors and transport loss after progress cannot trigger pool replay.

`Turn::send_attempts` reenters `gateway_round` on the same sealed history after a recorded rejection. Each send has a distinct permit, identity and retry ordinal. The generic backoff counter is separate. HTTP 402 and quota 429 advance immediately. A plain 429 gets one same-bucket backoff. HTTP 401/403 gets one refresh and rebind, advancing if refresh fails or the new pair is rejected. A refresh rereads under the OAuth lock and validates before publishing to the original store. No login runs. `model-buckets-exhausted` reports names and reasons only.

Session format 16 stores the serving name and failed names with typed reasons in `Reply`, folded into branch `Calls`. Ordinary telemetry does not supply the branch inheritance and atomic admission needed here. Rejected attempts do not select a new preference. No bucket metadata enters model messages. The format pin and fixed vectors changed. Format 15 sessions need their original build.

## Verification

All requested gates passed on this worktree: fmt, clippy all targets with warnings denied, xtask quality, compat and coupling-check against `724b93d176212d4fa0fe46ddc483ee9f5b279f65`, 146 model tests, 177 agent tests and 66 tests across reasoning_codex, wire_identity, session_format_guard and request_calibration. Another 61 log-file tests and 39 session layout, version and journal tests passed. Logs are under `target/`, with exit codes in `target/gates-final.log`.

The loopback tests check both SSE failure envelopes, paired headers, fresh permits with matching hashes and prefixes, selection after reopening the store, missing credentials, exhaustion, throttling, refresh success and rejection, credential echoes and no replay after progress. Reopen uses a fresh backend, agent and store in one test process.

## Remaining review and next command

Review the format bump and macOS refresh publication before merging. The test suite used fakes, not a live OAuth exchange or a native keychain write. Workers sharing a configuration root coordinate through the same lock. An external writer that ignores that lock can race the final Keychain read and write. Cross-session quota reset tracking is outside this issue. No live smoke or push was performed.

```sh
cd /Volumes/ext3/acoliver/projects/llxprt-code-rs/failover
export TMPDIR="$PWD/target/tmp" CARGO_BUILD_JOBS=4
cargo test --offline --locked -j4 --lib model_api::responses_backend::bucket_tests
```
