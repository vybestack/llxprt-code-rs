# UI supervisor: decision record (v3 draft)

Status: working draft. Decisions below are recorded as the user's
answers of 2026-12-21, including the corrections in the second
message. Open questions remain open and are listed at the end. This
document supersedes `index.md` where they differ.

## Decisions, corrected

1. **A worker is a `llxprt-code-rs` CLI invocation.** Any agent
   interaction is a CLI invocation. Workers are ephemeral; what
   persists is the turn queue and the session state the worker owns.
2. **Windows is a later priority, but choices must not make it
   impossible.** Windows has Docker and container options. The UI
   must be cross-platform from the start.
3. **The container inversion is a threat model, not a launch flag.**
   The brain (`llxprt-code-rs`) holds the secrets and profiles and
   talks to the LLM. The container holds only the tools. The socket
   between them is one-way: requests flow into the container, results
   come back as data, and the container can see only its own traffic.
   A compromised or prompt-injected LLM acting through its tools
   finds a container, not the keys and not the host. See
   [oneway-threat-model.md](oneway-threat-model.md).
4. **Projects are conceptual, not directories.** A project has
   designs and objectives tracked in revision control (GitHub,
   hubnot, or whatever issue source). Repositories and worktrees are
   resources under projects. See
   [conceptual-project.md](conceptual-project.md).
5. **Resource pools and resource caps, with system awareness.** See
   [project-resources.md](project-resources.md).
6. **This UI is for `llxprt-code-rs` only.** If fully realized, Jefe
   is no longer needed.
7. **The screen should look a lot like Jefe, but project and resource
   oriented, not CLI oriented.** See
   [chat-and-ui-shape.md](chat-and-ui-shape.md).
8. **Chat is ultimately needed.** Do UI prototypes and think through
   requirements first. See [chat-and-ui-shape.md](chat-and-ui-shape.md)
   and [prototype-plan.md](prototype-plan.md).
9. **Themes, like Jefe.** See [plugin-only.md](plugin-only.md).
10. **No builtins. Everything is a plugin.** The host is a small
    composer, scheduler, and renderer. Issue sources, themes,
    container backends, panels, and actions are all plugins. See
    [plugin-only.md](plugin-only.md).
11. **The UI is composable through components.** Screens are
    compositions of components. See
    [plugin-only.md](plugin-only.md) and
    [chat-and-ui-shape.md](chat-and-ui-shape.md).
12. **Chat scrollback is infinite and memory-bounded.** Scroll to the
    beginning of the transcript or to the bottom, with memory only
    for what is on display plus a small backward window, read on
    demand from the store's round paging. See
    [transcript-scrollback.md](transcript-scrollback.md).

## Supporting documents

- [oneway-threat-model.md](oneway-threat-model.md): the one-way
  socket, what the container may see, and prior art (agent-tool-server,
  OpenShell, Iterion, cMCP, AWS two-process sandbox).
- [conceptual-project.md](conceptual-project.md): project,
  repository, worktree, session, and worker hierarchy.
- [plugin-only.md](plugin-only.md): the minimal host and plugin
  contracts.
- [transcript-scrollback.md](transcript-scrollback.md): windowed
  round reads on top of journal paging.
- [container-inversion.md](container-inversion.md),
  [container-research.md](container-research.md),
  [project-resources.md](project-resources.md),
  [plugin-architecture.md](plugin-architecture.md),
  [chat-and-ui-shape.md](chat-and-ui-shape.md),
  [prototype-plan.md](prototype-plan.md),
  [design.md](design.md): earlier drafts, still the source for the
  worker protocol and harness details.

## Open questions

1. One-way socket: heartbeat versus dead-connection failure, retry
   policy for non-idempotent tools, and socket location.
2. Pool shape and defaults; whether pruning ever runs automatically.
3. Plugin loading: directory-loaded in v1, and the first plugin to
   prove the shape.
4. Chat shape: pane versus full screen, and default live detail.
5. Framework and screen model, to be informed by the prototype.
6. Transcript windowed read: library API versus CLI turn reads, and
   the default backward window budget.
7. First slice: deferred until prototypes answer their questions.
