# Persistent container execution: architecture

Move the call to the tool implementation across the container boundary. Keep the code that decides whether to call it, and what to do with its result, in `llxprt-code-rs`. The host already has the model conversation, session lock and remaining output budget. A second agent inside the container would need copies of all three.

This design targets the [v1 specification](specification.md) against revision `8148cb6a`. The [user guide](user-guide.md) covers provisioning and recovery. The runtime checks and costs below are acceptance criteria, not measurements of an existing implementation.

## Two execution paths

The only agent option is `--container NAME`. Select the executor once per live turn. A local invocation has no dependency on the presence of Docker, Podman or `llxprt-env`.

```text
Host: llxprt-code-rs (one process per turn)
  profile + credentials <--> model provider
  session lock + journal <--> turn loop --> stdout: one terminal JSON object
                                  |     --> stderr: selected JSONL events
                         validate and admit
                                  |
       local                      |               --container NAME
  +-------------------------------+-------------------------------+
  |                                                               |
  v                                                               v
  shared Rust tools crate                            private framed pipes
  host WorkspaceCap                                               |
  direct call, no tool IPC                           llxprt-env attach NAME
                                                      |           |
                               owner registry + lease |           | exec -i
                               local runtime client <-+           | no TTY
  ================================================================|====
  Existing Linux container                                        v
  init/reaper                                         llxprt-code-rs-tools
                                                                  |
                                                       shared Rust tools crate
                                                       guest WorkspaceCap
                                                     /workspace /deps /build
```

Trust the installed agent, helper, selected local runtime and owner-controlled registry. Treat the project, every guest process and everything a worker returns as untrusted. A configured mount or network grant can expose data even if transport validation works. The design does not protect against a hostile host account, runtime administrator or compromised kernel. A container lease cannot lock a checkout against another environment.

### Extract the execution code

At [dispatch_recorded](../../src/agent/in_flight.rs), `known_tool` currently gates a call to `execute_tool_with_limit`. Keep that gate on the host and replace the call with a choice between a direct function call and a request on an attached channel. Preserve the error path for unknown names. Split infrastructure failure from a tool reporting `ok: false`.

The proposed Rust boundary has these contracts. Names describe ownership, not new CLI flags.

| Interface | Obligation |
| --- | --- |
| `Executor::execute(&self, call: AdmittedCall<'_>) -> Result<ToolOutcome, ExecutionLost>` | Only the host can construct an admitted call. A returned failure outcome is still a result. Loss of execution evidence ends dispatch. |
| `AdmittedCall` | Borrow a registered tool name and validated argument object. Include the derived result byte allowance, optional shell byte allowance and timeout, and read-window hint where needed. |
| `ToolOutcome` | Return a success bit and bounded UTF-8 text. The host associates these with its own pending call. |
| `Attachment::cancel(&self, id: RequestId)` | Signal an outstanding operation independently of the result reader. No automatic resend. |
| `Attachment::close(self) -> Result<Terminated, Unconfirmed>` | Require trusted runtime evidence for the worker and its descendants. Keep the host lease outside this object through terminal publication. |

Extract [the catalogue, schemas and implementations](../../src/tools.rs) into one Rust library shared by the host and worker. Include `WorkspaceCap`, descriptor-relative reads, search bounds, advisory write locking, replacement conflict checks and the [shell runner](../../src/tools/shell.rs). The six entries are `list_directory`, `read_file`, `search_file_content`, `write_file`, `replace` and `run_shell_command`. Keep the [existing process runner](../../src/process.rs) usable by local callers without importing the harness into the worker. Supply the guest shell's environment explicitly rather than changing local inheritance.

The library takes execution arguments, a retained root and per-call bounds. It has no profile loader, model backend, registry client or session writer. Both binaries link it. Keep the local path free of encoding, pipes and runtime probes. Only the helper knows Docker and Podman command syntax. A runtime SDK in the agent would tie every local installation to runtime changes. A resident worker would retain state across prompts and need a listener and a separate lifecycle. A fresh worker costs one runtime exec per invocation while keeping dependencies on disk.

