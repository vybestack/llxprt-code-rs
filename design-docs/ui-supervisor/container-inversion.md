# Container inversion: brain and hands

Status: proposal. This document works through the container question the
user raised: by default all workers spawn in containers, but the agent
must not be able to see the LLM secrets, while the LLM communication must
still work from `llxprt-code-rs` itself.

## The problem, precisely

Today the secret and the tools live in one process. Backend construction
in `src/model_api/registry.rs` resolves the API key (named key through
`provider_keys::resolve_named_key`, or `auth-key` / `auth-keyfile` from
the profile) and hands it to the SerdesAI model. The same process then
dispatches tools through `execute_tool` in `src/tools.rs`, using a
retained `WorkspaceCap` (an `openat` directory descriptor, not
`Send`/`Sync`) and `process::run_cmd` for the shell. Shell children get a
scrubbed environment (allow-list: `PATH`, `HOME`, `TMPDIR`, `LANG`,
`LC_*`, `CARGO_HOME`/`RUSTUP_HOME`, `RUSTUP_TOOLCHAIN`, plus explicit
additions), which is good hygiene but not a boundary: the shell runs as
the same user, the parent process holds the key in memory, and on Linux
`/proc/<ppid>/environ` is readable by that user. Mounting a profile that
carries an inline `auth-key` into a container does not fix this. It moves
the leak into a namespaced room with the same occupant.

So the inversion is not a launch flag. It is a split in
`llxprt-code-rs`: a brain that holds secrets and talks to the model, and
hands that execute tools and never see a credential.

## What others do

Codex does not put the model client in a sandbox. It sandboxes only the
command execution. On Linux, `codex-rs/linux-sandbox` wraps commands in
bubblewrap namespaces, projects credential files into private read-only
trees (`credential_file.rs`), and restricts network through a managed
TCP stack that approves destinations before forwarding. On macOS,
`codex-rs/sandboxing` generates Seatbelt policies with the same intent:
the agent process keeps credentials, the spawned commands do not get a
path to them. Windows uses a separate sandbox backend. The lesson: the
boundary is drawn around tool execution, not around the whole agent.

The container version of the same idea is a two-process split. The brain
runs the agent loop, session store, envelope, and `--emit`. The hands
run file tools and the shell inside a container with only the worktree
bind-mounted. The brain never sees tool execution except through bounded
results; the hands never see a secret, a profile, or the session store.

## Proposed split

- Brain (host first, container as an option): resolves the profile and
  credentials, constructs the backend, owns the format 13 session store
  and the turn reservation, emits the envelope and `--emit` JSONL.
- Hands (always a container): executes `read_file`, `write_file`,
  `replace`, `list_directory`, `search_file_content`, and
  `run_shell_command` against the bind-mounted worktree. No network
  policy for the LLM (there is no LLM in there). Shell commands get
  whatever network the container policy allows, because `cargo` and
  `git` need it; that network is the user's own, not the credential.
- Transport: a Unix socket in a bind-mounted directory, created by the
  brain, connected by the hands. One request per tool call, bounded
  request and response bytes, the same caps the local path already
  enforces (`max_shell_output`, `max_tool_output`, `max_turn_output`).
- Identity: the brain pins the worktree by `(dev, ino)` today through
  `verify_workspace_identity`. Across a bind mount those numbers differ
  between host and container, so the hands must verify worktree identity
  inside the container before tool execution, following
  `docs/worktree-creation-safety.md` (`.git` entry, `rev-parse
  --show-toplevel`, `--git-common-dir`, expected branch and HEAD). The UI
  creates worktrees on the host; the hands re-verify inside.
- Path safety moves with the filesystem. No-follow and bounds checks
  run in the hands, where the files actually are. The brain validates
  request shape only.

## Work required in llxprt-code-rs

1. A tool executor boundary. `execute_tool` becomes one implementation
   of a trait (local executor) behind an agent-loop call site that can
   select a remote executor. The `WorkspaceCap` lifetime rules apply to
   the local path only; the remote path pins the worktree by path plus
   the hands-side identity check.
2. A hands binary (or a mode of the existing binary) that serves tool
   requests over the socket and runs the bounded shell runner inside the
   container. `process::run_cmd` is Unix-only already, which fits a
   Linux container.
3. A launch contract: how the brain finds the hands socket, how the UI
   starts and stops the container, and how a dead hands process is
   distinguished from a failed tool call (it must fail the turn, not
   retry against a missing executor).
4. Brain-in-container as a second launch mode for Windows, where the
   host cannot run the Unix-only worker. Brain and hands become two
   containers wired through the same bind-mounted socket directory.
   Secrets then enter the brain container at launch (UI passes them, or
   a host broker answers over a socket) and never reach the hands
   container.

## Downscope path

Whole worker in one container, profile mounted read-only, `auth-key-name`
resolved from an env var injected at container start. This is
convenient and it is not a boundary: the agent's shell runs as the same
user inside the container and can read the profile and the injected env.
Acceptable only as an explicitly temporary mode, labeled as such in the
UI, and never as the default. The user already named this trade-off:
"mount the profiles realizing the secrets leak". Record it as a
downscope, not as the design.

## Open questions

- Does the hands container get network by default, or only through a
  policy the UI sets per project or per pool?
- Is the brain host-first with container-brain for Windows, or
  container-brain everywhere for uniformity? Uniformity costs keychain
  access on macOS and adds a launch step on every platform.
- Who owns the image: a project-published image the UI pulls, or a
  user-supplied image per project? The image needs a shell, `git`, and
  whatever toolchains the project uses, which is a project property.
- What happens to a turn when the hands container dies mid-turn? The
  session reservation already records interruption evidence; the UI
  should surface it as a recoverable state, not a lost turn.
