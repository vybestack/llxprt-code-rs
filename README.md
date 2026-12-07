# llxprt-code-rs

A headless, **process-per-request** coding agent for llxprt profiles, written in Rust
and built on [`serdes-ai`] 0.2.6. Each invocation:

1. loads an llxprt profile (and its auth key) from the normal llxprt-code config,
2. drives **one turn** of a coding-agent loop: model tool calls are executed, results
   are fed back with matching call ids, and the read/edit/test cycle repeats until the
   model stops or the bounded turn limit is hit,
3. persists session/turn state under the real config dir,
4. prints **exactly one JSON object to stdout** (including on failure).

Readable thinking is emitted as JSONL on stderr by default. Use `--emit all` for
additional text/call/result categories, or
`llxprt-code-rs transcript --session ID --json` for read-only look-back.
Cache usage has its own explicit create-only file: `--cache-observations cache.jsonl`.
It never writes to default stderr or the selected `--emit` transcript stream. Provider
prompt-caching settings remain independent; see [prompt caching](docs/prompt-caching.md).
See [transcript emission and look-back](docs/transcripts.md) for categories, limits,
reasoning availability, human viewing caps and branch lineage.

The project also ships a reusable library API ([`crate::cli`]), a black-box parity
harness ([`llxprt-parity`]), and scenario grading. The API key is only ever held
in memory; it is never logged or persisted.

