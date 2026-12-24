# UI supervisor for llxprt-code-rs: design proposal

Status: proposal. No user decisions recorded yet. This document is a working
draft to structure the discussion, not an approved design.

## Purpose

A fast, lightweight terminal UI that manages `llxprt-code-rs` workers across
projects, worktrees, profiles, and containers, without reimplementing the
agent loop, provider framework, or session store. It should overlap with
Jefe's multi-agent dashboard role for the Rust worker, and be clean enough
that it does not grow into another `app_shell.rs`.

## Grounding facts

- `llxprt-code-rs` is process-per-request. One invocation takes `--session`,
  optional `--turn` and `--branch`, `--profile` or `--profile-load`, and
  `--cwd`, then emits one JSON envelope on stdout. Live progress goes to
  stderr as JSONL through `--emit`. Finished work is read back with the
  read-only `transcript` subcommand.
- Sessions are a format 13 store under
  `LLXPRT_CONFIG_HOME/code-rs-sessions/<session-id>`. Format 12 and older are
  refused without migration.
- The crate exports a library (`llxprt_code_rs`) with public `session`,
  `transcript`, `profile`, `config`, `cli`, and `envelope` modules. Public
  read-only entry points include `SessionStore::read_transcript_at`,
  `SessionStore::read_journal_transcript_at`, `Profile::load_file`,
  `config::std_profile_dir`, and `cli::print_config`. There is no public
  session-enumeration API, and profile resolution by name is `pub(crate)`.
- The worker is Unix-only (`compile_error!` in `process.rs`), built on
  `openat`, `setsid`, and process groups. The process runner serializes
  command supervision around a single active process group.
- There is no container support and no worktree API in `llxprt-code-rs`.
  Worktree creation today is agent shell work guarded by prompt guidance in
  `docs/worktree-creation-safety.md`.
- Jefe (`vybestack/llxprt-jefe`) is an iocraft 0.5 control plane over tmux
  sessions running the TypeScript agents, with GitHub, providers, and a
  large `app_shell.rs`. It is evidence of what not to repeat.

## Requirements

1. Fast. The UI never waits on a model call. Workers are subprocesses. The
   UI watches `--emit` JSONL and reads transcripts. Rendering stays off the
   turn path.
2. Lightweight. No agent loop, provider framework, or tool system in the
   UI. It supervises, queues, displays, and recovers.
3. Clean architecture. Three separated layers: domain state (projects,
   worktrees, profiles, sessions, workers); a runtime layer (spawn, poll,
   cancel, container lifecycle); and a view layer rendering pure state.
4. Compose, do not reimplement. Use the `llxprt-code-rs` library for
   read-only inspection and spawn the binary for turns, rather than parsing
   session files or profiles in the UI.
5. Multi-project, multi-worker. Many sessions at once, per-session
   serialization (the session store reserves turns), and a global
   concurrency cap.
6. Profiles and worktrees are first-class UI entities. Worktree creation
   is owned by the UI with the identity checks the current docs demand,
   instead of delegated to the agent shell.
7. Containers. The UI owns container lifecycle for workers that run in
   containers.
8. Cross-platform UI on Linux, Windows, and macOS. The worker platform
   story is a separate constraint (see open questions).

## Non-goals (proposed, pending confirmation)

- No interactive agent loop in the UI. No provider switching at runtime.
- No subagents, MCP, or skills in the UI. Those do not exist in
  `llxprt-code-rs`.
- No GitHub issue or PR integration in the first version.
- No reimplementation of session storage, profile parsing, or settings
  resolution.
- No Windows worker port in the first version.

## Architecture options

### Composition model

| Option | Shape | Fit |
|---|---|---|
| A. Spawn only | UI shells out for everything, including `transcript` and `--print-config` | Simplest. Loses type safety on reads and re-parses JSON the library already owns. |
| B. Hybrid (recommended) | Link the library for read-only queries; spawn the binary for turns | Keeps reads typed and current, keeps turns isolated as subprocesses. Needs a small public enumeration API added to the library. |
| C. In-process turns | UI calls `cli::run` / `run_profiled` in-process | Fights the single active process group design and makes the UI a second agent runtime. Rejected unless evidence changes. |

### Worker execution

| Option | Shape | Fit |
|---|---|---|
| Host subprocess | UI spawns `llxprt-code-rs` on the host with `--cwd` bound to a worktree | First slice. Unix hosts only. |
| Container subprocess | UI spawns the worker inside a container with the worktree and session store bind-mounted | Only path to Windows workers. Needs image ownership, secret injection, and session-store mount decisions. |
| Remote worker | UI drives a worker on another host | Out of scope unless requested. |

