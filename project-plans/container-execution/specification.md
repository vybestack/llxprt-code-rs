# Persistent container execution: v1 specification

A developer wants to run a project's build without giving it the host account's files or credentials. The build needs the same dependency cache on the next turn. Keep the environment between invocations and move only tool execution into it. Leave the model conversation and the session journal on the host.

This proposal extends the [headless CLI](../../README.md) at revision `8148cb6a`. The [architecture](architecture.md) describes the trust boundary and failure handling. The [user guide](user-guide.md) shows the proposed interface in use. Requirements below apply to v1; the examples do not establish runtime support in the current binary.

## Turn contract

**T1. Local execution.** Without `--container`, local sessions retain their CLI, tool behavior, output and startup dependencies. Call the shared Rust tools crate directly. There must be no tool IPC, registry lookup, helper process, runtime probe or requirement to install a container runtime. A session already bound to a container refuses a missing selector before dispatch.

**T2. One invocation.** Add only `--container NAME` to agent turns. For a live container turn, one `llxprt-code-rs` process attaches once before the first model request. It owns every model round, including follow-up requests after tool results, final text and terminal persistence. One `llxprt-code-rs-tools` worker serves all admitted calls in that invocation, then exits. The existing container stays running on normal close. A second turn uses a fresh worker. Five calls in a turn require one worker, not five invocations or a limit of five.

**T3. Identity.** Keep [host cwd resolution and session locking](../../src/cli/run.rs). `--cwd` names an existing host directory and defaults to the caller's directory. Preserve its path and directory identity checks. A container session additionally pins the environment name and immutable registry generation at first live reservation. Existing local sessions stay local. Refuse a live change of mode, name or generation, including on a branch. Reusing a deleted name requires a new session. The model sees `/workspace`; file paths resolve under the retained guest directory and the shell starts there. Never translate an absolute host path into a mount.

**T4. Replay.** Resolve session, cwd, selector and [completed replay](../../src/agent.rs) before accessing the runtime. Match the recorded name for replay without looking up the generation in the registry. With the same prompt on the selected completed turn, return the stored result with `replayed: true`, even after removal. No lease, helper, worker, model request or new live event is allowed. A changed prompt for an earlier turn branches and requires live checks. A branch does not restore old files. Read-only transcript and verification commands take no container selector.

**T5. Output.** Preserve the [turn envelope](../../docs/envelope.schema.json) and [transcript contract](../../docs/transcripts.md). On normal success or handled error print exactly one JSON object on stdout. Emit available readable thinking as JSONL on stderr by default. `--emit all` includes assistant text, calls and results. Stream the accepted final assistant text through the existing event path, subject to its viewing cap. Do not promise a token stream or relay helper diagnostics. An abrupt signal exit can leave no envelope. Use `-p`, `--prompt` or all of stdin, never a positional prompt.

```sh
llxprt-code-rs --profile work --session review1 --cwd "$PWD" --container review \
  --emit all -p 'List the files and summarize README.md.'
llxprt-code-rs transcript --session review1 --turn 1 --json
```

Here `work` names a configured HTTPS profile. `review` must already be running with the corresponding grants. [CLI arguments](../../src/cli.rs) and [session tests](../../tests/phase2.rs) define the remaining flags and turn numbering.

## Environment interface

**E1. Registry.** `NAME` matches `^[a-z][a-z0-9-]{0,47}$`. Resolve it only in the account owner's `~/.config/llxprt-env/` registry outside the workspace. Use an owner-only directory (0700) and files (0600). Reject unsafe ownership, writable ancestors controlled by other users, symlinks, workspace overlap and duplicated runtime identities. No project discovery, arbitrary runtime arguments, image selectors, paths or socket addresses in `--container`. `llxprt-env` is the sole registry writer.

**E2. Commands.** `llxprt-env` manages local Docker or Podman Linux containers. The following grammar defines the public surface. Brackets denote optional arguments and ellipses mark repeatable options.

