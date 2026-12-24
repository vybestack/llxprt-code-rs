# Conceptual project model

Status: proposal. This document corrects the earlier
directory-as-project model. A project is a concept, not a directory.

## The correction

Jefe associates a project with a repository, which is a directory
with subdirectories for agents, and agents then open worktrees. That
conflates three different things: what the project is about, where its
code lives, and where work happens. The new model separates them.

## Proposed model

- **Project**: a conceptual entity with designs and objectives. It
  has a name, a description, and links to its designs and objectives
  wherever those live: documents in a repository, issues in an issue
  source, or notes the UI itself stores. A project is not a path.
  Several repositories can belong to one project, and one repository
  can serve several projects.
- **Repository**: a versioned codebase. It has a remote, a default
  branch, and a local checkout location. Repositories are resources
  under projects, not the projects themselves.
- **Worktree**: a checkout of a repository at a branch, created and
  owned by the UI, tracked with age, last write, and owning session.
  Worktrees are resources under repositories.
- **Session**: a conversation bound to one worktree and one profile.
- **Worker**: one `llxprt-code-rs` invocation.

The hierarchy is project to repository to worktree to session. A
project can be opened without any repository attached, and a
repository can be attached to a project after the fact. The UI never
infers project identity from a directory name.

## Designs and objectives

A project's designs and objectives are tracked in revision control,
which might be GitHub, hubnot, or whatever issue source the project
uses. The UI treats those as references, not copies:

- A design is a document or issue identified by a source and an id.
  The UI shows it through the issue source plugin and links to it.
- An objective is a tracked item with a state (open, in progress,
  done) owned by the source. The UI displays state and lets the user
  start a session from an objective, handing the worker plain text.
- The UI stores only the link and a cached summary for display. It
  never becomes the source of truth for designs or objectives.

This keeps the UI useful when the source changes, and it keeps the
worker model clean: the worker receives text, and the provenance
(source and id) lives in the UI's project record.

## What this changes from the earlier draft

- Project discovery is no longer "scan configured roots". Projects
  are declared (by the user or by a plugin) and repositories are
  attached. Scanning can suggest repositories, but it does not create
  projects.
- The prune view groups by project and repository, so a forgotten
  worktree is visible in the context of what it was for.
- Pool assignment attaches to projects, with repository overrides
  where needed, because budget is about the work, not the directory.

## Open questions

- Where do project declarations live: a UI-owned file, a repository
  document, or both with the UI file as the index?
- Should a project be able to span worktrees in different
  repositories in one session? (Recommendation: no. A session is
  bound to one worktree; cross-repository work is several sessions
  under one project.)
