# Plugin-first architecture

Status: proposal. This document works through the user's direction that
the UI be plugin-first and component-composable, and that Jefe's
monolith is the thing to avoid.

## What Jefe learned

Jefe started monolithic and is refactoring toward a plugin system. The
workbench composition it converged on is instructive: `PublishedWorkbench`
is a data-only aggregate (settings, plugin inventory, selected owners,
agent registry, composed screen registry, resource schemas, provider
composition, action registry) that is composed and validated before any
process starts or anything is written. Construction is crate-private so
only the startup boundary can prove the parts came from one inventory
and one settings snapshot.

Its plugin model is declaration-heavy: `domain/plugin/` has manifests,
fields, actions, providers, surfaces, and coordinates, plus a
`PluginInventory` that scans installed packages. The pain the user named
is real: the declaration surface grew until composing it became the
hardest part of the program.

The new UI should keep the one good idea (compose and validate the
whole workbench before starting anything) and drop the declaration
weight.

## The Rust-like plugin model

Everything is a plugin, but a plugin is a small typed Rust value, not a
manifest, not a process, and not a schema language.

- **Component**: a function from domain state plus a theme to a render
  tree. Components compose: a screen is a list of components laid out by
  the framework, and a component can embed another component. No global
  state, no side effects in render.
- **Extension point**: a typed registry the host owns. A plugin
  contributes items to a registry: screens, panels, actions, issue
  sources, container backends, theme definitions. Registries are plain
  maps keyed by a typed id. The host resolves them at composition time.
- **Plugin**: a Rust struct implementing a small trait that declares
  its contributions by returning them. Plugins are compiled in, or
  loaded from a directory of crates, but the contribution shape is the
  same. No dynamic schema, no manifest language, no generated form
  system.
- **Action**: a typed command with a name, a confirmation policy, and
  an effect on domain state. Actions are the only way UI input changes
  state. The keymap binds keys to actions, never to components.

The rule that keeps this honest: a plugin that cannot be expressed as
"return a list of typed contributions" is not a plugin, it is a feature
in the host. Features go in the host, plugins go in registries.

## Issue sources

Jefe's issues are GitHub-shaped because the user used GitHub. The new
model is an issue source behind one trait:

- `list_issues`, `get_issue`, `create_issue`, `update_issue`, and
  `prompt_for_issue` (the text handed to a worker as the first turn).
- Built-in sources: GitHub and hubnot. A project names its source and
  its locator (repo or project id). The UI never assumes GitHub field
  names.
- A session can be started from an issue, but the session records the
  source and issue id as provenance only. The worker receives plain
  text. Issue state never enters the session store.

This keeps the issue system replaceable without touching the worker
model, and it is exactly the kind of extension a plugin should own.

## Themes

Jefe's theme system is worth keeping in shape: a `ThemeColors` palette
(background, foreground, accents for primary, secondary, success,
warning, error, borders, selection) with builtin themes and a fallback.
The new UI adopts the same palette shape, defined once in the theme
module and consumed by components through a typed accessor, never by
hard-coded colors. Theme definitions are contributions to the theme
registry, so a plugin can ship a theme without host changes. The
default and fallback theme is a design decision to record, not a
constant to copy.

## Component composition and screens

Screens are compositions, not screens. The dashboard is: project list,
worktree list, session list, worker status, pool status, and a detail
pane. Each is a component. A screen definition is an ordered list of
component ids plus layout hints. Plugins add components; the host
places them. This is what "composable through components" means
concretely, and it is the opposite of a monolith with one `App`
function holding every screen.

State flows one way: domain state (owned by the host, mutated only by
actions) to components (pure render) to the framework. Background
workers (capture, liveness, container health) publish observations into
state through the same action path, so there is exactly one mutation
entry point.

## Composition before start

Adopt Jefe's one good idea, smaller: at startup, compose the workbench
(registries, screens, themes, pools, projects) from configuration and
validate it, then start the runtime. A composition error is a startup
error with a named cause, not a half-built UI. The composition result
is a data-only value the runtime holds for the process lifetime.

## Open questions

- Are plugins compiled in only for v1, with a directory-loaded form
  later, or is loading a requirement from day one?
- What is the minimum useful plugin in v1: a theme, an issue source, a
  panel, or an action? (Recommendation: issue source and theme first;
  they prove the registry shape without touching scheduling.)
- Does the container backend (Docker, Podman, Hyper-V) sit behind a
  plugin trait, or is it host code? (Recommendation: trait, because
  Windows and Linux backends differ enough to deserve isolation.)
