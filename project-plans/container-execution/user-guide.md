# Run agent tools in a persistent container

Use `llxprt-env` to prepare a local environment, then pass its name to `llxprt-code-rs --container NAME` on each turn. Project files, installed dependencies and build output can stay in the environment between turns. Your model connection, credentials and session journal stay on the host.

For a local session, omit `--container`. Local tools run directly on the host without `llxprt-env`, Docker or Podman. Start a new session when you switch between local and container execution.

## Read a checkout without granting write access

You need `llxprt-code-rs`, its matching `llxprt-env` installation and a local Docker or Podman runtime that runs Linux containers. These examples use a [configured HTTPS profile](../../README.md) named `work`. Substitute your profile name. Run the commands from the same checkout, with a `README.md` at its root.

Check what the checkout contains before you share it. A read-only mount still exposes file contents, including ignored files and `.git`. Tool results can reach the model provider. Use a separate directory with only the files you intend to share if the checkout contains credentials or private data.

```sh
llxprt-env create review --mount "$PWD:/workspace" \
  --grant list_directory --grant read_file
llxprt-env start review
llxprt-env inspect review
```

`create` leaves the environment stopped. `start` brings it up. Check that `inspect` shows a running environment, `/workspace` mounted `ro`, networking off and only the two requested tools. Docker is the default. To use Podman, add `--runtime podman` to `create` instead of creating `review` twice.

```sh
llxprt-code-rs --profile work --session review1 --cwd "$PWD" --container review \
  --emit all -p 'List the files and summarize README.md.'
```

The host sends the prompt to the model. If the model asks to list files or read the README, the worker runs those tools in `/workspace`. The same worker handles all tool calls until the host finishes the turn. The worker exits and the environment stays up.

Continue with the same session and environment. When you omit `-p` or `--prompt`, the agent reads the entire prompt from stdin.

```sh
printf '%s' 'Which instructions in the README concern testing?' | \
  llxprt-code-rs --profile work --session review1 --cwd "$PWD" --container review
```

`--cwd` pins the host directory for the session. Only `--mount` makes the checkout visible to the guest. In this example the guest sees your current directory at `/workspace`. If you omit the mount, `/workspace` is a private writable volume that starts empty.

## Read the result and follow progress

A turn prints one [JSON object](../../docs/envelope.schema.json) on stdout, including on a handled error. On success, read `status`, `session_id`, `turn`, `summary` and `tool_calls`. On failure, check the nonzero exit status and `error.code`. An abrupt process exit can leave no object.

Readable thinking, when the provider supplies it, appears as JSON Lines on stderr by default. `--emit all` adds assistant text, tool calls and results. To select only the additional text category, use `--emit text`. The final answer appears as an `assistant_text` event when the host accepts the final round, subject to the transcript size limit. These are round events, not individual tokens. Use the terminal object to decide whether the turn succeeded.

To save both streams, choose unused paths in a private directory outside the checkout. Shell redirection overwrites existing files. Keep the captures private because they can contain project data.

```sh
llxprt-code-rs --profile work --session review1 --cwd "$PWD" --container review \
  --emit all --prompt 'What prerequisites does README.md list?' \
  >"$HOME/review1-result.json" 2>"$HOME/review1-events.jsonl"
```

For example, if the assistant answers after one round of tools on the third turn, a line in `review1-events.jsonl` can look like this:

```json
{"type":"assistant_text","turn":3,"round":2,"text":"The README lists Rust and Cargo."}
```

Use `--json` on the [transcript command](../../docs/transcripts.md) to read recorded history. Normal agent turns already produce JSON.

```sh
llxprt-code-rs transcript --session review1 --turn 1 --json
llxprt-code-rs verify --session review1
```

### Continue, replay or branch

`--session review1` names a conversation. Without `--session` the agent generates a fresh ID. Save `session_id` from stdout to continue it. Without `--turn` the next turn runs, starting at 1. Use the same host directory and environment on every live turn. A different session can use the same environment later and see the same files.

To replay the completed first turn, supply its number and the identical prompt:

```sh
llxprt-code-rs --profile work --session review1 --cwd "$PWD" --container review \
  --turn 1 -p 'List the files and summarize README.md.'
```

Look for `replayed: true` in the result. Replay reads the host journal without a model request, live events or container attachment. It works with a stopped or removed environment. Changing the prompt for an earlier turn starts a live branch against the **current files**. Branching does not reverse edits. Recreating `review` under the same name gives it a new identity and requires a new session for live work.

## Build and test Rust code

