# Chat and UI shape

Status: proposal. This document works through what chat means when every
agent interaction is a `llxprt-code-rs` CLI invocation, and what the
screens look like when they are project and resource oriented rather
than CLI oriented.

## The worker-turn model

A worker is an invocation. It takes a prompt, runs model and tool
rounds, persists a turn in the session store, and exits with one JSON
envelope. There is no persistent agent process to talk to. Chat, in
this world, is a queue of turns against a session, rendered as a
conversation.

That has three consequences:

1. **Latency is real and visible.** A turn takes as long as the model
   and tools take. The UI must show a turn as in-flight, with live
   `--emit` events folded into rounds, and must not pretend it is a
   local echo. Thinking is emitted by default; text, calls, and
   results are opt-in categories the UI requests.
2. **History is the store, not the screen.** The transcript read
   (`transcript --json`) is authoritative. Live events are provisional.
   When a turn completes, the UI re-reads the transcript and reconciles.
   A killed worker leaves interruption evidence in the store; the UI
   shows a recoverable state, not a gap.
3. **Chat is per session, and sessions are per worktree.** The chat
   view is a session view. Switching worktrees switches sessions. The
   UI never merges conversations across worktrees, because the worker
   pins workspace identity.

## What chat needs that a dashboard does not

- A composer that queues a prompt as the next turn, or explicitly
  targets a turn number or a branch. Queueing is the default; explicit
  turn targeting is for recovery and replay.
- Live round rendering: thinking, assistant text, tool calls, and tool
  results as they arrive, with the final envelope reconciled on exit.
- Cancel that kills the worker's process group and records the
  interruption, not a UI-side flag.
- Branching: start a new branch from a completed turn, and see branch
  attempts side by side. The worker already supports `--branch`.
- Replay awareness: a prompt whose digest matches a completed turn
  replays without a model call. The UI should show a replayed turn as
  replayed, because the user did not pay for it and did not get fresh
  work.
- Summary and telemetry on completion: tool call count, token totals,
  wall time, and budget state, from the envelope.

## Screens, project and resource oriented

Jefe's screen looks like a CLI because it manages terminal panes. This
UI manages projects and resources, so the primary screens are:

- **Projects**: the project list with pool assignment, default profile,
  container image, and issue source. Adding a project is adding a
  directory, not a terminal.
- **Worktrees**: every worktree the UI owns, with project, branch, age,
  last write, owning session, and dirty or unmerged flags. This is the
  screen that fixes the forgotten-worktree problem. Pruning starts
  here, as a dry-run list.
- **Sessions**: sessions across projects, with last turn, status, and
  the chat view. A session row names its worktree and profile.
- **Workers and pools**: live invocations, per-session queues, pool
  caps, and host pressure. A queued turn names the cap holding it.
- **Chat**: the session conversation, as above.
- **Resources**: profiles (with provider, model, and auth status, never
  secrets), container images, issue sources, and themes.

The dashboard is a composition of these, not a separate mode. A user
who wants the Jefe look gets it by composing the same components, not
by switching into a different application.

## Prototypes before build

The user asked for UI prototypes before committing to a build. The
prototype should answer, in order:

1. Does the project and resource layout read well, or does it hide the
   chat behind administration?
2. Does the live round rendering keep up with a real turn, or does it
   need a different event policy (for example, results only)?
3. Does the worktree and prune view make the cleanup action obvious
   without encouraging accidental removal?
4. Does the pool and queue view explain itself when a turn waits?

A prototype that uses recorded envelopes and `--emit` streams, without
live model calls, answers all four. It should run against a fixture
session store and a scripted loopback provider, the same way the
existing harness drives the binary.

## Open questions

- Is chat a full screen, or a pane beside the project and worktree
  lists? (Recommendation: pane first, full screen when focused.)
- Should the UI ever send a prompt without showing it in the queue
  first? (Recommendation: no. Every turn is visible before it runs.)
- How much live detail by default: thinking only, or all categories?
  (Recommendation: thinking and text by default; calls and results on
  request, because they are the noisiest.)
