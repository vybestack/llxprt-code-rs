# Container execution: install and operate

`llxprt-code-rs --container NAME` runs the agent's tools inside a persistent Docker or
Podman container. The model connection, credentials and session journal stay on the
host. Without `--container`, tools run on the host and none of the container pieces are
needed.

An installation is three binaries built from one checkout, kept in one directory:

| Binary | Runs on | Role |
| --- | --- | --- |
| `llxprt-code-rs` | host | the agent |
| `llxprt-env` | host | creates, starts, stops and removes environments, and attaches to them |
| `llxprt-code-rs-tools` | guest | the worker, a statically linked Linux binary copied into the image |

The agent looks for `llxprt-env` beside its own executable, and `llxprt-env` looks for
the worker beside its own. Neither searches `PATH` or the project directory.
`LLXPRT_WORKER_BIN` overrides the worker path for creation and attachment. It must be
absolute. Leave it unset for an installed prefix.

## Requirements

- macOS or Linux on arm64 or x86-64. These instructions have been run on macOS arm64
  with Docker 29.1.3 and Podman 5.7.1. Linux and x86-64 hosts have not been tried.
- Rust 1.88 or newer on the host (tried with 1.99.1), plus `git`, Python 3.11 or newer
  and `tar`.
- A local Docker or Podman engine that runs Linux containers. Remote engines are refused.
- A Rust builder image already present in that engine. The installer defaults to
  `docker.io/library/rust:1.99.1`.

The runtime client must be installed in `/usr/bin`, `/usr/local/bin`,
`/opt/homebrew/bin` or `/opt/podman/bin`.

## Build and install

The only download you have to arrange is the builder image, once per engine:

```sh
docker pull docker.io/library/rust:1.99.1   # or: podman pull ...
```

From a clean checkout, install into a new prefix:

```sh
git clone https://github.com/vybestack/llxprt-code-rs.git
cd llxprt-code-rs
scripts/container-install.sh --prefix "$HOME/opt/llxprt-container" --engine docker
export PATH="$HOME/opt/llxprt-container/bin:$PATH"
llxprt-code-rs --help
```

The installer itself uses no network. Cargo reads the committed `registry-vendor/`
closure on the host and in the builder, and the builder container runs with
`--network none` and `--pull=never`. A missing image fails with the pull command to run.
The sources reach the builder on stdin and the worker returns on stdout, so the build
does not depend on the engine being able to mount your checkout.

Use `--engine podman` to build the worker with Podman, or `--builder-image REF` to use
another local image with Cargo and a C toolchain. The worker targets the image's own
architecture. It is linked statically against the image's C library, and the installer
rejects a result that needs a dynamic loader. The linker warns about `getaddrinfo` and
`getpwuid_r` in static glibc programs; those warnings are expected with the default image.