```text
llxprt-env create NAME [--runtime docker|podman] [--layer LAYER]...
    [--mount SRC:DST[:ro|rw]]... [--grant TOOL]... [--env VAR=VALUE]...
    [--network off|on] [--gpu ID]
llxprt-env create NAME --config FILE
llxprt-env start NAME
llxprt-env stop NAME
llxprt-env inspect NAME
llxprt-env usage NAME
llxprt-env clean NAME [--yes]
```

`create` refuses an existing name. It composes a managed image, provisions storage and registers a **stopped** container. `start` checks and starts that generation. `stop` confirms termination and retains storage. Both accept an already satisfied state after verification. `inspect` reports state, generation, runtime and container identity, image digest, worker build, protocol, layers, mounts and modes, grants, variable names, network, GPU and effective limits. `usage` reports private bytes by volume, current CPU, memory and PID use, and identifies external binds without scanning them. Mark unavailable readings as unavailable. Both are read-only during a turn.

`clean` requires a confirmed stopped, idle environment. It previews the container, registry entry and owned volumes to remove. Only `--yes` removes them. Preserve images, bind sources, host sessions and unrelated resources. Keep the record of remaining resources on partial failure. Management commands report to stdout, diagnostics to stderr, and exit 0 on success, 2 for usage and 1 for operational failure. `llxprt-env attach NAME` is a private helper entry point requiring the agent's lease and control channel. It accepts no user command.

**E3. Provisioning inputs.** Use either inline options or an explicit owner-controlled JSON file outside the workspace, never both. The file is read only at creation. Require `version: 1`; all other fields below are optional. `runtime`, `network` and `gpu` take strings. Repeatable flags map to arrays of strings in order, except `--env` which maps variable names to literal strings in an object. Reject unknown fields, duplicate entries, conflicting destinations, invalid values and variable expansion. There is no implicit config file.

```sh
llxprt-env create review --layer rust --mount /srv/demo:/workspace \
  --grant list_directory --grant read_file --env CARGO_BUILD_JOBS=2
```

The equivalent recipe for `llxprt-env create review --config /home/alex/review.json` is:

```json
{
  "version": 1,
  "runtime": "docker",
  "layers": ["rust"],
  "mounts": ["/srv/demo:/workspace"],
  "grants": ["list_directory", "read_file"],
  "env": {"CARGO_BUILD_JOBS": "2"},
  "network": "off"
}
```

The following defaults are design choices. `inspect` must distinguish private storage from a host bind even when their guest paths match.

| Input | Default | Allowed changes at creation |
| --- | --- | --- |
| `runtime` | `docker` | `podman` uses the same checks; no automatic selection |
| `layers` | `[]` over the managed base with shell and worker | Ordered, distinct `rust`, `python`, `node`; Rust is the first reference build |
| `mounts` | `[]`; private writable `/workspace`, `/deps`, `/build` | Explicit directory binds only, read-only (`ro`) unless `rw` is specified |
| `grants` | `[]` | Exact tool names, no wildcard or implied grant |
| `env` | `{}` | `CARGO_BUILD_JOBS` as a positive decimal string or `RUST_BACKTRACE` as `0`, `1` or `full`, with `rust` |
| `network` | `off` | `--network on` enables isolated runtime networking without published ports or host networking |
| `gpu` | Absent | One runtime GPU identifier on Linux, no device path or wildcard |
| Resource limits | 2 CPUs, 4 GiB memory, 256 PIDs, 256 MiB `/tmp` | Fixed in v1; refuse runtimes that cannot enforce or verify them |

**E4. Files.** Require existing absolute source directories, absolute guest destinations and no `:`, traversal, symlink components, overlapping binds or special files that expose host sockets or devices. Allow destinations `/workspace`, `/deps`, `/build` and `/inputs/NAME`. A bind replaces the private volume at that destination. `/deps` and `/build` overrides require explicit `rw`. Extra inputs are outside the file tools' root and available to guest commands. Never bind the registry, agent configuration, session storage or runtime control paths, including through parent directories. Reject unsafe submounts. Do not mount the host cwd by default or copy project files during attach.

