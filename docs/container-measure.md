# Container turn measurement

`scripts/container-measure.py` compares real CLI turns with a local provider. It
requires an explicit `--profile` (`qwen4-dell1` or `glimmer-mi300x`) and mandatory
`--local-auth`; it never falls back to another profile or auth mode. A measurement uses
one warmup and `--samples` recorded samples per direct/container no-tool workload and
one container five-tool workload. `--samples` accepts integers from 1 through 30 and
defaults to 1. Every turn gets a unique session, and the five-tool fixture is reset
before each turn. Model calls are serial. Direct five-tool execution is unavailable
because the workload includes `run_shell_command`, and enabling it would allow
model-controlled commands on the host.

The fixture must be a dedicated disposable directory with a regular `README.md`. Use a
private temp directory that the local engine can mount, not a checkout with valuable
files. The output path must be new and separate. Path components containing symlinks
are rejected, and the driver writes only its known regular fixture files. Direct turns
use the supplied fixture; container turns use a separate private sibling fixture that
the driver creates from only `README.md` and removes afterward. Guest edits therefore
cannot affect the direct fixture. The guest network is off, isolation must be verified,
and the environment name is unique to the run. Cleanup runs only for the environment
created by that invocation.

## Preflight and live run

Preflight checks the installed binary checksums, engine and CLI startup. It does not
create an environment or contact a provider.

```sh
scripts/container-measure.py \
  --prefix "$HOME/opt/llxprt-container" \
  --engine docker \
  --fixture "$PRIVATE_TEMP_FIXTURE" \
  --output "$PRIVATE_EVIDENCE_DIR" \
  --profile qwen4-dell1 --local-auth --preflight-only
```

For a live series, add `--samples 30` and replace `--preflight-only` with `--run`. Use
the matching engine-specific installed prefix, and choose a separate fixture and output
path for Podman. `glimmer-mi300x` is available as an explicit profile option but was
not used for the measurements described below.

## What counts

The JSON CLI envelope provides `telemetry.turn_wall_ms`, per-model-call
`telemetry.rounds[].wall_ms`, and `telemetry.tools[].wall_ms`. The driver also parses
emitted tool events. A no-tool sample is verified only when the envelope reports zero
tool calls and the event stream contains no calls or results. A five-tool sample is
verified only when the emitted calls and results are successful and ordered exactly as
`list_directory`, `read_file`, `search_file_content`, `replace`, `run_shell_command`,
and the envelope's per-tool timing records match. A zero process exit by itself is not
a successful workload outcome.

Only successful, verified outcomes with valid turn timing appear in
`verified_outcomes_by_mode`. Each workload and mode reports its valid count, median,
nearest-rank p95, individual turn times, phase and model-round telemetry, and per-tool
telemetry. No-tool container/direct deltas are paired by sample index and reported only
when both corresponding samples are valid. Provider divergences are retained separately
in `provider-divergences.jsonl` and excluded from comparable statistics. The runner
prints one progress line per recorded sample. Provider endpoint failures stop the run
early; failures and divergences encountered before that point remain in sample records
and private stdout/stderr captures. `samples.jsonl`, `warmups.jsonl`, `lifecycle.jsonl`,
`provider-divergences.jsonl` and private captures are preserved under the output
directory. Captures may contain workspace content and provider output.

## Qwen series

The completed series used `qwen4-dell1 --local-auth` and the installed prefixes under
`tmp/llxprt-evidence/issue467/v2/{podman,docker}-prefix`. Each engine was run serially in
batches of at most four samples, with a fresh disposable README-only fixture in the host
temp directory for each batch. The batch evidence, including separate warmups, sample
records, streams, lifecycle records, and summaries, is under
`tmp/llxprt-evidence/issue467/v2/{podman,docker}-series`. The combined verified-count,
median and nearest-rank p95 report is `tmp/llxprt-evidence/issue467/v2/qwen-series-summary.json`.
The earlier attempt under `tmp/llxprt-evidence/qwen-dell/series` is preserved.

Each engine completed 30 full samples per workload. Docker had 30 verified direct and
container no-tool outcomes, and 30 verified container five-tool outcomes. Its turn-wall
median/p95 were 1,613/9,073 ms for direct no-tool, 2,956/10,441 ms for container
no-tool, and 57,802/114,511 ms for container five-tool. Podman had 28 verified direct
no-tool, 27 verified container no-tool, and 30 verified container five-tool outcomes.
Its median/p95 were 1,615/3,995 ms for direct no-tool, 4,254/11,810 ms for container
no-tool, and 52,608.5/98,848 ms for container five-tool. Invalid outcomes are excluded
from these statistics. There were two direct and three Podman no-tool divergences; all
had a zero process exit but failed outcome verification. Docker had no divergences.
Direct five-tool execution remains disabled because it would permit model-controlled
host shell execution. These measurements do not establish a general performance ranking.

Podman's batch 06 was interrupted by the shell execution ceiling. It contains one
complete sample index and two no-tool records from the next index, but is excluded as a
whole from the 30-sample aggregate. Its evidence remains separately at
`podman-series/batch-06` and it has no completed lifecycle record. No leftover
`measure-*` Podman environment was present after the interruption. The interrupted
batch's host fixture was removed manually after confirming it contained only the test
README. All eight completed Podman and Docker batch environments recorded successful
stop and clean operations (8/8 each), with no lifecycle failures. The runner removed
each temporary guest fixture on exit; the other host fixtures were managed by
temporary-directory cleanup.

The CLI does not expose separate lease/attach timing, provider wait split, framed byte
counts, helper launch counts, host RSS or guest memory.
