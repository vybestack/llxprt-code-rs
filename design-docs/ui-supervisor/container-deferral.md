# Container deferral

Status: decision recorded 2026-12-21. Container work is being done by
another effort. This UI design must not depend on container decisions.

## What is deferred

- The brain and hands split, the one-way socket, and the hands binary
  in `llxprt-code-rs`. The threat model in `oneway-threat-model.md`
  and the survey in `container-research.md` remain as background
  material for whoever owns that work. They are not UI requirements.
- Container backends (Docker, Podman, Hyper-V) as plugins. No
  container backend plugin is in the first slice or the prototype.
- Container resource limits, image ownership, and network policy for
  the hands. The UI's pool model keeps concurrency and budget caps,
  but container-specific limits are out of scope here.
- The host-executor fallback question. The UI does not decide whether
  a host executor mounts profiles. It only spawns whatever worker
  entry point the other effort provides.

## What the UI still does

- Spawns `llxprt-code-rs` invocations as workers, on the host, and
  manages them through the worker protocol: one JSON envelope on
  stdout, `--emit` JSONL on stderr, exit codes 2 through 7, and
  transcript reads for history.
- Owns projects, repositories, worktrees, sessions, pools, queues,
  chat, scrollback, themes, and plugins.
- Keeps a worker launcher abstraction so a future container-backed
  launcher can replace the host launcher without changing the
  scheduling, queue, or chat code. The abstraction is a seam, not a
  container design.

## What does not change

The one-way socket idea does not disappear from the record; it
belongs to the other effort. The UI must not grow a container mode
that contradicts it. If the other effort lands a hands mode, the UI
adopts it through the launcher seam. If it lands something else, the
UI adopts that instead.

## Open questions for the other effort, not for this UI

- Whether the hands mode is a flag on the existing binary or a
  separate binary.
- Whether the socket is a bind-mounted directory or a runtime exec
  channel.
- Whether the brain stays on the host for Windows or moves into a
  container there.