An `rw` checkout exposes real files, including `.git`, build scripts and code the user might later run on the host. Even an `ro` checkout can disclose secrets to a tool, the model or a network peer. The lease protects one environment, not a host path shared with another writer. Treat writable caches and artifacts as project data across turns.

**E5. Execution policy.** Use a non-root user, read-only image, no added privileges, all capabilities dropped, private namespaces and bounded temporary scratch. No host sockets, host devices or privileged mode. The only device exception is an explicit, verified GPU allocation. Check effective runtime settings at creation, start and attach. Reject drift, unsupported controls and incompatible image digest, worker build or protocol (v1 requires an exact match). Never repair, pull, create, restart, update or fall back to local execution during attach.

Start guest tools with fixed image paths and an empty host inheritance set. Strip runtime-injected proxies and host variables, including lowercase variants, from builds and execution. Separate the runtime client's local connection settings from the guest environment. Only the listed toolchain variables are configurable. Set `CARGO_HOME=/deps/cargo` and `CARGO_TARGET_DIR=/build/target` for Rust. Layers own their cache paths under `/deps` and outputs under `/build` where supported. Keep the toolchains in the image. Install packages and run project commands only inside the build container or guest. Never invoke host package managers or project hooks. The host may obtain managed image artifacts separately from guest networking. Network-off builds and commands report missing dependencies instead of downloading, enabling network access or using a host cache. No dependency snapshot or lockfile is required by the sandbox.

## Admission, transport and termination

**A1. Authority.** Compute the intersection of host policy and environment grants for both advertisement and dispatch. The [six tool names](../../src/tools.rs) are `list_directory`, `read_file`, `search_file_content`, `write_file`, `replace` and `run_shell_command`. Shell also requires `--allow-shell`. A grant cannot make `ro` writable. Shell can use any accessible guest file regardless of file tool grants. Keep [one-command missions](../../docs/one-command-missions.md) subject to both gates.

**A2. Accounting.** The host validates model calls and IDs, reserves the permitted prefix, journals starts before dispatch, and preserves [sequential batch scheduling](../../src/agent/tool_round.rs). It owns deadlines, shell authorization, limits, refusals, notices, redaction, output admission and completion records. Count the admitted live projection toward aggregate output. Send only the operation, arguments and derived per-call bounds needed by the shared implementation. The worker has no call-count cap, host settings file, session access or independent turn budget. Even `--max-tool-calls -1` leaves the other host limits intact.

**A3. Channel.** Use one trusted helper and one private, non-TTY runtime `exec -i` per live turn. No resident agent service, listening port, shared control socket or runtime SDK in the agent. Use bounded versioned frames and host-generated correlation IDs. Allow multiple outstanding IDs in the protocol without adding a tool mutex or changing scheduling. Accept only expected replies. Guest bytes cannot select host operations, credentials, paths, grants, usage charges, journal transitions or retry decisions. Reject malformed, oversized, unsolicited, duplicate, stale and mismatched responses before publication.

**A4. Lease.** Take an exclusive nonblocking host lease per environment before attach. Hold it through model waits, worker teardown and turn close, including failure persistence. Reject another live invocation or mutation immediately. Independent environments can run together. Record a durable active marker before execution can start. After an unclean exit, quarantine the generation even if the OS releases the lease.

**A5. Interruption.** On cancellation, timeout or lost transport, stop admission, cancel active work and reap the worker and descendants. If termination is uncertain, forbid reuse and deletion until `stop` verifies that the entire generation has stopped. An acknowledgement, closed pipe, released lock or dead runtime client alone is insufficient. Never retry an attach or tool automatically. Keep completed results and unmatched starts. Report effects as unknown, including for a queued call that may never have run. Preserve the [existing interruption evidence](../../docs/interrupted-workers.md). Runtime failure does not undo edits or external effects.

Handled agent failures use the existing `error.code` and `error.message` fields. Do not append runtime output or new envelope fields.