The installer writes two records under `PREFIX/share/llxprt-code-rs/`: `SHA256SUMS` for
the three binaries, and `build-info` with the commit, whether the tree had local changes,
the compiler and the builder image ID. It refuses to overwrite an installed binary. To
upgrade, install into a new prefix, then see [Upgrade and remove](#upgrade-and-remove).

### What still needs the network

The first `llxprt-env create` for a worker build assembles the guest image. It pulls
`debian:bookworm-slim` if absent and installs `ca-certificates`, `curl`, `git` and `tini`
with `apt-get`. The `rust`, `python` and `node` layers download their toolchains. The
engine's build cache serves repeat builds while it lasts. `--network off` restricts the
running environment and does not apply to image builds. There is no offline image
import, so a host that has never built the image cannot create an environment without
network access.

## Check the installation

[`scripts/container-acceptance.py`](../scripts/container-acceptance.py) exercises an
installed prefix against a real engine without calling a model:

```sh
scripts/container-acceptance.py --prefix "$HOME/opt/llxprt-container" --engine docker
scripts/container-acceptance.py --prefix "$HOME/opt/llxprt-container" --engine podman
```

It works under a temporary `HOME`, so your registry, settings and sessions are not
read or written. It copies the engine connection selection, without registry
credentials, into that directory. Each run creates one environment with a random
`acc-` name and removes it at the end. The profile it gives the agent points at a local
socket that counts connections and closes them.

The script checks that:

- the installed binaries match `SHA256SUMS` and the image carries that worker,
- the lifecycle commands work and a guest shell runs as `agent` in `/workspace` with
  networking off, writes to an `rw` bind and keeps `/deps` between attachments,
- a stopped environment, a held lease, a missing helper and registry records edited to
  name another worker build, protocol or image are each refused with exit 3 and no
  connection to the model,
- an executable named `llxprt-env` in the project directory is not run,
- losing the host mid-command quarantines the environment until `stop`,
- the agent copied without the other two binaries still runs a local session up to the
  model request.

A passing run ends in `ACCEPTED docker` or `ACCEPTED podman` and exits 0. It does not
show that a model turn completes, because it never calls one. Run a turn of your own for
that.

The image `create` built stays in the engine; add `--remove-image` to delete its tag if
the run added it. `--work DIR` keeps the temporary directory for inspection; the directory
must be empty or absent.

## Live container proof

[`scripts/container-live.py`](../scripts/container-live.py) runs one live local-profile
proof against Docker or Podman. It requires an explicit profile allowlist, local auth,
installed prefix, engine and new output directory. `--run` makes real model requests and
creates only a randomly named environment owned by that invocation:

```sh
scripts/container-live.py --prefix "$HOME/opt/llxprt-container" \
  --engine docker --profile qwen4-dell1 --local-auth --output "$PWD/live-docker" --run
```

The profile is an explicit choice and the script currently accepts only
`qwen4-dell1`; there is no profile fallback. Use `--engine podman` to select Podman.
The run checks isolation before the turn, the exact successful
five-tool sequence and its file change, transcript and verification, a stopped then
restarted second turn, and replay after stop and clean. The replay must match the first
result and leave the mounted file unchanged. Cleanup targets only the uniquely named
environment created by this invocation; it does not remove images or other resources.
Captured streams are stored in the new output directory with owner-only permissions.

## Use an environment

Share only a directory whose contents may reach your model provider. A read-only mount
still exposes every file in it, including ignored files and `.git`.

```sh
llxprt-env create review --runtime docker --mount "$PWD:/workspace" \
  --grant list_directory --grant read_file
llxprt-env start review
llxprt-env inspect review
llxprt-code-rs --profile PROFILE --session review1 --cwd "$PWD" --container review \
  --emit all -p 'List the files and summarize README.md.'
printf '%s' 'What testing instructions did you find?' |
  llxprt-code-rs --profile PROFILE --session review1 --cwd "$PWD" --container review
llxprt-code-rs transcript --session review1 --turn 1 --json
llxprt-env stop review
llxprt-env clean review          # preview
llxprt-env clean review --yes    # remove
```

`create` leaves the environment stopped. Before the first turn, check in `inspect` that
it is running, `isolation` is `verified`, the mounts and grants are the ones you meant
and `network` is `off`.

A session is tied to the environment it first used. Later turns need the same
`--container NAME`, and a recreated environment with the same name needs a new session.
Replaying a completed turn (`--turn N` with the identical prompt) reads the host journal
and does not attach. A changed prompt starts a live branch against the current files.

`--mount SRC:DST[:ro|rw]` is repeatable and defaults to `ro`. `DST` is `/workspace`,
`/deps`, `/build` or `/inputs/NAME`, and `/deps` and `/build` require `rw`. Sources must
be absolute, existing directories with no symlink component. Your home directory and
agent, registry and engine configuration are refused. Without a `/workspace` mount the
guest gets an empty private volume. With no `--grant`, the model gets no tools. A call to
a tool that was not granted returns an error to the model and is not executed.

The lease covers one environment name. Two environments that bind the same host directory
can write to it at the same time, and so can your editor.

The grant names are `list_directory`, `read_file`, `search_file_content`, `write_file`,
`replace` and `run_shell_command`. The guest inherits no host environment variables,
settings or credentials, so keep those out of mounted directories and recipes.

`llxprt-env create NAME --config FILE` takes the same choices from a JSON file, given by
absolute path, that only you can write:

```json
{"version": 1, "runtime": "docker", "layers": ["rust"],
 "mounts": ["/srv/demo:/workspace"], "grants": ["list_directory", "read_file"],
 "env": {"CARGO_BUILD_JOBS": "2"}, "network": "off"}
```

On Podman Machine (macOS), bind sources must be visible inside the machine. A checkout
on an external volume may not be, and `create` then fails with `statfs ... no such file
or directory`. Move the checkout or add the volume to the machine.

### Shell, builds and dependencies

Shell execution needs both the `run_shell_command` grant and `--allow-shell` on each
turn. A shell can do anything its guest account can, whatever other grants you chose.
An `rw` bind changes host files immediately, including Git hooks and build scripts, so
review them before running anything on the host.

```sh
llxprt-env create rust-test --layer rust --network on --mount "$PWD:/workspace:rw" \
  --env CARGO_BUILD_JOBS=2 --grant run_shell_command
llxprt-env start rust-test
llxprt-code-rs --profile PROFILE --session rust1 --cwd "$PWD" --container rust-test \
  --allow-shell -p 'Run cargo test and report the result.'
llxprt-env usage rust-test
llxprt-env stop rust-test
llxprt-env start rust-test
llxprt-code-rs --profile PROFILE --session rust1 --cwd "$PWD" --container rust-test \
  --allow-shell -p 'Run exactly one shell command: `cargo test --offline`.'
llxprt-code-rs verify --session rust1
```

Python and Node projects use the same commands with their layers:

```sh
llxprt-env create py-test --layer python --mount "$PWD:/workspace:rw" \
  --grant run_shell_command
llxprt-env create js-test --runtime podman --layer node --mount "$PWD:/workspace:rw" \
  --grant run_shell_command
```

With the Rust layer, `/deps/cargo` holds the Cargo home and `/build/target` the build
output, and both survive `stop` and `start`. The `python` layer keeps its pip cache under
`/deps/pip` and bytecode under `/build/pycache`. The `node` layer keeps its npm cache
under `/deps/npm` and resolves modules from `/deps/node_modules`.

Cargo's `--offline` does not turn guest networking off. Use `--network off` (the
default) for that. A dependency missing from the cache then fails inside the guest, and
nothing is fetched on the host.

