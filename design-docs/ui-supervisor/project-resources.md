# Project and resource model

Status: proposal. This document works through the project, worktree, and
resource-pool questions, using Jefe's model as the starting point and
changing what the worker model makes wrong.

## What Jefe does today

Jefe's domain model is directory-based. A `Repository` is a named codebase
container with a `base_dir`, a list of `agent_ids`, GitHub fields, and a
`transient_agent_dir` with a `transient_max_concurrent` cap. An `Agent` is
the primary work unit: a `work_dir`, a status, an origin (persistent or
transient), and a `RuntimeBinding` that distinguishes the multiplexer pane
leader from the actual worker process, with lifecycle generations to
reject stale liveness results. Persistence is schema-versioned state with
migration paths.

The failure mode the user named is visible in that shape: agents open a
fuckton of worktrees, and nothing in the model owns the worktree as a
resource with an age, a last write, a project association, and a prune
policy. The worktree is a side effect of an agent's shell, not a tracked
object.

## Proposed model

Keep the directory truth, but make the UI own the worktree as a tracked
resource instead of discovering it after the fact.

- **Project**: a named directory, normally a git repository. Carries
  default profile, container image, resource pool, and issue source.
  Projects are discovered by scanning configured roots, not only by
  hand-adding them, and discovery can be confirmed or dismissed.
- **Worktree**: a tracked object owned by the UI, created with
  `git worktree add` and verified with the identity checks in
  `docs/worktree-creation-safety.md` (`.git` entry, `rev-parse
  --show-toplevel`, `--git-common-dir`, expected branch and HEAD). Every
  worktree records: project, path, branch, base commit, creation time,
  last write time, owning session (if any), and whether it is idle,
  active, or stale. Pruning is a first-class action: dry-run list, then
  remove, with `git worktree remove` and the dirty-tree guard the docs
  demand. A worktree with uncommitted changes or an unmerged branch is
  never auto-pruned.
- **Session**: the `llxprt-code-rs` session id bound to one worktree and
  one profile. A session is the conversation. A worktree may host
  multiple sessions over its life, but a session never moves worktrees.
  This keeps the worker's workspace-identity pin meaningful and makes
  "which session was in this worktree" answerable.
- **Worker**: one `llxprt-code-rs` invocation. Workers are ephemeral and
  never persisted as entities. What persists is the turn queue and the
  session state the worker itself owns. This is the user's point 1 made
  structural: there is no agent object, only invocations.
- **Pool**: a named resource allocation with caps. Pools are the unit
  the UI schedules against.

## Resource pools and caps

A pool is a concurrency and budget envelope, not a machine. Proposed
dimensions:

- **Worker concurrency**: maximum simultaneous invocations in the pool.
  Per-session serialization still applies inside every pool, because the
  session store reserves turns.
- **Container budget**: maximum simultaneous containers, and per-pool
  CPU and memory limits passed to the container runtime.
- **Turn budget**: maximum turns per hour or per day per pool, and a
  per-turn wall-clock cap (the worker's `--turn-time`).
- **Provider budget**: per-profile token or request caps where the
  provider reports them. The envelope already carries telemetry
  (model calls, tool calls, token totals), so the UI can meter actuals
  against caps without estimating.
- **Disk budget**: worktree count and total bytes per project, feeding
  the prune list.

Pools are assigned by project, and a project can override a pool's
defaults. The default pool is intentionally small. The UI should show
pool pressure as a first-class status, not as a hidden scheduler
decision: queued turns name the pool and the cap that is holding them.

## System awareness

The UI should observe, not just allocate:

- Host load and memory pressure, sampled on a slow tick and shown next
  to pool status. Scheduling throttles when the host is saturated, even
  if pool caps have room.
- Container runtime health: daemon reachable, image present, and
  container count versus cap. A worker that cannot start because the
  runtime is down is a runtime failure, distinct from a model failure.
- Worktree staleness: last write time and idle age, computed from the
  filesystem and git state, refreshed on a slow tick. The prune view
  sorts by age and flags dirty or unmerged worktrees before offering
  removal.

System awareness is read-only observation plus scheduling hints. The UI
does not kill host processes or manage the container daemon beyond
starting and stopping the containers it created.

## Open questions

- Is a pool per-project, per-host, or a shared global pool with
  per-project shares? Global with shares is more honest about a single
  machine, but per-project pools are easier to reason about.
- What is the default pool size, and is it a hard cap or a soft cap the
  UI can exceed on explicit user action?
- Should pruning ever run automatically, or only propose candidates?
  (Recommendation: propose only, never auto-remove.)
- How are projects discovered: configured roots scanned, git remotes
  matched, or manual add only?