### Framework

| Option | Shape | Trade-off |
|---|---|---|
| Ratatui + thin custom terminal layer | Mature widget and layout system; custom layer for inline scrollback if needed | More code than a managed framework, but no vendored fork. Codex shows the custom layer cost when scrollback matters. |
| Iocraft (vendored 0.5) | Declarative hooks, familiar from Jefe | Vendored fork liability; fullscreen-only history in Jefe. Reusing it repeats the fork problem. |
| Raw Crossterm + owned render loop | Full control, smallest dependency surface | Most code, and the render loop becomes the thing to keep clean. |

The screen model decides this more than taste does. Inline transcript that

## Worker protocol the UI consumes

Spawned turns produce two channels, and the UI must treat them as distinct.

Stdout carries exactly one JSON object: an `Envelope` discriminated by
`status`. The success shape (`OkEnvelope`) reports `session_id`,
`session_dir`, `turn`, `attempt`, `branch_id`, `branch`, `replayed`,
`summary`, `tool_calls`, `declared_tool_calls`, `budget_exhausted`,
`prompt_digest`, `output_caps`, and optional versioned `telemetry`. The
error shape (`ErrorEnvelope`) reports `session_id`, optional
`session_state_version`, optional `telemetry`, and an `EnvelopeError` with
a stable machine `code` token, a human `message`, and optional
`retry_attempts`, `stage`, `session_status`, and `terminal_outcome`. Exit
codes 2 through 7 agree with the failure family. `deny_unknown_fields` is
set on the envelope types, so a UI that links the library gets schema
drift for free, and a UI that parses JSON should validate against
`docs/envelope.schema.json` rather than hand-rolling fields.

Stderr carries the live stream. `--emit thinking,text,calls,results` (or
`all`) writes one JSON object per line with a `type` field: `thinking`,
`assistant_text`, `tool_call`, `tool_result`, and `model_retry`. Thinking
is emitted by default even without `--emit`. Events carry `turn` and
`round`, and tool events carry `id` and `name`, so the UI can fold live
events into rounds and later reconcile them against the transcript read
back with `transcript --json`. The UI should not treat stderr lines as
authoritative history; the transcript read is.

The UI must also decide what to do with a worker that exits nonzero but
still prints an envelope, and with a worker killed by signal (no envelope
at all). In the second case the only record is the session's
interruption evidence, which the transcript read surfaces. A turn that
was reserved but never completed is recoverable state, not a lost turn.
leaves terminal scrollback favors a custom terminal layer. Fullscreen
alternate screen favors a managed framework.

### State and queue ownership

- Per-session serialization is mandatory: the session store reserves a
  turn, so two workers on one session must not run concurrently. The UI
  owns a per-session queue.
- Global concurrency cap across sessions is a UI policy, not a worker
  property.
- Queue persistence across UI exit is an open decision. Memory-only is
  simplest; persisted queues survive restarts but need recovery semantics
  for turns that were in flight when the UI died.

## First vertical slice (proposed)

Discover projects, worktrees, and profiles; launch a host turn; show live
`--emit` output and the final envelope; view transcript; cancel; resume.
Containers second. Windows workers last, pending the container decision.

## Open questions

1. Composition: spawn-only, hybrid, or in-process? (Recommendation: hybrid.)
2. Windows: UI-only with Linux container workers, worker port first, or
   deferred for workers?
3. Containers: whole worker in a container, or host worker with sandboxed
   shell only? Who owns the image? How are profile and session mounts and
   secrets handled?
4. Session identity: one session per worktree, or many sessions per
   worktree? How do session `--branch` forks relate to git branches and
   worktree branches?
5. Concurrency and cancellation: global worker cap, per-session queue
   owned by the UI, and queue persistence across UI exit?
6. Jefe: replace for `llxprt-code-rs` only, coexist, or retire entirely?
   Is GitHub integration in scope?
7. Framework and screen model: Ratatui, iocraft, or raw Crossterm? Inline
   scrollback or fullscreen alternate screen?
8. First slice ordering: host turns first, containers second, Windows
   last?

## Risks

- Library API gaps: no session enumeration and name-based profile
  resolution is `pub(crate)`. Hybrid composition needs a small, deliberate
  public API addition, not a UI-side reimplementation.
- Session format churn: format 13 refuses older formats without
  migration. A UI that caches session state across versions will mislead.
- Container mounts of the session store and OAuth files are
  host-path-sensitive. Secret handling must be deliberate and never
  displayed.
- Worktree creation by the UI must reproduce the identity verification in
  `docs/worktree-creation-safety.md`, or it recreates the failure it is
  meant to prevent.
