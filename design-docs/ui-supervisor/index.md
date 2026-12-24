# UI supervisor: decision record (v2 draft)

Status: working draft. Decisions below are recorded as the user's
answers of 2026-12-21, not as independently verified facts. Open
questions remain open and are listed at the end.

## Decisions

1. **A worker is a `llxprt-code-rs` CLI invocation.** Any agent
   interaction is a CLI invocation. There is no persistent agent
   process and no agent object in the UI. Workers are ephemeral; what
   persists is the turn queue and the session state the worker owns.
2. **Windows is a later priority, but choices must not make it
   impossible.** Windows has Docker and container options. The UI must
   be cross-platform from the start, even if Windows workers come
   later.
3. **By default all workers spawn in containers, with an inverted
   container.** The tools execute inside the container; the LLM
   communication happens from `llxprt-code-rs` outside the container.
   The agent must not be able to see the secrets. This may require
   work on `llxprt-code-rs`, or a downscoped fallback that mounts
   profiles and accepts that secrets leak. See
   [container-inversion.md](container-inversion.md).
4. **Worktrees are a UI-owned resource.** LLMs spawn many worktrees
   and forget them. The UI exposes them with age, last write, project,
   and repo association, and offers easy pruning. See
   [project-resources.md](project-resources.md).
5. **Resource pools and resource caps, with system awareness.**
   Scheduling is against pools with caps, informed by host load and
   runtime health. See [project-resources.md](project-resources.md).
6. **This UI is for `llxprt-code-rs` only.** If fully realized, Jefe
   is no longer needed.
7. **The screen should look a lot like Jefe, but project and resource
   oriented, not CLI oriented.** See
   [chat-and-ui-shape.md](chat-and-ui-shape.md).
8. **Chat is ultimately needed.** Do UI prototypes and think through
   requirements first, rather than rushing to a first slice. See
   [chat-and-ui-shape.md](chat-and-ui-shape.md).
9. **Themes, like Jefe.** A palette-shaped theme system with builtins
   and a fallback. See [plugin-architecture.md](plugin-architecture.md).
10. **Projects are directory based.** A project is a directory, usually
    a repository. Agents are subdirectories and worktrees proliferate
    under them. The model must name that truth instead of hiding it.
    See [project-resources.md](project-resources.md).
11. **Issues are managed through an issue source, not GitHub
    specifically.** GitHub is supported, but the primary source will
    probably be hubnot. The UI must not assume GitHub field names. See
    [plugin-architecture.md](plugin-architecture.md).
12. **Plugin-first architecture, Rust-like, in the spirit of
    code-puppy's everything-is-a-plugin.** Jefe was very monolithic
    and its refactor to plugin-based has been painful. Plugins are
    typed Rust contributions to registries, not manifests or
    processes. See [plugin-architecture.md](plugin-architecture.md).
13. **The UI is composable through components.** Screens are
    compositions of components, not monolithic screens. See
    [plugin-architecture.md](plugin-architecture.md) and
    [chat-and-ui-shape.md](chat-and-ui-shape.md).

## Supporting documents

- [design.md](design.md): first draft, worker protocol, requirements,
  architecture options, and the original open questions. Superseded in
  part by the decisions above; still the source for the envelope and
  `--emit` protocol description.
- [container-inversion.md](container-inversion.md): brain and hands
  split, what Codex does, work required in `llxprt-code-rs`, and the
  downscope path.
- [project-resources.md](project-resources.md): project, worktree,
  session, worker, and pool model, plus system awareness.
- [plugin-architecture.md](plugin-architecture.md): plugin model,
  issue sources, themes, component composition, and composition before
  start.
- [chat-and-ui-shape.md](chat-and-ui-shape.md): what chat means for a
  turn-based worker, screen shape, and prototype plan.

## Open questions

1. Container inversion detail: hands container network policy, brain
   host-first versus container-brain everywhere, image ownership, and
   behavior when the hands container dies mid-turn.
2. Pool shape: per-project pools, a global pool with per-project
   shares, or both? Default pool size, hard or soft caps, and whether
   pruning ever runs automatically.
3. Plugin loading: compiled in only for v1, or directory-loaded from
   day one? Minimum useful plugin in v1?
4. Chat shape: pane beside the project and worktree lists, or a full
   screen? Default live detail level.
5. Framework and screen model: Ratatui, iocraft, or raw Crossterm?
   Inline scrollback or fullscreen alternate screen? (Still open.
   The prototype should inform this, not the other way around.)
6. First slice: deliberately deferred by the user. Prototypes and
   requirements first.