| Condition | Code | Exit |
| --- | --- | --- |
| Malformed or misplaced selector | `usage` | 2 |
| Missing, unsafe, stopped, incompatible or unreachable environment before dispatch | `container-attach` | 3 |
| Environment lease occupied | `container-busy` | 3 |
| Prior execution unconfirmed | `container-quarantined` | 3 |
| Session selector or generation changed | `container-mismatch` | 4 |
| Lost or invalid live channel, unconfirmed close | `container-interrupted` | 6 |

Keep existing model, session, deadline and ordinary tool failures in their current classes. A shell nonzero exit is a failed tool result in the normal loop. Distinguish a failed operation from loss of evidence about its completion.

## Acceptance matrix

Define these tests before changing dispatch. Run the scripted cases without a runtime first. Use separate opt-in runtime suites for each supported Docker and Podman configuration. Passing a fake transport test alone cannot establish containment.

| Case | Setup or fault | Required observation |
| --- | --- | --- |
| T1 local | Remove helper and runtime from the test path; run [CLI contracts](../../tests/cli_contract.rs) and tool tests | Same envelopes, effects and events; zero tool frames, helper launches or registry reads |
| T2, T5 five calls | Script round 1: list `.`, read `note`, search `red`; round 2: replace `red` with `blue` in `note`, run `cat note`; round 3: stream final `blue` | Start with `note` containing `red`; three model requests, five paired IDs, one attach, one worker, one terminal JSON with `tool_calls: 5`; final `assistant_text` on `--emit all` |
| A1 parity | Run the same fixtures locally and via worker, adding `write_file`, bad paths, conflicts, timeouts and bounded UTF-8 | Compare tool schemas, results, edits, call order, live and persisted projections after normalizing paths and timing |
| T3, T4 identity | Stop or remove after success; replay, branch, change cwd, omit selector, recreate name | Matching replay needs no runtime; live drift rejected; allowed branch sees current files |
| E1, E2 lifecycle | Unsafe registry, duplicate alias, stopped target, stale digest, wrong build, bad protocol, busy clean | Fail before model or tool; no implicit mutation or fallback; preview and confirmed cleanup preserve binds |
| E3, E4 storage | Exercise defaults, repeated mounts, conflicting roots, socket input and writable caches across restart | No ambient checkout; `ro` write fails; `rw` changes persist; unsafe mounts refused; usage attributes private bytes |
| E5 isolation | Seed host credentials and proxies, remove a CPU limit, request unsupported GPU, build with missing offline dependency | No inherited values; reject missing controls; offline error with no host install; verify explicit online and supported GPU cases separately |
| A1, A2 gates | Empty grants, each shell gate alone, both gates, one-command mission, budget 4 then unlimited, tiny aggregate cap | No unauthorized dispatch; refused suffix and forced summary match local policy; sixth allowed call succeeds without a worker count limit |
| A3 framing | Split frames, interleave two synthetic IDs, send duplicate, stale, oversized or operation-shaped replies | Bounded memory, correct pairing, no host action, no publication of invalid bytes; invalid channel closes |
| A4 contention | Race two sessions; pause during final model reply and terminal append | Same environment refuses immediately through close; independent environment proceeds |
| A5 recovery | Cancel, disconnect or kill either side during write and detached child execution | No repeat dispatch; preserve [interrupted starts](../../tests/tool_interruption.rs); refuse reuse until runtime confirms termination |
| T1, T2 cost | Compare direct baseline, extracted local path and warm container with the [measurement plan](architecture.md#measuring-the-cost) | Report sample counts, median and p95 by phase, peak memory and launch counts; separate cold provisioning from turn overhead |

## Scope

The selector covers agent tools only. [Harness subprocesses](../../src/harness.rs) and [grading commands](../../src/grade.rs) still run on the host and must not be used to validate untrusted output there. No interactive UI is required. Defer remote machines, Apple GPU and platform graphics, proxy support, GitHub integration and WASM. Hubnot remains a separate project.
