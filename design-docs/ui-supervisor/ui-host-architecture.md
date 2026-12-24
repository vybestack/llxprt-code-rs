# UI and host architecture (container-free)

Status: proposal. This document reframes the host around what the UI
owns, with containers deferred to another effort. See
`container-deferral.md`.

## The host

The host is a small composer, scheduler, and renderer. It owns:

1. **Composition**: load plugins, collect contributions into typed
   registries, and validate the whole workbench before starting
   anything.
2. **Domain state**: conceptual projects, repositories, worktrees,
   sessions, pools, and queues, mutated only through actions.
3. **Scheduling**: per-session serialization, pool caps, and queue
   order, informed by read-only system observation.
4. **Rendering**: the component tree, layout, and the theme accessor.
5. **The worker boundary**: launching `llxprt-code-rs` invocations,
   reading envelopes and `--emit` streams, and reading transcripts.

## The worker launcher seam

The UI never spawns a process directly. It calls a launcher trait:

- `launch(spec) -> WorkerHandle`: start one invocation for a session,
  turn, branch, profile, and worktree.
- `cancel(handle)`: kill the worker's process group and record the
  interruption.
- `status(handle)`: whether the handle is still running.

V1 ships one launcher: host subprocess, Unix only. The trait is the
only place that knows how a worker starts. A future container-backed
launcher, owned by the other effort, replaces this one without
touching scheduling, queues, chat, or scrollback. The UI does not
know whether the worker it launched is a host process or a container
process, and it does not need to.

## Worker protocol

The UI consumes two channels and treats them as distinct:

- Stdout carries exactly one JSON object: an `Envelope` discriminated
  by `status`, with success fields (session id, turn, attempt,
  branch, replayed, summary, tool call count, budget state, prompt
  digest, output caps, optional telemetry) or an error shape with a
  stable machine `code` and optional retry, stage, session status,
  and terminal outcome fields. Exit codes 2 through 7 agree with the
  failure family.
- Stderr carries the live stream: one JSON object per line with a
  `type` field, `thinking`, `assistant_text`, `tool_call`,
  `tool_result`, and `model_retry`. Thinking is emitted by default.
  Events carry `turn` and `round`; tool events carry `id` and
  `name`.

A worker killed by signal prints no envelope. The only record is the
session's interruption evidence, surfaced by the transcript read. A
reserved but never completed turn is recoverable state, not a lost
turn. The launcher reports cancellation distinctly from failure so
the UI can show the right state.

## State ownership

- The UI owns the turn queue and pool assignment. The worker owns
  session state through the format 13 store. The UI never writes
  session files.
- Transcripts are read through the library's public read APIs
  (`SessionStore::read_transcript_at`,
  `read_journal_transcript_at`) or, for the windowed chat read, a new
  library windowed round API (see `transcript-scrollback.md`).
- Profile inspection uses `Profile::load_file` and
  `cli::print_config`. The UI does not parse profiles itself.
- The UI has no agent loop, no provider framework, no tool system,
  and no session storage. If a behavior is not in this list, it is
  not in the host.

## Plugins in scope for the UI

- **Theme**: palette data and a display name.
- **Panel**: a component function from domain state and theme to a
  render tree.
- **Action**: a typed command with a confirmation policy.
- **Issue source**: list, get, create, update, and prompt-for-issue,
  with GitHub and hubnot as plugins, never builtins.
- **Resource provider**: discovers projects, repositories, or
  worktrees. Directory scanning lives here, not in the host.

Container backends are deferred. There is no container plugin in
this design until the other effort defines its launcher.

## Screens

Projects, repositories, worktrees, sessions, workers and pools,
chat, and resources. The dashboard is a composition of these, not a
separate mode. Chat is a pane beside the project and worktree lists
by default, full screen when focused.