For a project you trust to edit a dedicated checkout, run the following commands from that checkout. An `rw` mount lets tools change host files immediately. This includes `.git` metadata, hooks, tests and build scripts. Review changes before running anything on the host. Removing the container does not reverse those writes.

This example permits network access for dependency downloads. An online command can also send mounted data off the machine. Omit `--network on` when all dependencies are available offline.

```sh
llxprt-env create rust-test --layer rust --network on \
  --mount "$PWD:/workspace:rw" --env CARGO_BUILD_JOBS=2 \
  --grant list_directory --grant read_file --grant search_file_content \
  --grant write_file --grant replace --grant run_shell_command
llxprt-env start rust-test
llxprt-env inspect rust-test
```

The Rust layer supplies Cargo and the compiler. Cargo uses `CARGO_HOME=/deps/cargo` and `CARGO_TARGET_DIR=/build/target`. Those private volumes survive `stop` and `start`. No host Rust installation or dependency snapshot is required.

Shell execution needs the environment's `run_shell_command` grant **and** `--allow-shell` on the current invocation. A shell can run arbitrary guest commands and read or write anything its guest account can access. Omitting a file tool grant does not restrict what a shell can do.

```sh
llxprt-code-rs --profile work --session rust1 --cwd "$PWD" --container rust-test \
  --allow-shell --emit all -p 'Run cargo test. Explain any failures without editing files.'
```

The request to avoid edits is an instruction to the model. Use a read-only mount when the checkout must stay unchanged. Some builds write to the source tree and fail on a read-only mount.

For a [single-command mission](../../docs/one-command-missions.md), use the exact prefix and backticks below. The outer single quotes keep your host shell from interpreting the backticks. The model must request that exact command. The agent either refuses or dispatches it once and stops without a follow-up model request.

```sh
llxprt-code-rs --profile work --session rust1 --cwd "$PWD" --container rust-test \
  --allow-shell -p 'Run exactly one shell command: `cargo test --offline`.'
```

`--offline` here applies to Cargo. It does not disable the environment's network. To deny guest network access, create an environment with `--network off`, the default. Installs and project commands run inside the environment. A missing offline dependency produces an error. The agent does not fetch it on the host or change the network setting.

## Choose what persists

`llxprt-env create NAME` starts with a base image, a shell and no granted tools. Names start with a lowercase letter and contain up to 48 lowercase letters, digits or hyphens. The name selects your private registry entry in `~/.config/llxprt-env/`, outside the workspace. An image name, a runtime ID or a project configuration file cannot substitute for the entry.

| Guest path | Default | When to change it |
| --- | --- | --- |
| `/workspace` | Private writable project volume | Bind a checkout for existing files. File tools work under this root. |
| `/deps` | Private writable dependency volume | Bind a dedicated writable directory to keep dependencies after cleanup. |
| `/build` | Private writable build volume | Bind a dedicated writable directory to retain artifacts outside the environment. |
| `/inputs/NAME` | Absent | Add a directory for guest commands outside the file tools' root. |
| `/tmp` | 256 MiB of temporary scratch | Use a persistent volume for larger outputs. |

Repeat `--mount SRC:DST[:ro|rw]` for each directory. The source must exist. Use absolute paths without colons, symlinks or overlapping roots. The default is `ro`; `/deps` and `/build` overrides require `rw`. Keep the registry, agent settings, session files, host sockets and devices out of every source. Do not share writable caches between projects with different trust requirements.

For example, this environment uses an existing project and two dedicated host directories. Substitute paths you own. It has no shell permission until you also pass `--allow-shell` on a turn.

```sh
llxprt-env create mixed --runtime podman --layer rust --layer python --layer node \
  --mount /srv/demo:/workspace:ro --mount /srv/demo-deps:/deps:rw \
  --mount /srv/demo-build:/build:rw --grant run_shell_command
```

The environment runs as a non-root user with a read-only image, dropped capabilities and limits of 2 CPUs, 4 GiB of memory and 256 PIDs. These limits do not cap persistent disk usage. `llxprt-env usage mixed` reports private volume sizes and identifies external binds. Monitor space on the host for those directories.

### Save a creation recipe

Use `--config FILE` instead of inline creation options. Save this JSON in a file you own outside the workspace, for example `$HOME/review.json`. The recipe assumes `/srv/demo` exists. Use a fresh name so the earlier `review` environment remains available.