### Resolve replay before attach

[CLI setup](../../src/cli/run.rs) opens the session against a host cwd. [CodingAgent::run](../../src/agent.rs) verifies the workspace identity and handles replay before live work. Keep the host directory descriptor for those checks even in container mode. Do not hand it to the container executor. Construct the [system prompt and tool configuration](../../src/agent/config.rs) with guest cwd `/workspace` and effective grants on the live path. Do not tell the model to install into host paths. File tools operate relative to the guest descriptor, and the shell starts from that same descriptor. Shell access extends beyond the file tools' root within the guest.

Add a session binding of `Local` or `Container { name, generation }` to host reservation metadata. Preserve it across branch selection, rollover and recovery. Check the selector first under the session lock. A matching completed turn returns from the journal without reading the registry, acquiring a lease or constructing a worker. For live work, look up the generation under the environment lease before committing a new binding. A changed name, omitted container selector or replaced generation cannot redirect a live session. Prevent an attach failure from silently creating a local binding.

A durable binding is a storage decision. Cover it in [the format guard](../../tests/session_format_guard.rs) and [session version tests](../../tests/session_state_versions.rs). Require a reviewed compatible representation for existing local records, interpreted as `Local` when the binding is absent. If the codec cannot support that, resolve versioning and compatibility before enabling the feature. Do not infer a binding from prompt text or change the [stdout schema](../../docs/envelope.schema.json).

## One turn with five calls

Use a scripted provider to make the timing and ordering observable. Start with a writable `note` containing `red`. Grant all six tools and pass `--allow-shell`. The host schedules the [current sequential batches](../../src/agent/tool_round.rs). Each arrow labelled with a batch below represents separate requests in order.

```text
Caller       Host + journal          Provider       Helper            Worker
  | prompt        |                     |              |                 |
  |-------------->| reserve live turn   |              |                 |
  |               | take lease, attach ---------------->| check, exec -i  |
  |               |<------------ ready after hello --------------------->|
  |               | request 1 --------->|              |                 |
  |               |<-- list, read, search              |                 |
  |               | sync starts 1..3    |              |                 |
  |               | call, admit result, persist x3 <------------------->|
  |               | request 2 + results>|              |                 |
  |               |<-- replace, shell   |              |                 |
  |               | sync starts 4..5    |              |                 |
  |               | call, admit result, persist x2 <------------------->|
  |               | request 3 + results>|              |                 |
  |               |<-- streamed final: blue            |                 |
  |<-- JSONL text |                     |              |                 |
  |               | close ---------------------------->| reap and verify |
  |               |<------------------------ terminated|                 |
  |               | finalize journal, publish envelope, release lease    |
  |<-- stdout JSON|                     |              |                 |
```

Round one lists `.`, reads `note` and searches for `red`. Round two replaces `red` with `blue` and runs `cat note`. Round three streams the final answer to the host. The host assembles and validates the provider reply, then [emits accepted text](../../src/agent/emission.rs) on stderr with `--emit all`. The terminal envelope reports `tool_calls: 5`. No provider bytes cross the worker channel. In particular, the worker never receives the whole conversation.

Host policy intersects the environment grants at schema construction and again before dispatch. Empty grants mean no tools. `run_shell_command` requires its grant and `--allow-shell`, including [one-command missions](../../src/agent/one_command.rs). Such missions preserve the existing single-dispatch path without the ordinary follow-up round. A shell grant permits guest commands to access any data available to their user, even when `read_file` is absent.

The host validates the model batch, handles the over-budget suffix and syncs admitted starts before execution. [execute_one_call](../../src/agent.rs) computes remaining output and reserves notice bytes. Supply only derived per-call values to the executor, never a copy of settings or a counter. Keep the host deadline active across model waits and worker I/O. A sixth call with room in the host budget is ordinary work. The worker has no count limit.

