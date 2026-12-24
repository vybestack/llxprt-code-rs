# One-way socket threat model

Status: proposal. This document records the user's correction of the
container-inversion design: the channel between `llxprt-code-rs` and
the container must be one-way, and everything the container can see is
an attack point. It also records whether anyone has built this shape.

## The shape, as corrected

```text
provider/LLM <----> llxprt-code-rs (brain: secrets, profiles, session store)
                        |
                        | one-way socket, requests only
                        v
                    (container: hands, tools only)
```

The brain makes tool calls. The container executes them and returns
results. The socket carries requests in one direction. The secrets
stay in `llxprt-code-rs` and are never shared. A compromised or
prompt-injected LLM, acting only through the tools it can reach, sees
only the container and its own traffic into it. It cannot reach the
keys, the profiles, the session store, or the host filesystem.

## What "one-way" must actually mean

A Unix socket is bidirectional by construction. One-way is a property
of the protocol and the enforcement, not of the socket type. The
design must enforce all of the following:

1. **Requests only flow brain to hands.** The hands process accepts
   tool requests and returns results on the same connection, but it
   never initiates a request. If the hands can send arbitrary frames,
   a compromised tool can speak for the brain. Frame types are
   enumerated; unknown types are refused and logged.
2. **Results are data, never instructions.** Tool results cross back
   as bounded, typed payloads. The brain treats them as untrusted
   input, exactly as it treats model output. A result that looks like
   a command, a profile, or a credential is still a result.
3. **The hands cannot initiate network or host access.** The
   container has no network route except an explicit allowlist, no
   host mounts except the worktree, and no Docker socket. The
   hands process runs as a non-root user with dropped capabilities.
   A tool that tries to escape finds a container, not a host.
4. **The hands cannot see the socket's other end.** The socket file
   lives in a bind-mounted directory the container can write to, but
   the brain process is not in the container. The container cannot
   enumerate brain processes, read brain memory, or open brain files.
   The only handle it has is the socket it was given.
5. **Frames are bounded and authenticated by position.** Every frame
   has a length cap enforced before allocation (the same lesson as
   the `Content-Length` cap in the AWS two-process sandbox write-up:
   a hostile peer controls the length header). A flood of frames is a
   denial of service against the brain, so frame rate and total bytes
   are capped per turn, and exceeding them fails the turn rather than
   degrading it.
6. **The brain validates before dispatch.** Tool names, argument
   shapes, and paths are validated on the brain side before a request
   is sent, and the hands re-validate on receipt. A request that
   passes only one side is a bug, not a feature.

## What the container may see

- Its own traffic: the tool requests sent to it, in order.
- The worktree, bind-mounted, as the filesystem the tools operate on.
- Its own process tree, environment (scrubbed), and the container
  runtime's limits.
- Nothing else. No profiles, no session store, no credentials, no
  host paths, no Docker socket, no brain process information.

If a tool needs network (for example `cargo` or `git`), that is a
separate decision with its own allowlist and, if credentials are
involved, its own proxy. It is not part of the one-way socket.

## Has anyone built this?

Yes, in several forms. The placement question is well mapped: an
agent-infra survey names exactly two placements, in-sandbox agent
versus external agent with sandboxed tool execution, and treats the
second as a first-class pattern whose cost is transport and remote-tool
semantics.

- **agent-tool-server** ("split-brain sandboxing") keeps the control
  loop and all credentials on the host and forwards only tool
  execution into a disposable sandbox over one persistent connection.
  The same binary runs in agent mode on the host and `--tool-server`
  mode in the sandbox, so tool behavior is identical on both sides.
  The sandbox is cattle: a crash is rebuilt from the same volume and
  the turn continues.
- **OpenShell / OpenWorker** runs a small tool runner inside a
  container from a pinned image, with tool definitions kept on the
  host and only execution crossing the boundary. No port is opened
  and nothing is forwarded; everything that comes back is treated as
  data.
- **AWS Builder Center** describes a two-process sandbox: a trusted
  server that owns the outbound connection and credentials, and an
  unprivileged executor that runs untrusted code with no network,
  talking over a Unix-domain socket passed as an inherited file
  descriptor. It emphasizes capping the attacker-controlled frame
  length before allocation.
- **Iterion** runs a hidden runner inside the container over NDJSON,
  with tool placement classified exhaustively (`Sandbox`, `Launcher`,
  or `Refused`), and the launcher holding the boundary: it re-checks
  the advertised tool identity and permission policy before dispatch,
  because the runner is the contained process and its stdout is
  writable from inside the container.
- **cMCP confinement** goes furthest: a no-network container with a
  read-only filesystem and a host bridge that accepts only
  `operation` and `arguments` frames, with operator-owned aliases.
  Agent-provided tool names, call IDs, and metadata are not accepted.
  It is honest about its limits: Docker does not protect plaintext
  from the host or from a compromised approved tool.

What nobody found in this survey uses a physically one-way channel
(a data diode). The practical one-way is protocol enforcement on a
normal socket, plus container isolation for everything else. The
data-diode literature (for example the `sgs` file-based supervisor)
confirms that one-way file channels work, but they are built for
servers behind diodes, not for interactive tool execution.

## Consequences for llxprt-code-rs

The brain and hands split from `container-inversion.md` stands, with
these additions:

- The executor boundary is a request/response protocol with enumerated
  frame types, length caps, and per-turn byte and frame budgets.
- The hands binary is a mode of the existing binary, like
  `agent-tool-server` and Iterion's hidden runner, so tool semantics
  stay identical.
- The brain holds the boundary: it validates, dispatches, and refuses
  unclassified tools. The hands never decide what the brain may do.
- Tool results are untrusted data on return, and the session store
  records them as such.

## Open questions

- Does the hands process need a heartbeat, or does a dead connection
  simply fail the turn? (Recommendation: dead connection fails the
  turn and the UI offers a fresh container for the next attempt.)
- Are retries of a failed tool call safe? (Recommendation: only
  idempotent tools retry, following the agent-tool-server rule;
  non-idempotent failures report back and let the model decide.)
- Should the socket live in a bind-mounted directory, or should the
  hands connect over a container runtime exec channel? (The socket
  directory is simpler and keeps the container's only handle as the
  socket itself.)