## Diagnose a failed turn

A turn prints one JSON object. Check the exit status and `error.code`: 2 usage, 3
configuration, 4 session, 5 model, 6 turn. `llxprt-env` exits 0 on success, 1 on an
operational failure and 2 on a usage error.

| `error.code` | Exit | What to do |
| --- | --- | --- |
| `container-attach` | 3 | Run `llxprt-env inspect NAME`. Start a stopped environment. If the message names a missing helper, reinstall all three binaries together. For image, worker or protocol drift, save what you need and create a new environment. |
| `container-busy` | 3 | Another invocation holds the environment. Wait, or use another environment and session. |
| `container-quarantined` | 3 | An earlier attach did not confirm that the guest stopped. Read the transcript, then run `llxprt-env stop NAME`. |
| `container-mismatch` | 4 | Use the session's original environment, or start a new session. |
| `container-interrupted` | 6 | The channel to the worker was lost. Treat the effects of the last call as unknown. |

Attach failures happen before the first model request, so no tool has run. After
`container-interrupted`, or after you interrupt a turn, a command may have changed files
before it died. Look before you retry:

```sh
llxprt-code-rs transcript --session rust1 --json
llxprt-code-rs verify --session rust1
llxprt-env inspect rust-test
llxprt-env stop rust-test
```

`stop` clears quarantine only when the engine confirms the container stopped. See
[interrupted workers](interrupted-workers.md) for the transcript fields. The agent does
not rerun a tool on its own, and it never falls back to running it on the host.

## Upgrade and remove

An environment keeps the worker it was created with. Before attachment, `llxprt-env`
compares the installed worker's SHA-256 with the registry and the running container's
build label. A missing or different worker stops the turn before the model request.
Older Podman records may contain only `unix://local`, which does not identify which
Podman Machine owns the environment. The current helper refuses to attach such a record
when Podman selects a machine. It does not change the selected connection, rewrite the
record or remove a container or volume. Native Linux Podman can continue using the local
`unix://local` endpoint.

Before upgrading an installation that created Podman environments, keep its binaries
available and use that matching older installation to inspect each environment. Save any
needed files from the container and its private volumes, and verify the saved copies
before stopping it. Use the old prefix explicitly rather than whichever helper is first
on `PATH`:

```sh
OLD="$HOME/opt/llxprt-container-old/bin"
"$OLD/llxprt-env" inspect NAME
"$OLD/llxprt-env" stop NAME
```

Do not edit or delete the registry record or switch the Podman default connection to
make the old record appear to match. Do not run `clean` until required data is safely
saved. After installing the new binaries, recreate the environment with the new
installation and start a new session. Keep the old prefix and environment until the new
one is verified and any required data has been copied. If the matching older installation
is no longer available, do not bypass the refusal; recover or export the environment data
using Podman's normal inspection and copy tools before explicitly recreating it.

Only after the backup is verified and you choose to discard the old environment, remove it
with the matching older helper so its registry entry and private volumes are removed
explicitly:

```sh
"$OLD/llxprt-env" clean NAME --yes
```

Then create the replacement with the new helper. Do not run this cleanup if the old
container or private-volume data still needs to be retained.

Before switching prefixes, save any files you need, then `stop` and `clean` the old
environments. Recreate them with the new installation and start new sessions.

The agent checks the worker protocol before contacting the model. Protocol 2 carries
per-call output limits and shell deadlines. Environments built with protocol 1 require
recreation. Stop the old environment and save any files you need before cleaning it.

Image tags name the layer set and the full image ID, for example
`llxprt-env:python-<64 hex digits>`, and `create` never moves one to another image. An
environment created with a newer worker gets new tags and leaves older images in place.
`llxprt-env` does not remove images, so they accumulate until you remove the unused tags
with `docker rmi` or `podman rmi`.

