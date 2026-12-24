# Plugin-only architecture

Status: proposal. This document removes the builtins idea. Everything
that varies is a plugin, and the host is deliberately small.

## The rule

The host knows how to compose, schedule, and render. Everything else
is a plugin: issue sources, themes, container backends, panels,
actions, and resource providers. There are no builtins, because a
builtin is a plugin that cannot be replaced, and the point of the
architecture is that it can.

## The minimal host

The host owns exactly five things:

1. **Composition**: load plugins, collect their contributions into
   typed registries, and validate the whole workbench before starting
   anything. A composition error is a startup error with a named
   cause.
2. **Domain state**: projects, repositories, worktrees, sessions,
   pools, and queues, mutated only through actions.
3. **Scheduling**: per-session serialization and pool caps, informed
   by system observation.
4. **Rendering**: the component tree, layout, and the theme accessor.
5. **The worker boundary**: spawning `llxprt-code-rs` invocations and
   reading their envelopes and transcripts.

Everything with a name, a format, or a vendor is a plugin. GitHub is
a plugin. hubnot is a plugin. Docker and Podman are plugins. The
default theme is a plugin. The project and worktree panels are
plugins.

## Plugin contracts

A plugin is a Rust struct implementing one small trait per kind it
contributes, returning typed contributions. No manifests, no schema
language, no process boundary in v1.

- **Issue source**: `list_issues`, `get_issue`, `create_issue`,
  `update_issue`, `prompt_for_issue`. The host never assumes GitHub
  field names. A project names its source and locator.
- **Theme**: a palette definition plus a display name. Themes are
  data, not code.
- **Container backend** (deferred, see `container-deferral.md`):
  `start`, `stop`, `health`, and the capability flags the scheduler
  needs (supports one-way socket, supports bind mounts, supports
  resource limits). Docker, Podman, and Hyper-V are backends, not
  host code. No container backend plugin is in the first slice or
  the prototype.
- **Panel**: a component function from domain state and theme to a
  render tree. Panels compose into screens.
- **Action**: a typed command with a confirmation policy. Actions
  are the only way input changes state.
- **Resource provider**: a source of projects, repositories, or
  profiles that the host can discover and attach. This is where
  directory scanning lives, as a plugin, not in the host.

## Loading

V1 loads plugins from a directory of compiled crates, plus any
plugins the host binary itself was built with. The loading mechanism
is a directory scan and a dynamic library, not a manifest language.
If a plugin fails to load, composition reports it by name and the UI
starts without it, or refuses to start if the plugin was required.

The host binary itself contains no issue sources, no themes, and no
container backends. A build with no plugins is a shell with no
screens, which is the honest test that the host is not hiding
features.

## Why this is different from Jefe

Jefe's plugin system grew declaration-heavy: manifests, fields,
actions, providers, surfaces, and coordinates, plus a package
inventory that had to be scanned and selected. The new model keeps
one idea (compose and validate before start) and drops the rest.
Contributions are Rust values, registries are plain maps, and a
plugin that cannot be expressed as a list of typed contributions is
a feature in the host, not a plugin.

## Open questions

- Is dynamic loading in v1, or are plugins compiled in and the
  directory form deferred? (Recommendation: directory loading in v1,
  because a compiled-in plugin is a builtin wearing a hat.)
- What is the first plugin to prove the shape: an issue source or a
  theme? (Recommendation: theme, because it proves registries and
  composition without touching scheduling or network.)
