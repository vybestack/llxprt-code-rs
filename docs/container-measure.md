# Container turn measurement

`scripts/container-measure.py` compares real CLI turns with a local provider. It
requires an explicit `--profile` (`qwen4-dell1` or `glimmer-mi300x`) and mandatory
`--local-auth`; it never falls back to another profile or auth mode. A measurement uses
one warmup and three recorded attempts by default for each scheduled direct/container
no-tool workload and each container five-tool workload. `--samples` accepts integers
from 1 through 30; set it explicitly to change the number of recorded attempts. Every
turn gets a unique session, and the five-tool fixture is reset before each turn. Model
calls are serial. Direct five-tool execution is omitted by default because it includes
`run_shell_command`, which would allow model-controlled commands on the host. Use
`--skip-direct-shell` to state that default explicitly. `--allow-direct-shell` opts in
to those direct five-tool turns and carries that host-command risk.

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

For a live series, `--run` replaces `--preflight-only`; the default is three recorded
attempts per scheduled mode/workload after one warmup. Add `--samples 30` for thirty
recorded attempts, or use `--samples 1` for one attempt. Use the matching engine-specific
installed prefix, and choose a separate fixture and output path for Podman.
`--allow-direct-shell` enables direct five-tool turns and permits model-selected commands
on the host. `--skip-direct-shell` explicitly keeps those turns omitted.
`glimmer-mi300x` is an explicit option, but was not used for the measurements below.

## Recorded evidence and interpretation

The retained Issue #467 Qwen export contains 24 real turns from
`tmp/llxprt-evidence/issue467/restart-c264db00/overflow`. Its explicit source list is
`scripts/issue-467-qwen-sources.json`; the report exporter does not discover cohorts by
matching dated directory names. It checks normalized arguments, unique call IDs,
call/result order where captured, successful tool telemetry, the final shell effect,
turn status, paired-run binary IDs, and container lifecycle records. It rejects a
manifest that does not resolve to 24 unique selected samples. The corresponding
content-limited records are retained in [issue-467-qwen-raw.json](issue-467-qwen-raw.json),
and the descriptive distributions are in [issue-467-qwen-summary.md](issue-467-qwen-summary.md).

Recreate the export at a new path with:

```sh
scripts/container-measure-report.py \
  --evidence tmp/llxprt-evidence/issue467/restart-c264db00/overflow \
  --output /tmp/issue-467-qwen-report.json
```

The five-tool verifier checks the five normalized requests in order, including replacement
of the complete `before measurement-token` line with `after measurement-token`. It confirms
unique call IDs and matching result IDs when the capture includes tool-result events. For
captures that retain only call events, it checks the successful CLI envelope, tool
telemetry and final shell-effect summary instead. The tracked report contains measured
binary IDs for paired container/direct records and lifecycle outcomes. Sandbox runs
remain a separate descriptive cohort, not a container comparison.

Turn wall time includes provider wait and prompt/output variation. It does not isolate
container, helper, or sandbox overhead. Sandbox records export their captured turn wall time, individual model-round wall times,
and each captured tool's wall-time telemetry; missing source telemetry remains unavailable
rather than being replaced with estimates. Host peak RSS, guest memory, attach/lease
timing, control-frame bytes and worker/helper launch counts were not measured in the
retained model-turn cohorts. The separate `container-five-calls.py --measure-output`
harness measures helper RSS, live engine-reported guest memory, frame bytes, launch
counts and lifecycle timings without making model calls.