On return, verify ID, type, status, encoding and length before trusting the shape of a result. Use host-measured sizes and elapsed time. Scrub configured secrets, enforce the host byte limits and UTF-8 boundaries, append any budget notice and compact the result. Charge the live projection, persist the durable projection and pair the model return with the original provider ID. Never accept worker-supplied journal entries, file handles, retry hints, budget updates or tool requests. No raw result goes straight to a log, transcript or provider.

## Registry and runtime boundary

The helper resolves an account-relative `~/.config/llxprt-env/` independent of the project and profile search path. Validate the name against `^[a-z][a-z0-9-]{0,47}$`. Open owner-only directories and files without following links. Resolve the installed helper and runtime client by trusted absolute paths, never from a project-supplied search path. Use argument vectors, not host shell strings. The agent reads only the validated binding and grant metadata it needs. `llxprt-env` alone publishes registry changes.

A record identifies a fresh generation, immutable runtime container ID, local runtime endpoint, resolved image digest, worker build and protocol. It records mounts with source identities, owned volume IDs, effective resource limits, grants, toolchain variables and network and GPU selections. Disallow aliases for a runtime identity. A runtime name or label alone cannot select a container. Verify the record against runtime inspection under lease, including mount source identity and actual restrictions. Recheck at start and attach. Refuse incompatible or unverifiable state rather than updating it in place.

### Provisioning and storage

`llxprt-env create NAME` composes a managed base with a non-root init that reaps children and a fixed worker executable. It creates the container stopped. `start NAME` starts it and verifies the resulting state. `inspect NAME` reports configuration and observed identity without variable values. `usage NAME` separates owned volume bytes from external mounts and reports CPU, memory and PID use. `stop NAME` verifies the stopped state. `clean NAME` previews removal on a stopped generation; `clean NAME --yes` removes only that container, its owned volumes and registry entry. Keep shared images. Track partial removal until the remaining resources are accounted for.