> The equivalent implementation in TypeScript is the `llxprt-code` package in this
> workspace. `llxprt-code-rs` is the standalone Rust reboot. See
> [Known omissions vs llxprt-code](#known-omissions-vs-typescript-llxprt-code).

## Layout

```
src/
  main.rs        CLI binary: parse args, print the one JSON object, set exit code
  lib.rs         crate root
  cli.rs         args, profile/cwd/prompt resolution, turn resolution, public run()
  agent.rs       the turn loop: system prompt, tool-call execution, bounded cycle
  adapter.rs     SerdesAI wiring: OpenAI chat-completions request shape, tool schemas
  model.rs       ModelConfig resolution: profile key -> adapter settings (memory only)
  profile.rs     profile parsing + standard config-dir discovery
  session.rs     disk-backed session/turn store (flock + two-slot recovery, cwd pinning)
  tools.rs       tool specs and execution (file ops confined to --cwd), bounded shell
  harness.rs     black-box subprocess scaffolding shared by the parity binary
  grade.rs       structural / protocol / tool-use / build-test scoring
  bin/llxprt-parity.rs  the parity runner binary
tests/
  cli_contract.rs  offline black-box tests of the exactly-one-JSON contract
  phase2.rs        storage/branch/replay/lease/protocol tests via a mock backend
  process.rs       bounded-subprocess runner tests
```

## Architecture

```
  new process per request
  ┌─────────────────────────────────────────────────────────────┐
  │ llxprt-code-rs --session S --cwd W -p "prompt"  │
  │   cli::run                                          │
  │     profile → typed model API registry               │
  │       OpenAI Chat/Responses HTTP or Codex WebSocket  │
  │       route, model, typed settings, credentials      │
  │     session store → resolve_turn, pin/verify --cwd   │
  │     agent.run(turn)                                 │
  │       ┌────────── tool loop (bounded) ──────────┐ │
  │       │ model → ToolCall(id, name, args)           │ │
  │       │   execute_tool (confined to cwd)          │ │
  │       │ append to session transcript                │  │
  │       │ feed assistant + ToolReturn(call_id) back  │  │
  │       └───────────────────────────────────────────────┘  │
  │   stdout: {session_id, turn, status, summary, …}    │
  └─────────────────────────────────────────────────────────────┘
```

Design constraints kept on purpose, and why:

- **One process, one turn.** Durable session state lives under
  `<config>/code-rs-sessions/<id>`. The session log and snapshots track branch metadata;
  rounds, provider transitions, and context artifacts have separate indexed or append-only
  storage. Context publications stage a generation before swapping it into `committed`, with
  `.prev` retained during the swap. See [session storage](docs/session-storage.md).
- **Exactly one JSON object on stdout.** Scripts and the parity harness parse it directly
  with no line sniffing. All human-facing logs go to stderr.
- **Fail fast.** A missing keyfile, empty base-url, bad profile, or unsupported
  provider returns a JSON error with a nonzero exit instead of a silent fallback.
- **cwd pinning.** The first turn binds the session to its `--cwd`; later turns with
  a different cwd are rejected (`cwd-mismatch`) so a replayed/branched turn can
  never drift into another directory. A brand-new session is pinned before any tool runs.

## Shell risk

The `run_shell_command` tool is **disabled by default**. When enabled with
`--allow-shell`, the model may run arbitrary shell commands with your user privileges in the
project `--cwd` (bounded output and timeout, nonzero exit returned to the model). This is
real code execution. Enable it only when you trust both the prompt and the model. The runner
terminates the process group it creates, but a child that deliberately calls `setsid` can detach
and outlive that group. This is not descendant containment or a sandbox. Use a container or VM
when the command or generated build is untrusted. The parity `dsflash` scenarios opt in
explicitly with `--allow-shell` because they must run real tests to be graded.

## Profile / key resolution

The config dir is discovered exactly like llxprt-code
([`crate::profile::std_profile_dir`]): the CLI is **Unix-only**. Discovery order:

1. `LLXPRT_CONFIG_HOME` if set (tests and scripts use this),
2. `LLXPRT_CONFIG_DIR` if set (legacy alias),
3. `~/Library/Preferences/llxprt-code` on macOS,
4. `$XDG_CONFIG_HOME/llxprt-code`, then `~/.config/llxprt-code` on Linux.

Default profile: `dsflash-mi300x` (`<config>/profiles/dsflash-mi300x.json`).
Override with `--profile NAME` or `--profile-load /path/to.json` (mutually exclusive).

Key precedence (matches llxprt-code):

1. `ephemeralSettings.auth-key` (inline),
2. `ephemeralSettings.auth-keyfile` (`~` is expanded),
3. `settings.json` → `providerKeyfiles[provider]` (OpenAI and Anthropic; `openaivercel`
   also falls back to `openai`).

`settings.json` is a **shared, multi-tool file**: the TypeScript llxprt-code app writes its
own top-level keys into it (`ui`, `oauthEnabledProviders`, `providerKeyfiles`, ...), so the
Rust resolver reads only the sections it owns (`provider`, `budgets`, `paths`) and ignores
unknown top-level siblings — a shared root never blocks startup. Strictness is unchanged
*inside* each owned section: a misspelled owned key, a wrong type, a duplicate key, or an
invalid value is still a `settings-load`/`settings-resolve` config error. The CLI never
rewrites, migrates, or preserves sibling keys on write.

`ephemeralSettings.auth-key-name` names a provider key, never a keyfile path. It resolves
through the credential env selector `LLXPRT_PROVIDER_KEY_<NAME>` (the uppercased name with
`-` and `.` folded to `_`) and then the secure store (service `llxprt-code-provider-keys`,
account `<name>`; the native keychain on macOS). A name neither layer holds fails with a
fixed value-free refusal: the name is never treated as a path and no filesystem access is
attempted for it. Anthropic profiles use the Messages API, append `/v1/messages` to their configured base URL,
and authenticate with `x-api-key` plus `anthropic-version: 2023-06-01` (not bearer auth).
Codex is separate. On macOS it loads the native Codex OAuth credential from Keychain and does
not use API-key profile fields.

A profile with a **loopback** base URL and no `auth-key`/`auth-keyfile` is credential-less:
local OpenAI-compatible servers (LM Studio, ollama, llama.cpp server) take any or no key,
so the resolved key is empty and neither the file-profile refusal nor `settings.json` is
consulted. The transport then sends no `Authorization` header at all. An explicit credential field still resolves (and a missing keyfile still
refuses), and every non-loopback endpoint keeps requiring a key.

A *file* profile (`--profile-load`) must carry its own `auth-key`/`auth-keyfile` unless its
base URL is loopback; it never falls back to ambient `settings.json` credentials. The
resolved key lives only in [`ModelConfig`] and is never logged or persisted.

## Insecure HTTP gate

The `dsflash` profiles use a **remote plaintext HTTP endpoint on purpose**. Any `http://`
base URL whose host is not loopback (`localhost`, `127.0.0.1`, `::1`) is rejected
unless you pass `--allow-insecure-http` explicitly. HTTPS (any host) and loopback HTTP
stay allowed. Provider clients ignore inherited `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`,
and lowercase equivalents, so an ambient proxy cannot reroute a credential-bearing request.
Without the opt-in the CLI fails fast with a `model-config` `insecure http` error rather
than sending your key over plaintext by accident.

## CLI examples

```bash
# One turn of a starter project, default profile (dsflash-mi300x), plaintext-HTTP opt-in.
llxprt-code-rs --session demo-1 --cwd /tmp/ws --allow-insecure-http \
  -p "create a tiny python module + test and run it"

# With the shell tool enabled (real code execution; see "Shell risk").
llxprt-code-rs --session demo-1 --cwd /tmp/ws --allow-insecure-http --allow-shell \
  -p "create a tiny python module and run its test"

# Pipe the prompt; everything on stdout is one JSON object.
printf 'make a README.md' | llxprt-code-rs --cwd /tmp/ws2 --allow-insecure-http

# Explicit profile and a named later turn (continues the same workspace).
llxprt-code-rs --profile dsflash-mi300x --session demo-1 --cwd /tmp/ws \
  --allow-insecure-http --turn 2 -p "now add a double() helper and re-run tests"

# Different profile file.
llxprt-code-rs --profile-load ./my-profile.json --cwd /tmp/ws \
  --allow-insecure-http -p "..."

# Errors are still one JSON object with a nonzero exit.
llxprt-code-rs --profile definitely-missing -p "hi"
# {"session_id":"default","status":"error","error":{"code":"profile-missing","message":…}}
```

Example success object:

```json
{"session_id":"demo-1","session_dir":"…/code-rs-sessions/demo-1","turn":1,
 "attempt":1,"branch_id":"b1","branch":false,"replayed":false,"status":"ok",
 "summary":"…","tool_calls":7,"declared_tool_calls":16,"budget_exhausted":false,
 "prompt_digest":"bfee86137d1c2b3e"}
```

## Session-store capability query (worker repin)

```sh
llxprt-code-rs --session-state-versions < /dev/null
# {"session_state_versions":[10]}
```

Use this flag **alone**. It exits 0 with exactly one JSON object, without reading
stdin, profiles, credentials or sessions, creating files, or using the network.
The list contains only formats this build can load; there is no legacy reader or
migration. It is independent of the executable version and stdout schema version.

Every successful turn (including a persisted replay) reports the integer
`session_state_version` at the top level of its terminal envelope. Errors report
it too when an existing current-format snapshot can be identified, including
setup/usage/profiling failures and corrupt-log or busy-session errors. This is a
bounded, no-follow, read-only metadata inspection; it never repairs the store or
waits for its lock. Fresh setup failures and unidentifiable/corrupt snapshots omit
the field rather than inventing a persisted format. Non-turn outputs such as
`--print-config`, transcript rendering and the capability probe are not terminal
turn envelopes.

`session::STORE_VERSION` is the single persisted-format authority. Any
incompatible layout change must bump it. `tests/session_format_guard.rs` pins the
complete storage source trees (records, framed log/snapshot codecs, context
artifacts, vault, reasoning and telemetry), not just an empty sample record.
The guard is deliberately conservative: covered source edits require a version
bump and a new versioned fingerprint even if their layout impact is compatible.
This build writes and reads session format **10**. The session directory contains the framed session log and snapshots, indexed round-archive files, the provider-turn ledger, and a `context/` directory with committed context generations. Each generation contains a spine, vault manifest and encrypted vault slots, policy/checkpoint data, and request-prefix metadata. Rounds and provider transitions are read from disk on demand. There is no reader or migration for format 9 or older; a v9 session is refused, so start a new session.

## `--session` and `--turn` semantics (documented current behavior)

- `--session ID` is a directory name under `<config>/code-rs-sessions/`. Turn numbers
  restart per session and are 1-based. OpenAI Chat, public OpenAI Responses, and Codex HTTP
  use this validated label as `prompt_cache_key` unless prompt caching is `off`; it is
  independent of response-continuation state. See [prompt caching](docs/prompt-caching.md).
  Omitting `--session` uses the literal label `default`. Do not use a sensitive value as a
  session ID.
- No `--turn` runs the **next** turn: the first invocation of a session runs turn 1,
  the second runs turn 2. Earlier rounds and provider transitions remain in disk-backed
  archives and are read as needed; the selected branch continues in the same workspace.
- `--turn N` where `N == latest+1` runs that next turn. `N <= latest` **replays** that
  turn: a completed branch with the same prompt at that turn is served entirely from the
  persisted session with no model request. If you pass a **different** prompt for an
  earlier turn, that becomes a new branch with explicit parent lineage and a fresh `branch_id`
  and does not corrupt the other turns' transcripts. Turn 0 is a usage error; a gap above
  `latest+1` is rejected.
- The session log stores branch metadata and references to archived rounds. Round payloads
  live in indexed `round-data-*` files; provider transitions live in
  `provider-turn-ledger.log` with a separate manifest. Context state is published in
  `context/committed` generations. Replays use persisted records and do not rewrite history.
- `--cwd` is pinned to the session on its first turn; subsequent turns on the same session
  with a different cwd are rejected. `-p`/`--prompt` sets the prompt; when it is
  omitted the entire stdin is the prompt.

## Tool subset

`read_file`, `write_file`, `replace`, `list_directory`, `search_file_content`, and
(only with `--allow-shell`) `run_shell_command`. File paths are resolved relative to
`--cwd`; writes create parents inside the root and paths (including symlinks) that escape
are rejected. For `list_directory` and `search_file_content`, use `"."` or `""` to
select the project root, or a named relative directory such as `src/tools` for a
nested directory. Omitting the optional search `path` selects the root; listing
requires `path`. Absolute paths and every `..` component are rejected, and neither
directory tool traverses symlinks, even when their targets are inside the root.
Root directory representations are not file paths for `read_file`, `write_file`, or
`replace`. Tool arguments are strictly typed (missing required, wrong type, unknown extra
fields all fail). `read_file` honors an exact bounded `limit` (at most the requested
bytes, with an explicit truncation marker) and an exact `offset`. `read_file` and
`search_file_content` accept `max_output_bytes` to clamp both successful and error results
below the session's remaining output budget. `replace` requires `old_string` to match exactly
once (or an `expected` count that matches exactly)
and a replace on a file above the supported size cap is rejected **without any
mutation**. `search_file_content` walks descriptor-relative (no symlink follow) and is
**hard-capped**: recursion depth, entries visited, aggregate source bytes read, aggregate
result bytes, and result count each have a hard cap; when a cap fires the walk stops
immediately at that point and the result carries an explicit truncation note with the
reporting reason(s). `list_directory`
and `search_file_content` never follow symlinks and cap their items/bytes. Materialized
history, single model responses (both the agent's round and the transport's 64 MiB
provider body cap), prompts, stdin, session files, tool output, and the inventory are all
bounded. Shell commands run via `/bin/sh -c` in `cwd` with a bounded timeout and
bounded combined stdout+stderr (a signal or timeout is surfaced to the model); they run
with your user privileges and are **not** sandboxed, so they are not confined by the
tool layer. Nonzero exits are reported to the model so it can repair the code.

## Base URL, endpoint routes, and `top_k`

Endpoint routes are target-qualified. Chat Completions accepts an origin, `/v1`,
`/chat/completions`, `/v1/chat/completions`, or any nested path prefix that is a prefix of
the final route, such as z.ai's `/api/paas/v4` or FriendliGLM's `/serverless/v1`; one
trailing slash is allowed, a bare origin keeps the documented `/v1/chat/completions` route,
and a declared path prefix keeps that prefix and appends `/chat/completions` to it. Public
Responses accepts an origin, `/v1`, `/responses`, or `/v1/responses`. Each form normalizes
to exactly one API suffix. A base whose path already repeats the chat/completions
suffix, or that carries an empty path segment, fails with a fixed
`model-config` error before credential lookup or a request. Userinfo, query, and fragment are
rejected. The redacted
`scheme://host:port` rendering is never substituted for the request URL. Typed parsing
stays limited to the parameters the client itself consumes (`temperature`, `top_p`/`topP`,
the max-output family, `seed`, `chat_template_kwargs`, `clear_thinking`, and `top_k` for
the Anthropic constructor field). Every other `modelParams` key, including `top_k`/`topK`
on Chat, `presence_penalty`, `frequency_penalty`, `min_p`, `repetition_penalty` and
`thinking_token_budget`, is forwarded verbatim onto the Chat and Anthropic wire, which is
how OpenAI-compatible local servers (llama.cpp, vLLM and similar) receive sampling knobs
such as a top-level `top_k` field; OpenAI's own API rejects keys it does not define.
Anthropic Messages keeps a typed `top_k` on the request; it forwards the untyped keys too
and refuses `seed` and `chat_template_kwargs` as keys it cannot apply. Codex and public Responses
retain their provider-specific parameter restrictions. `n` and `best_of` refuse in every
mode with an error that says why: they change the response shape this client cannot
parse.

`--model-params-mode loose|known-model|strict` (also `LLXPRT_MODEL_PARAMS_MODE`)
controls untyped `modelParams` keys. The default `loose` mode forwards them verbatim
on Chat and Messages requests. `known-model` checks the shipped registry, including
its per-provider acceptance overrides; `strict` refuses untyped keys. In every mode,
known parameters that cannot be applied fail with a key/provider diagnostic, not a
warning followed by success, and so do the response-shape keys `n` and `best_of`.
Applicability uses the resolved provider/API: a registry
entry does not add transport support. Responses transports have no extra-field wire
channel and refuse forwarded keys rather than silently discarding them. Parameter values
are not included in these local refusal messages.

## JSON output contract

The versioned [stdout envelope JSON Schema](docs/envelope.schema.json) publishes the
**structural** serialized-output contract: required field names and JSON types, status
discrimination, fixed-width integer bounds, safe session-component syntax, and rejection of
unknown fields. The schema is generated from the same Rust types used by the CLI producer and
the harness consumer.

- **Structural:** Exactly **one** JSON object on stdout, both on success and on error, for every
  invocation. stderr may carry logs; the parity harness and `cli_contract` tests assert this.
- **Structural:** Success contains `session_id`, `session_state_version`, `session_dir`, `turn`, `attempt`, `branch_id`,
  `branch`, `replayed`, `status: "ok"`, `summary`, `tool_calls` (int),
  `declared_tool_calls` (`-1` means unlimited), `budget_exhausted`, and `prompt_digest`.
- **Structural:** Error contains `session_id`, `status: "error"`, and
  `error: {code, message}`.
- **Process/semantic:** An error has a nonzero exit: 2 usage, 3 config, 4 session, 5 model,
  or 6 turn. Success exits 0. The harness separately enforces session and turn identity,
  1-based attempts, digest equality, and tool-budget relationships; these relational rules
  are not claimed by the structural schema.
- **Protocol exception:** `--help`/`--version` are the only stdout exceptions (Clap renders
  them and exits 0).
- A missing value for `-p` or an unknown flag is a usage error on the main CLI:
  strictly one JSON object and exit 2. Clap never prints raw help text for these.
  The main CLI has no scenario argument; `llxprt-parity` (a separate binary) is the
  command that takes `--scenarios` and treats an empty or unknown scenario allow-list as a
  usage error. Parity contract is covered under [Parity harness](#parity-harness); the
  JSON-on-stdout + nonzero-exit contract above applies to the main CLI.

The schema `$id` is immutable and versioned (`v1`). Any newly emitted field is breaking for
strict consumers and therefore requires a new artifact with a new `$id`; prior schema versions
remain under `docs/`. The wire envelope intentionally has no version-discriminator field, so
current wire bytes remain unchanged. The generation drift check proves code/artifact agreement,
not compatibility between schema versions.

`--param` is not a flag of this binary. Turn continues (a later turn without `--turn`,
or `--turn N`) call the model again against the persisted session; `--branch BRANCH`
starts a new branch. Replays happen only when the same prompt is re-run against the same
turn in the same lineage. `publish = false` in `Cargo.toml`: the vendored
patched `serdes-ai` path dependency cannot be published to crates.io. `cargo
package` is **not** a release gate; the release build is of this source tree in place
with the `vendor/` path deps (the vendored `serdes-ai` tree is required to build
and is never excluded from the source). The SerdesAI MIT notice shipped with the vendored
distributions is recorded in `THIRD_PARTY_LICENSES/SERDES-AI-MIT.txt`.

## Reasoning (actual behavior)

Reasoning behavior depends on the selected API. Public OpenAI Responses and Codex Responses
forward their validated reasoning effort and summary settings (default summary `auto`),
request encrypted reasoning, and replay returned private continuation state. Readable
thinking is emitted and persisted by default, separate from that private state. Anthropic
signed/redacted blocks and compatible Chat `reasoning_content` are retained for tool
continuation; no opaque fields enter transcript display. Public Responses also supports
validated text verbosity. OpenAI Chat sends non-streaming Chat Completions. With
`reasoning.effortWireFormat: "openai"` it sends `reasoning.effort` (one of `none`, `minimal`,
`low`, `medium`, `high`, `xhigh`, `max`) as the top-level `reasoning_effort` field; otherwise it
sets no reasoning field and the effort is a local prompt note. `socket-timeout` (milliseconds)
sets the provider request timeout and must agree with `stream-first-response-timeout-ms` when
both are present.
Request-side keys the Chat path cannot apply are rejected unless existing `dsflash` compatibility
requires retaining them as local flags. Those compatibility-only fields are not forwarded: `shell-replacement`, `emojifilter`,
`stream-idle-timeout-ms`, `requires-auth`, `streamIdleTimeoutMs`, `maxRetrywait`,
`reasoning.maxTokens`, `reasoning.budgetTokens`, `autokimi-style`, `sandbox-base-url`,
`default-tools`, `tool-format`, `reasoning.enabled`, `reasoning.includeInResponse`,
`reasoning.includeInContext`, `reasoning.stripFromContext`, `reasoning.effortWireFormat`
(other than `"openai"`), `reasoning.enabledWireFormat`, `reasoning.enabledMap`, `reasoning.effortMap`,
`reasoning.format`, `reasoning.fieldName`, `reasoning.update`, and `reasoning.display`.
An `ephemeralSettings` key the port does not recognize never refuses the profile on any
provider: it loads as inert metadata and one value-free stderr warning per profile load
names the ignored keys sorted. Recognized keys with invalid values still fail fast.

## Scope and platform

`llxprt-code-rs` is **Unix-only** (macOS/Linux; the process runner uses
`setsid`/process groups). Interactive mode, emoji filters, hooks/permissions, telemetry,
token-usage logging, streaming, and the full llxprt-code tool catalog are not ported.
The session store and subprocess runner are Unix-only by design; there is no Windows support.

## cwd safety

Sessions are pinned to a working directory in their persisted session state on the first turn
and enforce it on every later turn (`cwd-mismatch`). File tools retain one descriptor-relative
workspace capability for the complete turn; path arguments cannot escape it through `..`,
absolute paths, symlinks, or a concurrent rename of the workspace path. `run_shell_command`
is separate host execution enabled only by `--allow-shell`. Its process-group supervision is
not a filesystem sandbox, and a process that deliberately detaches into a new session can
outlive that process group.

### Concurrency contract for `replace`

`write_file` and `replace` calls serialize on an advisory lock held through each write. The
lock is attached to the retained workspace directory, so cooperating LLxprt processes that opened
the same directory inode cannot interleave those operations. `replace` reads the target, derives
replacement bytes, then publishes them atomically with a temporary file and rename. Immediately
before the rename it re-opens the final name no-follow and verifies identity (`dev`/`ino`), file
type, size, and a SHA-256 digest against the bytes from which the replacement was derived. A
change detected by that check returns a conflict. Callers can also pass `expected_sha256`, an
independently computed full 64-character lowercase hex SHA-256 of the complete current content,
as an up-front precondition. An empty, abbreviated, wrong-length, uppercase, or non-hex value is
refused as invalid syntax before any write; a well-formed but stale value is refused as a
mismatch that reports the current full digest. Before retrying, use `read_file` to recheck the
current content and confirm that both the old text and proposed replacement are still intended;
then use the reported full digest. Prefix matches are never accepted.

The advisory lock only coordinates programs that honor it. The verification is not an atomic
compare-and-swap because the re-open/verify and rename are separate syscalls. An unrelated process
can change the name between those calls, so callers must not treat `replace` as protection against
uncoordinated external writers.

## Offline checks

```bash
cargo fmt --all -- --check
cargo fmt --all --manifest-path xtask/Cargo.toml -- --check
cargo test --offline --locked --manifest-path xtask/Cargo.toml
cargo clippy --offline --locked --manifest-path xtask/Cargo.toml --all-targets --all-features -- -D warnings
cargo xtask quality
cargo clippy --offline --locked --workspace --all-targets --all-features -- -D warnings
cargo test --offline --locked --workspace --all-targets --all-features   # the full suite
cargo +1.88.0 check --offline --locked --workspace --all-targets --all-features
RUSTDOCFLAGS="-D warnings" cargo +1.88.0 doc --offline --locked --workspace --all-features --no-deps
cargo audit --no-fetch               # works only when a local advisory cache exists
bash scripts/verify-vendor-licenses.sh
cargo build --offline --release --locked --workspace --all-features
bash scripts/build-source-bundle.sh
```

`cargo package` is explicitly **not** a release gate and is never run in CI: the crate is
`publish = false`, and the release artifact is the source tree built in place with its `vendor/`
path dependencies. The local `cargo` gates above use `--offline`; loopback provider tests never
contact an installed endpoint. In CI the audit job installs a pinned `cargo-audit` and runs
`cargo audit` with a normal network fetch. A local `cargo audit --no-fetch` only works
when a local advisory cache already exists (it is a local-only gate, never a CI command).

### Rust size and complexity limits

`cargo xtask quality` enforces four fixed production limits: 800 effective lines per file,
80 effective lines per function or method, cyclomatic complexity 25, and cognitive
complexity 30. `cargo xtask loc` and `cargo xtask complexity` run the two metric groups
separately. `cargo xtask lint` runs root formatting, strict Clippy, and all four metrics.
A value equal to a limit passes; a value above it fails.

The production scope is every Rust file under the root crate's `src/`, including
`src/bin/` and ordinary in-tree test modules under `src/`. The `tests/` integration directory,
vendored code, and the `xtask` implementation are outside that scope.
Blank and comment-only lines do not count toward effective LOC. Multiline code constructs
count each occupied code line once. Function spans include signatures, attributes, closing
braces, and nested closures. Free functions, implementation methods, default trait methods,
and nested functions are measured independently.

Cyclomatic complexity starts at 1 and counts `if`/`if let`, loops, match arms after the
first, match guards, and each `&&` or `||`. Cognitive complexity starts at 0. Structured
decisions add one plus their nesting depth; additional match arms, guards, boolean sequence
changes, and recognized direct recursion each add one. Direct recursion is recognized through
a bare name, `self::name`, `Self::name`, or `self.name()`. Nested functions are separate units;
closures remain part of their containing function. These metrics cover authored syntax in the
parsed source files, not compiler-generated code from derives or dependency macros. Local macro
definitions and `include!` fail closed because they could hide authored functions or control flow
outside that syntax tree. Renamed `include!`, path-selected modules, and macro invocations
containing explicit function or complexity-bearing syntax also fail closed.
The limits cannot be raised or bypassed through command-line options, baselines, allowlists,
per-file exceptions, or suppressions. Syntax, prohibited macro expansion, or source traversal
errors fail the gate.

`cargo xtask coupling-check` is a read-only, deterministic production-module coupling gate. It discovers every public and private top-level module declared by `src/lib.rs` (including brace-bodied inline modules), recursively scans each module's production Rust files, and reports dependencies, cyclic strongly connected components, and the exact deterministic minimum feedback arc set. `xtask/coupling-ledger.tsv` records owned burn-down debt; it is not a suppression list. Every current feedback edge needs a row, and every row must remain in the current feedback set or be removed as stale debt.

CI checks out full history and runs `cargo xtask coupling-check --base-ref <base-commit> --owner-check`. It compares the checked-in ledger with the merged base ledger, permits ordinary shrinkage, rejects same-PR ledger growth, and fail-closed verifies every distinct owner as an open issue in `vybestack/llxprt-code-rs`. A valid base commit with no ledger permits this gate's one-time initial seed. An exceptional, pre-committed addition may be validated locally with `cargo xtask coupling-check --base-ref <REF> --owner-check --accept-new-coupling`; the explicit flag requires the same open-owner boundary and never edits the ledger. Plain local checks, Cargo tests/clippy, and release gates stay offline and never contact GitHub or honor acceptance.

The [module boundary audit](design-docs/module-boundary-audit.md) records issue #67's
landed modularity seams, public-boundary test evidence, and follow-up findings;
it distinguishes the existing acyclic/debt enforcement from a fixed layer policy.

## Documentation layout

- `docs/` is user/operator documentation: configuration, commands, supported behavior,
  troubleshooting and release verification. Its eligible committed contents ship recursively.
- `design-docs/` is repository-only system/architecture design and cross-delivery coordination.
- `project-plans/` is repository-only spec proposals, implementation plans and issue-specific
  investigation/acceptance evidence. It is distinct from the broader architecture designs.

The internal links in the following development section refer to the full Git repository;
those documents are intentionally absent from distributed source archives.

## Architecture delivery evidence

The [issue #169 integration evidence index](design-docs/architecture-delivery/architecture-integration-evidence-index.md)
routes the assessment recommendations through their existing owners and distinguishes
source inventory, production integration and independently demonstrated workloads. Use the
[completion contract](design-docs/architecture-delivery/architecture-evidence-contract.md),
[explicit worker handoff](design-docs/architecture-delivery/architecture-evidence-handoff-template.md) and
[driver skill](.agents/skills/rs-architecture-delivery/SKILL.md) together. Helper coverage
or a clean tree does not prove composed acceptance or transfer an API lease. OCR/external
review is disabled per Andrew directive 2026-10-09; all other gates remain required and the
handoff is an open PR, not a merge.

## Source release bundle

Because there is no `cargo package` (see above), the distributable source artifact is a tarball
archived from one clean committed Git snapshot. Membership is selected by the explicit
[directory/glob release policy](scripts/source-bundle-policy.txt), not by tracking alone or a
hand-maintained inventory of source files. The generated manifest inventories that selection.
Publication fails when `HEAD` is absent, tracked changes or untracked inputs exist, required
inputs are missing, or the archive differs from the policy-selected committed member set.
Build and verify it with:

```bash
bash scripts/build-source-bundle.sh            # build dist/... then verify it
bash scripts/verify-source-bundle.sh         # verify the existing dist/... tarball
bash scripts/build-source-bundle.sh --list   # print the exact member list, no build
```

What it contains: explicitly selected root build metadata, license, README, patch notes and
`SERDES-AI-*.patch`; eligible committed contents recursively under `src/`, `tests/`, `scripts/`,
`xtask/`, `.cargo/`, `.github/`, `docs/`, `examples/`, `evals/`, `evalwork/`, `provenance/`,
`THIRD_PARTY_LICENSES/`, `vendor/`, `vendor-upstream/` and `registry-vendor/`.
New source files and user guides under those trees ship without a packaging-list edit.
Unknown root files do not automatically ship. `design-docs/`, `project-plans/` and `.agents/`
are repository-only and excluded entirely, including their directory entries and manifest
members. Internal documents are neither embedded in executables nor needed by offline tests.
The required-input floor, vendor provenance pairing and integrity checks still apply. Retaining
all vendor lockfiles permits byte-for-byte reconstruction from the upstream archives and patch;
the models lockfile is also required by its direct locked provider tests. The bundle includes the
generated member manifest `THIRD_PARTY_LICENSES/source-bundle.txt` and the per-file content
manifest `THIRD_PARTY_LICENSES/source-bundle.sha256`. The 11 retained
`vendor-upstream/*.crate` archives have the crates.io SHA-256 values recorded in `PATCHES.md`;
`scripts/verify-vendor-provenance.sh` applies the retained patch to fresh extractions and requires
an exact match with `vendor/`. It never contains `.git`,
`target/`, `dist/`, `llxprt-parity-out/`, logs, `.DS_Store`, or cargo-vendor
scratch, and the build fails if one is found where it would be bundled. The archive has a
single top-level `bundle/` directory. The builder rejects symlink inputs. An output must be outside
the physical source tree or a proper descendant of its physical `dist/` directory; `dist/` itself
is not a file destination. Verification snapshots the archive before
validation, validates all member names and types before extraction, rejects paths outside
`bundle/`, links, and special files, requires zero-size directory payloads, and enforces limits
of 128 MiB compressed input, 16 MiB per regular member, less than 384 MiB aggregate
regular-member bytes, and 448 MiB for the complete expanded tar stream, including concatenated
gzip members, headers, and metadata. It requires the byte-sorted embedded manifest to match the
trusted verifier tree's selected member set, generated from the same directory/glob policy rather than from
archive-authored data, checks the extraction in both directions, and compares every regular source
file digest with the verifier's checked tree. Release verification must use
`verify-source-bundle.sh` from the matching reviewed tag so that this content comparison binds the
artifact to that tag; another revision may intentionally have different source bytes or policy.
Standalone verification stops there and does not execute archive-controlled code.
Before checking the committed source identity or constructing an archive, the builder starts the
publisher and waits until it has walked the physical output path no-follow and retained its deepest
existing directory. After the commit check, the publisher creates only components that were absent
during setup, pins the final output directory, and acknowledges it. It then waits on an inherited
anonymous pipe for the candidate pathname, opens and unlinks the candidate, and retains both
publication descriptors through explicit local-source verification. Rust 1.88 xtask tests and the production quality gate, strict root test/release gates,
and direct locked SerdesAI provider and model tests use private target directories. On success, the
publisher installs the retained, digest-checked bytes through a descriptor-bound, create-only
primitive. Linux copies into an anonymous `O_TMPFILE` and links that descriptor into the retained
output directory. macOS clones the retained, already-unlinked source descriptor with
`fclonefileat`, which requires clone-compatible source and destination filesystems and otherwise
fails before publication. A concurrent final-destination winner is never replaced. Source-name,
output-parent, and destination-directory substitution cannot redirect publication. The builder's
original writable pathname is never published.

The retained archives are also bound to crates.io checksums, upstream Git commit/tree identity, and
the upstream license Git blob by `provenance/serdes-ai-0.2.6.json`. See
[`docs/release-provenance.md`](docs/release-provenance.md) for independent verification, immutable
tag and release requirements, atomic release-record publication, and signed GitHub attestation
verification.

Before the one-shot zero-asset GitHub Release `POST`, the tagged workflow publishes the archive and
sidecar as OCI blobs in the public `ghcr.io/<owner>/<repo>-source` package. A deterministic OCI
manifest binds those digest-addressed files to the tag and commit. A preflight check refuses an
observed same-commit-tag collision. OCI Distribution has no portable create-only tag update, so the
commit-qualified tag is mutable discovery metadata; same-ref workflow serialization prevents normal
publication runs from racing, while digest-qualified references remain authoritative. Publication
anonymously retrieves the manifest, config, archive, and sidecar by digest and attests the files and
OCI manifest. The release body contains the stable digest URLs. A package's first GHCR
publication defaults private, so it must fail before release creation until an administrator makes
the package public; the exact-content rerun is safe. GHCR has no default automatic package expiry and
this repository has no cleanup automation. Package administrators retain the ability to delete
objects. See the provenance guide for bootstrap and verification details.

The bundle contains the complete crates.io source closure for all 13 retained lockfiles.
`scripts/verify-registry-vendor.py` checks the package inventory, package checksums, file inventory,
and every vendored file digest. Bundle verification runs with an empty temporary `CARGO_HOME`,
`--offline --locked`, unusable network proxies, and fresh target directories. The manifest is
written inside the staged bundle and the checked tree is never mutated, so repeated builds over the
same sources are repeatable. `bash -n` and ShellCheck on
`scripts/*.sh` are CI gates; on GNU tar the archive is byte-reproducible, on BSD/macOS
tar (no GNU ordering flags) it is well-formed but not byte-reproducible.

## Parity harness

`llxprt-parity` is a separate binary (`cargo run --bin llxprt-parity -- --help`).
It defaults to the `dsflash-mi300x` profile (use `--profile NAME` to override). For
each scenario it:

1. creates a fresh isolated workspace and a unique session id,
2. invokes the **real CLI as a subprocess** (`LLXPRT_CODE_RS_BIN` env var, or the
   `cargo test`-baked binary path) with `--allow-insecure-http` and `--allow-shell`
   passed explicitly,
3. parses strictly **one JSON object** per invocation (typed extraction, exit `0` checked),
4. preserves the raw stdout/stderr **bytes** verbatim (exactly as captured, possibly
   invalid UTF-8), with explicit per-stream truncation flags, plus the typed meta on
   disk,
5. aborts follow-ups after the first failed turn,
6. writes a JSON report and prints it, exiting nonzero if any requested scenario fails its
   grader (build, structural, protocol, or hidden-grader evidence, not protocol alone).

```bash
LLXPRT_CODE_RS_BIN=target/debug/llxprt-code-rs \
  cargo run --bin llxprt-parity -- --scenarios starter      # live smoke, default

LLXPRT_CODE_RS_BIN=target/debug/llxprt-code-rs \
  cargo run --bin llxprt-parity -- --all                   # starter, pong, flappy, encryption

LLXPRT_CODE_RS_BIN=target/debug/llxprt-code-rs \
  cargo run --bin llxprt-parity -- --scenarios pong,encryption --out /tmp/parity-out
```

The parity binary prints progress to stderr and exactly one final JSON object to stdout. It
publishes the report path create-only and prints that path only to stderr. A failure before
publication emits `error.code = "report-persist"` and exits 3. If the final file is already
visible but a later directory-sync or cleanup step fails, stdout instead reports
`report-published-durability-unconfirmed`, includes `published: true` and the published report,
and exits 3. The default path is `llxprt-parity-out/report-<run_id>.json`.

### Scenario grading

Four scenarios: `starter` (tiny Python module + test), `pong` (headless Pong core,
text runner, tests), `flappy` (headless Flappy core, ASCII runner, tests), and
`encryption` (a Rust library using an established crypto crate with roundtrip and
wrong-password/tamper tests). Each may use follow-up turns within a per-scenario budget.

The report is evidence, not claims:

- `scores.protocol` — every CLI invocation returned `"status":"ok"` with every required
  envelope field, the requested session and turn, and exit code 0.
- `scores.tool_use` — the CLI's validated per-turn `tool_calls` (the model's own
  executed tool-call count for the turn, from the typed envelope) are >= 2 total for a
  full score. The evidence never comes from scanning session branches.
- `scores.build_test` — the **grader re-runs** the real check in the produced
  workspace: `python3 test_pong.py`, `python3 test_flappy.py`, the starter python
  check, or `cargo test --offline` for encryption.
- `scores.structural` — the required files exist, each a real non-symlink regular file
  (`score_present`), and the file inventory is sorted and capped with a truncation flag.
- `hidden_graders_pass` — deterministic behavioral probes of the produced files (e.g. the
  starter's `math_utils.py` defines `add` and `test_math_utils.py` exercises
  `add(2,3)`). Hidden graders read no-follow and cap file size.

A scenario only passes when protocol, tool-use, build/test, structural, and hidden graders
all pass.

## Known omissions vs TypeScript llxprt-code

- **Interactive mode**, emoji filters, hooks/permissions system, `--param`, and the full
  llxprt-code tool catalog are not ported.
- **User-facing streaming, telemetry, and token-usage logging** are absent. OpenAI Chat and
  public Responses use non-streaming HTTP requests. Codex consumes provider WebSocket stream
  events internally and returns one completed model response to the tool loop.
- The `context-limit` preflight uses a 3-bytes-per-token request-size heuristic. It is not the
  provider's tokenizer and cannot guarantee acceptance at the model's exact token boundary. The
  separate hard byte caps still bound request construction and transport.
- The parity harness preserves the CLI's raw stdout/stderr bytes on disk with an explicit
  truncation flag from the bounded runner; a captured stream larger than the cap is
  truncated, never spliced.
- OpenAI Chat does not forward Responses reasoning; it forwards `reasoning_effort` only with
  `reasoning.effortWireFormat: "openai"`. Responses targets forward only
  their validated reasoning fields. Chat-compatible `dsflash` flags remain prompt notes or
  documented local compatibility fields.

## Sessions

- **Lifecycle and leases.** A reserved branch is `pending` under a unique owner token with a
  1-hour lease, renewed around every model request and checkpoint. A `pending` branch whose
  lease has expired can be reclaimed by another process; a live pending reservation by another
  owner is `busy`. Renewal, checkpoint, finalize, and fail all re-verify the owner token,
  prompt digest, and turn, so a stale owner can never mutate a reclaimed branch.
- **Grader semantics.** Protocol, tool-use, build/test, structural, and hidden-grader scores
  are independent behavioral graders: each is computed from its own re-run (or no-follow file
  probe), a scenario only passes when all pass, and a good score in one category cannot cover
  for a failure in another.

[`serdes-ai`]: https://crates.io/crates/serdes-ai
[`crate::cli`]: src/cli.rs
[`llxprt-parity`]: src/bin/llxprt-parity.rs
[`crate::profile::std_profile_dir`]: src/profile.rs
[ModelConfig]: src/model.rs

## Memory profiling

`--mem-profile PATH` is an opt-in, default-off mode that streams one JSON object per line to
a create-only, mode-0600 file. It samples the `agent_process_rss` scope: current resident bytes
and the process high-water mark. Linux reads `/proc/self/statm` (so a mounted, readable `/proc`
is a runtime prerequisite); macOS reads `mach_task_basic_info`. `getrusage(RUSAGE_SELF)` supplies
the peak, normalized from KiB on Linux and bytes on macOS.

This scope excludes descendant processes (including shell tools), and RSS describes resident
mappings rather than owned Rust heap; freed pages may remain resident. Samples describe the
interval named by `observed_after`. Allocations made and freed between boundaries are invisible,
and `ru_maxrss` cannot attribute an exact instant—continuous sampling would be needed for that.
Model calls, tool executions, and forced summaries therefore have paired before/after boundaries.

Events are ordered only by `seq`; timestamps are informational. An orderly run ends in
`profile_complete`, including agent failures. A crash, OOM, or SIGKILL can leave prior complete
lines; a missing terminal record means partial evidence. Sink, sampling, write, or sync failures
produce the typed `mem-profile` stdout error and exit code **7** rather than silently succeeding.
The profile is finalized before the one stdout envelope is printed, and a successful profile emits
one payload-free summary line on stderr.

Related telemetry quantities can be joined by `round_index` and `call_index`:

| Memory profile field | Related telemetry quantity | Relationship |
| --- | --- | --- |
| `executed_tool_calls` | per-round call counts | Same calls, run total versus per-round count |
| `model_reply_mapped_bytes` | reply token counts | Same reply, mapped bytes versus tokens |
| `round_index`, `call_index` | round/call identifiers | Same identifiers |

### Bounded request retries

The host reissues an identical provider request on typed HTTP 429 throttles,
transient 5xx/408 refusals and connection-establishment failures, with at most **three retries** (four
attempts including the original). The cap is shared with preterminal Responses
stream reissues for that request. Transient classification alone does not authorize
replay: partial response heads, body loss, sent-request loss and ambiguous request
timeouts remain terminal with `request not replayed`, preserving typed cause and
provider-call timing when available (#363).
Backoff uses exponential equal jitter (250–500ms, 500–1000ms, 1000–2000ms), added
above the provider's `Retry-After` minimum, with each wait bounded to 30 seconds.
A hint greater than 30 seconds fails explicitly without an early retry. Exhaustion
keeps exit 5 and the last `model-<class>` error code; `error.message` states the
used and remaining retry budget. Final envelopes also report `retry_attempts`
(`error.retry_attempts` on live-turn failure), counting reattempts actually issued
in this invocation. A completed replay reports zero. No alternate provider or
model is selected.

Retries remain inside the original `--turn-time` deadline; signal cancellation
interrupts a wait immediately. Completed tools are not rerun, and failed requests
add neither a model reply nor a tool round to history. Quota/billing refusals,
permanent errors, malformed protocol and unclassified errors are not retried.
See [request retries](docs/request-retries.md) for telemetry and Retry-After semantics.

### Responses SSE protocol drift

Responses streams ignore unknown informational event types outside the reserved
output, function-call, content, reasoning, lifecycle/terminal and error families.
Only a bounded, validated type identifier is logged through tracing; annotation
payloads never enter diagnostics, history, tools or completion state. Malformed
known events and unknown semantic-family events fail closed without replay, using
`error.code = "model-protocol-unsupported"` (exit 5), not the generic `model` code.
The message names the validated event type when available, never its content, and
retains the accumulated progress count without claiming a partial completion.
The exact prefix, identifier and envelope rules are documented in
[PATCHES.md](PATCHES.md#issue-404-responses-sse-protocol-evolution).

### Preterminal Responses SSE transport loss

A folded Codex HTTP request whose body transfer fails (or cleanly ends) before a
terminal event is reissued at most **three times**, with **250ms, 500ms and 1000ms**
backoff. Each reissue uses the same history, tool schemas, backend and existing
request-identity policy. No partial reply, argument bytes or tool calls enter model
history or execution. The original turn deadline also bounds the backoff.
Malformed SSE frames, protocol/lifecycle contradictions, provider error events
(including quota/auth refusals), and failures after a terminal event still fail fast.
Typed HTTP/connectivity failures use the bounded policy above, sharing the same
per-request cap with stream-loss retries.

Each scheduled stream-loss reissue is persisted before sleeping, independently of `--emit`,
and is visible in `transcript --json` as `turns[].model_retries` (`round`, `retry`,
`delay_ms`, `events`); human look-back output lists the same metadata. `--emit all`
also emits a value-free `model_retry` event. Exhaustion remains a typed model
failure, never partial success. Retry evidence survives a failed turn or process
exit; a fresh process does not resume an interrupted model request.

This adds required retry metadata to the **session store version 4** format.
Earlier store versions are refused; start a fresh session. No old-format reader
or migration path is provided. Invocation retry counts are separately carried in
the stdout envelope; they do not change the session store format.


### Interrupted worker evidence

A worker interrupted during a tool call retains bounded, redacted arguments,
round and start time in `tool-in-flight.json`. `transcript --session TASK_ID --json`
reports SIGINT/SIGTERM as a typed cancellation with the in-flight tool, without
inventing a completed round. See [operator recovery details](docs/interrupted-workers.md)
for locations, limits, signal semantics and preserving evidence before retry.

### Turn telemetry

Agent success and terminal failure envelopes include a strict `telemetry` object
(version 1). See [the telemetry contract](docs/telemetry.md) for clock boundaries,
nullable provider counters, bounded detail, retries, cache accounting and durable
branch observations. `--telemetry-output PATH` additionally publishes private,
create-only JSONL model-call records followed by a turn record. The destination
must be outside the session store; existing files and symlinks are refused.