```json
{
  "version": 1,
  "runtime": "docker",
  "layers": ["rust"],
  "mounts": ["/srv/demo:/workspace"],
  "grants": ["list_directory", "read_file"],
  "env": {"CARGO_BUILD_JOBS": "2"},
  "network": "off"
}
```

```sh
llxprt-env create review-copy --config "$HOME/review.json"
llxprt-env start review-copy
llxprt-env inspect review-copy
```

The equivalent inline command is an alternative to the `create` command above:

```sh
llxprt-env create review-copy --layer rust --mount /srv/demo:/workspace \
  --grant list_directory --grant read_file --env CARGO_BUILD_JOBS=2
```

The recipe applies only at creation. Editing the file does not alter an existing environment. `--layer` combines the `rust`, `python` and `node` toolchains in the order you specify. With Rust, `--env` accepts a positive decimal `CARGO_BUILD_JOBS` or `RUST_BACKTRACE` set to `0`, `1` or `full`. Values are literal strings. The guest does not inherit host environment variables, including proxies, model credentials or runtime client settings. Keep secrets out of recipes.

No GPU is available by default. On Linux, `--gpu ID` or the `gpu` string in a recipe requests one GPU by its runtime identifier. Device paths and wildcards are refused. A GPU exposes additional driver interfaces to guest code. Omit it unless the workload needs it.

See the [v1 options and defaults](specification.md#environment-interface) for the complete list. Only local Docker and Podman environments are supported. The [execution boundary](architecture.md#two-execution-paths) covers agent tools. The parity harness and grading commands run on the host. Do not use them to execute untrusted output.

## Diagnose a failed turn

Check `llxprt-env inspect NAME` first. It shows the registered runtime, mounted paths, grants and network state along with the image and worker versions. An attachment failure never creates or starts an environment and never reruns the prompt locally.

For example, a new session that selects a stopped environment can return this object on stdout and exit 3:

```json
{"session_id":"review2","status":"error","error":{"code":"container-attach","message":"Environment review is stopped."}}
```

| Symptom | What to check |
| --- | --- |
| `container-attach` | Check the exact name and local runtime. For a stopped environment, run `llxprt-env start review`. For a version mismatch, preserve needed files and create a new environment with matching tools. |
| `container-busy` | One invocation owns the environment through turn close, even while waiting for the model. Let it finish or use a different environment and session. |
| `container-mismatch` | Use the original name and generation. Choose a new session if you replaced the environment or switched execution modes. |
| Host cwd mismatch | Return to the original host directory. Changing `--mount` cannot repair a host session binding. |
| Empty project or missing tools | Check for an explicit `/workspace` bind and each required grant. The defaults are an empty private workspace and no grants. |
| Shell unavailable or write refused | Check both shell permissions, the mount mode and the guest user's directory permissions. `--allow-shell` cannot make `ro` writable. |
| Offline dependency missing | Supply a prepared dependency directory or use a separate environment with network access after reviewing what it can read. |
| `container-interrupted` or `container-quarantined` | Inspect the session and confirm termination before another attempt. Do not assume a failed turn left the files untouched. |

### After cancellation or a lost connection

Interrupt the agent with Ctrl-C to cancel the turn. If a worker or descendant may still be running, the environment stays quarantined. A disconnected client does not prove the command stopped. After the active invocation releases its lease, check the host journal and stop the affected environment:

```sh
llxprt-code-rs transcript --session rust1 --json
llxprt-code-rs verify --session rust1
llxprt-env inspect rust-test
llxprt-env stop rust-test
```

Look for `turns[].lifecycle` equal to `interrupted` and inspect `cancellation.tools` in the [interruption record](../../docs/interrupted-workers.md). An unfinished call may have changed files or contacted a service. It may also have never started. Check the actual effects before issuing another prompt. The agent does not retry a tool automatically.

`stop` clears quarantine only when the runtime confirms termination, including descendants. If that check fails, restore access to the local runtime and confirm the stop before reuse. Do not delete lock files or registry entries to force a restart.

## Stop or remove an environment

Stop an environment to free running resources while keeping its files. Use `llxprt-env start review` when you need it again. To remove it instead, check disk use and preview what cleanup removes:

```sh
llxprt-env usage review
llxprt-env stop review
llxprt-env clean review
```

Save any private files you need before confirming. `clean` requires a stopped, idle environment. The following command removes the container, its private volumes and registry entry:

```sh
llxprt-env clean review --yes
```

Host bind directories, including any changes to a writable checkout, remain in place. Shared images, host sessions and transcript captures also remain. Repeat the preview and confirmation for any other environments you no longer need.