Both forms below describe the same creation request. `--config FILE` replaces the inline options and accepts only owner-controlled JSON outside the workspace. The [provisioning contract](specification.md#environment-interface) defines the complete field set.

```sh
llxprt-env create review --layer rust --mount /srv/demo:/workspace \
  --grant list_directory --grant read_file --env CARGO_BUILD_JOBS=2
```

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

Default to `--runtime docker`; `--runtime podman` selects the other local adapter. There are no implicit layers, grants, host variables or binds. Compose ordered `--layer rust`, `--layer python` and `--layer node` from managed recipes. Reject duplicates and conflicting paths. Build language layers inside isolated build containers without a project build context or host hooks. Select managed artifacts outside the guest; respect network policy during package installation. Record resolved image and worker identities for compatibility without requiring a locked dependency snapshot.

Use private writable volumes for `/workspace`, `/deps` and `/build`. The Rust reference layer places Cargo data under `CARGO_HOME=/deps/cargo` and outputs under `CARGO_TARGET_DIR=/build/target`. Keep compilers in the read-only image. Namespace other language caches by layer. `--env VAR=VALUE` admits only positive decimal `CARGO_BUILD_JOBS` and `RUST_BACKTRACE` values `0`, `1` or `full` with Rust. Image paths and writable scratch are fixed by the selected recipes. Missing dependencies offline produce an error. Do not run project commands, install dependencies or inspect project scripts on the host.

Repeat `--mount SRC:DST[:ro|rw]` for existing absolute directories. Replace a private volume at its root or add `/inputs/NAME`. Default to `ro`; overrides for `/deps` and `/build` require `rw`. Retain checked directory identities, reject traversal, links, overlaps, protected trees and unsafe nested mounts. Require runtime support for enforcing the selected mode across the exposed tree. Do not expose host control sockets or devices through binds. A preflight directory scan cannot prevent a writer from adding a socket later. Use dedicated sources under trusted control and reject configurations where the runtime cannot keep host control paths isolated. Writable `.git`, source, dependency and build trees can affect later host execution. Even read-only data can travel in model requests.

### Runtime checks

Start from a cleared runtime client environment with only trusted local connection and client paths. Disable client defaults that inject host proxy settings, credentials, mounts or environment entries. Reject remote contexts. Reconstruct the guest environment from the managed image and validated recipe; never forward the client environment. Include mixed-case proxy variables in negative tests. The existing host model connection is independent of guest networking.

Require a read-only image, non-root identity, dropped capabilities, no privilege gain, private namespaces and no host sockets or devices. Apply and verify 2 CPUs, 4 GiB memory, 256 PIDs and a 256 MiB `/tmp` tmpfs. Check actual enforcement, including the backing runtime's resource controls, rather than trusting accepted CLI options. Restrict other temporary writes to bounded scratch. These limits do not bound persistent disk usage.

`--network off` is the default. `--network on` permits guest network access at provisioning without host networking or published ports. An explicit `--gpu ID` maps one supported Linux GPU through the runtime's device interface. Reject wildcards, arbitrary device paths and requests requiring privileged mode or unrelated devices. Verify the effective mapping. Device access expands the trusted driver surface. No Apple GPU or platform graphics path is implied.

## Attach and framing

`llxprt-env attach NAME` is a private mode of the installed helper. It accepts a verified lease descriptor and private control pipe from the host. It checks an existing running generation, launches the local runtime client once and owns its lifecycle. The runtime argument shape is `exec -i CONTAINER_ID /usr/local/bin/llxprt-code-rs-tools` with fixed guest identity and cwd. No TTY, public socket, port forwarding or agent daemon. The container's init only keeps the environment running and reaps orphans.

Keep helper lifecycle control separate from the untrusted worker data pipes. Only the helper can report runtime inspection and termination on the control pipe. Close all unrelated descriptors before exec, including session, lease and host stdio descriptors in the runtime child. Neither worker nor tool inherits the control pipe. Capture tool stdout and stderr inside the worker. Drain runtime diagnostics separately with a bounded buffer and return fixed, scrubbed failure classes. Never merge those streams into public output.

The v1 wire format prefixes each UTF-8 JSON object with a four-byte unsigned length in network byte order. Reject lengths outside 1 to 65,536 bytes before allocating. The length excludes the prefix. Require exactly one object with known fields, `v: 1`, a kind and a host-issued unsigned 64-bit `id`. Reserve zero for the handshake and close, distinguished by phase. Allocate increasing positive IDs per attachment, separate from provider IDs. Close before wraparound.

| Host request | Allowed reply | Bounds and meaning |
| --- | --- | --- |
| `hello` | `ready` | Match protocol and expected worker build against trusted image metadata. Mismatch aborts before model dispatch. |
| `call`, `args`, `end` | `result`, `data`, `end` | Header identifies operation and derived bounds. Number UTF-8 chunks from zero per direction and ID. Reassemble one argument object or result text only within the host-authorized byte allowance. |
| `cancel` | `cancelled` or racing terminal result | Only for an open ID. Stop accepting results for publication once cancellation wins. The reply cannot prove termination. |
| `close` | `closed` | Only after all IDs retire. Require EOF, worker exit and runtime confirmation separately. |

Bound total argument bytes by the existing admitted argument length and result bytes by the derived call allowance. Reject empty data chunks, gaps, overflow, extra fields, unknown kinds and truncated frames. Use bounded queues and backpressure. Maintain one pending entry per host-dispatched call. Interleave complete frames by ID; a writer protects frame boundaries only. Do not hold a lock over a round trip. A reader can observe cancellation while work runs. Current scheduling allows one call in flight, but neither the framing nor worker introduces a new serialization rule. Test two outstanding IDs with a synthetic driver. Preserve existing per-workspace write locks.

## Lease and interruption

Use one stable host lock file per environment outside the guest. Order locks as session then environment. The host takes a nonblocking exclusive lease and shares its open lock description only with the trusted helper. Mutating management commands use the same lease and never take a session lock. Keep the lock inode stable across deletion and recreation. `inspect` and `usage` read published state without taking a mutation lease.

```text
create -> stopped --start--> running, idle --lease--> attaching
              ^                    ^                     |
              |                    |                active marker synced
              |                    |                     v
              |                    +-- verified close -- live turn
              |                                          |
              +-- stop confirms termination <-- quarantine
              |                               ^          |
              +-- clean --yes -> removed      +-- loss of evidence
```

Before issuing runtime exec the helper syncs an active marker with generation and invocation identity. If the host dies, the helper sees control EOF, stops work and retains the lease through cleanup. If both die the durable marker outlives the lock. Treat a marker without a live owner as quarantine. A busy lock returns `container-busy` without waiting. A stale marker returns `container-quarantined`. A stopped or incompatible target returns `container-attach` without creation, start, local fallback or automatic retry.

On normal close the worker waits for children and exits. Require runtime evidence that only the expected init remains and no exec is pending, tied to the same generation. The helper clears the marker after verification. The host still owns the lease during journal finalization and terminal output. An error before exec can release the lease when no execution was issued. If it is unclear whether exec started, retain the marker.

On cancellation stop dispatch, signal active IDs, terminate shell process groups and reap children. A detached descendant can outlive a group, as the [local shell notes](../../README.md#shell-risk) explain. Check the runtime's process inventory for the generation independently of worker replies. A normal shell timeout is a failed result only when its processes are gone. Bound shutdown waits; if cancellation stalls, the client disappears, or the inventory is inconclusive, fail the turn and quarantine. A dropped pipe or a successful client exit does not establish that a command stopped.

`llxprt-env stop NAME` under an available lease must stop the whole generation and confirm no running or pending execution before clearing quarantine. If the runtime cannot establish that fact, leave the environment blocked. Never infer safety from elapsed time. Record successful pairs already admitted; unmatched starts remain evidence of unknown effects. Do not manufacture a result, rerun a tool or reconnect and resend. Separate [provider request retry policy](../../docs/request-retries.md) cannot authorize a second dispatch.

## Tests before integration

First pin the direct path with [multi-call and replay tests](../../tests/phase2.rs), [event assertions](../../tests/transcript_cli.rs) and [shell cancellation tests](../../src/tools/tests/cancellation.rs). Extract the tools crate with only the direct executor enabled. Then exercise the shared library through both paths against identical temporary trees. Compare schemas, errors, hashes, atomic publication, output caps, shell exit behavior and admitted messages. Include a sixth call for `write_file` outside the five-call fixture.

Before connecting a runtime, use a fake helper to force malformed frames, cancellation races, stale generations and death at each marker transition. Property-test frame chunking and ID pairing. Check that session storage and stdout never receive raw diagnostics. Run [the acceptance matrix](specification.md#acceptance-matrix) against each runtime separately, including detached descendants, unsupported controls, network policy and restart persistence. Treat inability to observe process termination or enforce isolation as an unsupported runtime configuration.

### Measuring the cost

Use the same release build settings, host, filesystem, project seed and scripted provider for the current direct baseline, extracted direct path and each warm runtime. Alternate modes, reset inputs between samples and record 30 completed samples per mode after one warm-up. Report failures separately. Measure a no-tool turn and the five-call fixture. Record cold image preparation and start separately so they do not enter the warm-turn numbers.

Report median and p95 wall time for setup, lease plus inspection, exec plus handshake, each dispatch, provider waits, teardown and full turn. Record bytes framed, helper and worker launches, host peak RSS and guest peak memory. Subtract paired direct timings to isolate warm attach and per-call overhead. Investigate any new local subprocess or tool frame as a contract failure. Publish the runtime versions, hardware and raw samples before setting latency targets.

[Harness](../../src/harness.rs) and [grade](../../src/grade.rs) subprocesses stay outside this boundary. Do not use host grading to run untrusted guest artifacts. Remote execution, proxy integration, GitHub and WASM are deferred. Hubnot is a separate project.
