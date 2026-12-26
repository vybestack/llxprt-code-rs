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
path for Podman. `glimmer-mi300x` is an explicit option, but was not used for the
measurements below.

## Recorded evidence and interpretation

The captured series used installed release binaries under
`tmp/llxprt-evidence/issue467/v2/{podman,docker}-prefix` and only
`qwen4-dell1 --local-auth`. Batches are in `tmp/llxprt-evidence/issue467/v2/{podman,docker}-series`.
Each engine completed 30 samples for each of direct no-tool, attached no-tool, and
attached five-tool workloads. Docker verified all 30 direct and attached no-tool turns
and all 30 attached five-tool turns. Podman verified 28 direct no-tool, 27 attached
no-tool, and 30 attached five-tool turns. Two direct and three Podman no-tool rows
were outcome divergences despite exit code zero, and are excluded from statistics.

Turn-wall medians and nearest-rank p95s were:

| Engine/workload | Verified | Median (ms) | p95 (ms) |
| --- | ---: | ---: | ---: |
| Docker direct no-tool | 30 | 1,613 | 9,073 |
| Docker attached no-tool | 30 | 2,956 | 10,441 |
| Docker attached five-tool | 30 | 57,802 | 114,511 |
| Podman direct no-tool | 28 | 1,615 | 3,995 |
| Podman attached no-tool | 27 | 4,254 | 11,810 |
| Podman attached five-tool | 30 | 52,608.5 | 98,848 |

These are real inference turns, not an isolated measure of attach cost. The turn includes
provider wait and varying prompt/output work. Do not interpret attached-minus-direct
turn time as container or helper overhead, and do not compare the five-tool workload to
a direct five-tool control. The latter remains disabled to avoid model-directed host
shell execution. Batch summaries and raw records are preserved in the v2 evidence.
The v2 series summary is `tmp/llxprt-evidence/issue467/v2/qwen-series-summary.json`.

The content-free export `scripts/container-measure-report.py` reads only timing,
outcome and sample-index fields from the sanitized `samples.jsonl` rows. It excludes
prompts, paths, stream contents, tool arguments/results, secrets and provider error text.
Run it against the v2 evidence to create the phase-484 export:

```sh
scripts/container-measure-report.py \
  --evidence tmp/llxprt-evidence/issue467/v2 \
  --output tmp/llxprt-evidence/issue467/phase484/sanitized-timings.json
```

Its paired no-tool values pair verified direct and attached rows by batch and sample
index. This preserves the recorded serial order, not a randomized or contemporaneous
pair. The pair delta remains an inference-turn difference, not isolated overhead. The
export records that limitation and unavailable metrics explicitly.

The CLI envelope exposes turn-wall, model-round and tool wall times. It does not expose
separate lease/attach timing, provider wait split, control-frame bytes, host peak RSS,
guest memory, or worker/helper launch counts. Those values are unavailable for the
captured v2 runs. Existing raw output captures are not safe to publish because provider
output can contain arbitrary text; the phase-484 export contains no such content. No
synthetic values or mocked inference comparisons are used.