`clean NAME --yes` removes the container, its private volumes and the registry entry.
Bind directories and their edits, images, sessions and transcript captures remain.
Cleanup cannot undo a write. Remove an installation by deleting its prefix once no
environment depends on it.

If a volume is still in use, release it and run `clean NAME` again before confirming.
The preview and retry include only the remaining volumes. Both check the local driver,
volume name, `llxprt.generation` label and engine creation timestamp against the record.
Docker timestamps have only second precision, so a networkless helper mounts the volume
read-only and checks the directory inode and birth time. Missing or changed ownership
evidence stops cleanup. Older environments without this evidence require manual
ownership verification. Do not replace volumes while cleanup runs: Docker and Podman
inspect and remove a named volume in separate operations.

The registry is `~/.config/llxprt-env/`. Do not edit or delete its record, lease or
marker files to get past an error.

## Measure container turns

The #467 turn benchmark is documented in [container-measure.md](container-measure.md).
A combined run accepts `--engine both` and one shared installed `--prefix` and
`--original-binary`. With direct shell disabled, it schedules four modes
(`original-direct`, `extracted-direct`, `docker`, `podman`) for `no-tool`, and only the
two container modes for `five-tool`. At three measured attempts by default, this is 18
samples and two omitted direct five-tool cells. Direct baselines run once and are shared
by both engine comparisons. Failed and divergent rows remain in evidence, are not
retried, and are excluded only from verified timing statistics. `--plan-only` prints
the counts and omitted cells without validating an engine or contacting a model.

The report script accepts either the combined evidence folder or the historical
Docker/Podman series folders. It carries the combined run's omitted cells into the
report, sanitizes sample rows, reports per-mode median and range for turn wall time,
summed model-round wall time and summed tool wall time, and summarizes lifecycle
cleanup outcomes. It does not report p95 for fewer than 20 verified observations.
Existing v2 evidence and its historical summaries are retained unchanged.

The selected 24 Qwen measurements and their sanitized summary are in
[issue-467-qwen-summary.md](issue-467-qwen-summary.md), with compact raw timing rows in
[issue-467-qwen-raw.json](issue-467-qwen-raw.json). The 18 paired-container rows and six
sandbox rows are separate cohorts. The sandbox controls allowed the relay port while
denial of the upstream port was checked; they are not equivalent to the container relay
path. Per-tool wall telemetry is omitted for the sandbox rows because it was not captured.
The report also omits unavailable memory, attach/lease and process-launch metrics.
Reproduce the export into a new path using the command in the summary, then compare it
with the tracked JSON. The report contains measured numbers only, not source transcripts
or private evidence.

The benchmark is opt-in and makes real model requests and, for the five-tool workload,
enables shell execution in a disposable fixture. Model/provider wait is part of each
turn's measured wall time, while CLI model-round telemetry is recorded separately; this
does not isolate container overhead. Do not use `--run` to validate the scripts.
Use `--plan-only` and the reporting script against captured evidence for non-live checks.

## Recheck an installation

Install into `docker-prefix` and `podman-prefix` under the same directory. Use a
new evidence directory outside your checkout. The following command makes live
model requests and enables networking in a separate guest to fetch a Rust dependency.
It stores private streams, command exits and artifact hashes in the evidence directory.

```sh
scripts/container-operator.py --run --local-auth --profile qwen4-dell1 \
  --prefixes "$HOME/opt/container-builds" --evidence "$HOME/operator-check-1"
```

`qwen4-dell1` is the only accepted profile, and `--profile` remains required; the
script does not select a fallback profile. The Dell serves about 8 tokens per second,
so positive operator model turns allow a 900-second turn deadline and 1800-second
process wait. Cleanup and negative attach checks retain their existing deadlines.

The agent lists a read-only project, reads its README and answers a second
question supplied on stdin. After cleanup the first turn must replay, and a
different prompt must fail to attach. The Rust check runs fixed commands in a
disposable guest. It fetches
`itoa`, restarts the guest and runs `cargo test --locked --offline`. A fresh guest
with networking off must report the missing dependency. These commands do not
measure model-driven build performance. See [measurement limits](container-measure.md).

For live budget and shell checks, use a second private evidence directory. This
run allows model-selected shell commands only in disposable, network-off guests.
It records each producer exit separately. A different tool sequence or extra
round fails the batching check even if the turn exits successfully.
The two missing-permission cases and the empty grant set use explicit one-command
missions. They must exit 6 before dispatch, with no tool events or journaled calls.

```sh
python3 scripts/container-missions.py --run --local-auth --profile qwen4-dell1 \
  --prefixes "$HOME/opt/container-builds" --evidence "$HOME/mission-check-1"
```
