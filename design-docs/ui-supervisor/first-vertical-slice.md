# First vertical slice: UI only, gated

Status: gated. Containers are deferred to another effort (see
`container-deferral.md`). This slice proves the UI and host, not the
container split. It does not authorize starting work. Work begins
only when the entry criteria below are met, because the user asked
for prototypes and requirements before a slice.

## Entry criteria

All of the following must be true before implementation starts:

1. The prototype in `prototype-plan.md` has recorded answers, with
   terminal recordings, to its four questions: layout, live round
   rendering and event policy, prune clarity, and pool and queue
   explanation.
2. The prototype has a framework recommendation grounded in measured
   rendering cost: Ratatui, iocraft, or raw Crossterm, and inline
   scrollback versus fullscreen alternate screen.
3. The transcript windowed-read decision is made: a new library
   windowed round API, or a documented CLI turn-read fallback.
   `transcript-scrollback.md` recommends the library API.
4. Plugin loading is decided: directory-loaded plugins in v1, and
   the first plugin to prove the shape. `plugin-only.md` recommends
   a theme plugin first.

If any criterion fails, the slice is re-scoped rather than started
with the decision left open.

## Slice scope

- **Host**: composition before start. Plugin registries for themes,
  panels, actions, and resource providers. No builtins. A build
  with no plugins shows no screens.
- **Plugins in the slice**: one theme plugin and one resource
  provider plugin that discovers repositories and worktrees. Issue
  sources and container backends are out of the slice; theme and
  resource provider already prove the registry shape.
- **Projects**: conceptual projects with attached repositories and
  UI-owned worktrees. Worktree creation uses the identity checks in
  `docs/worktree-creation-safety.md`. Pruning is dry-run first,
  with dirty and unmerged flags, and never auto-removes.
- **Workers**: a host-subprocess launcher behind the launcher seam
  in `ui-host-architecture.md`. The UI spawns `llxprt-code-rs`
  invocations, consumes the envelope and `--emit` streams, and
  cancels by killing the process group. No container mode.
- **Chat**: live `--emit` events folded into rounds, reconciled
  against the persisted transcript on completion, with scrollback
  windowed to display plus a small backward window. Replayed turns
  and interruption states are shown distinctly.
- **Pools**: one default pool with a worker concurrency cap and
  per-session serialization. Queued turns name the cap holding
  them. System observation is read-only and shown next to pool
  status.

## Explicitly out of the slice

Containers, the brain and hands split, the one-way socket, Windows
workers, issue sources, automatic pruning, in-process turns, and
any reimplementation of session storage, profile parsing, or
settings resolution in the UI.

## Verification plan

- **Worker tests**: loopback provider tests in the style of
  `tests/compiled_loopback.rs` drive the real binary with no live
  endpoint; the existing `src/harness.rs` and `llxprt-parity`
  scenarios confirm the envelope and `--emit` contract the UI
  consumes. Cancellation is tested by killing the process group
  and reading the interruption evidence back.
- **Scrollback tests**: displaying a window costs memory that does
  not grow with session length; scrolling to the beginning and to
  the bottom reaches the first and last rounds; live rounds
  reconcile to persisted rounds on completion.
- **Worktree tests**: creation verifies `.git` entry, top-level,
  common dir, branch, and HEAD; pruning refuses dirty or unmerged
  worktrees and reports what a dry run would remove.
- **Plugin tests**: composition with no plugins yields no screens;
  a plugin that fails to load is reported by name; a composition
  error is a startup error with a named cause.
- **Launcher tests**: the host launcher starts, reports status,
  and cancels through the trait, with no process spawning outside
  the launcher.

## Exit criteria

The slice is done when a user can, with no live model call in the
loop for the tests: compose a workbench from plugins, create and
prune worktrees, run a turn through the host launcher, watch it
live, scroll the transcript in both directions within the memory
bound, and see a queued turn held by a named cap. A live turn
against a real profile is a manual check, not a test gate.
