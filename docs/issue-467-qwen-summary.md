# Issue #467 Qwen measurements

This report uses 24 successful measured turns from the retained evidence: 18 paired container/direct rows (three repetitions per scheduled cell) and six measured five-tool turns from the later macOS-sandbox cohorts. Warmups are excluded. Earlier sandbox cohorts are excluded. The content-free rows and derived distributions are in [issue-467-qwen-raw.json](issue-467-qwen-raw.json).

## Paired container run

Values are median and observed range in milliseconds. Each cell has three verified turns.

| Workload / mode | Turn wall | Model-round total | Tool wall |
| --- | ---: | ---: | ---: |
| No-tool / original direct | 5,948 (5,930–5,982) | 5,942 (5,925–5,976) | n/a |
| No-tool / extracted direct | 5,747 (5,743–5,938) | 5,742 (5,738–5,933) | n/a |
| No-tool / Docker | 6,633 (6,323–10,180) | 6,312 (6,008–9,889) | n/a |
| No-tool / Podman | 7,317 (6,621–7,852) | 6,429 (5,961–7,077) | n/a |
| Five-tool / Docker | 115,036 (60,696–160,659) | 114,398 (59,978–160,015) | 238 (227–298) |
| Five-tool / Podman | 46,858 (46,315–51,223) | 45,949 (45,474–50,368) | 151 (148–157) |

The direct no-tool rows are shared baselines, not a direct five-tool control. The five-tool workload exercised the five configured tools in the disposable fixture, including shell in the container. The source metadata identifies the profile as `qwen4-dell1` with local auth and both engines.

## macOS sandbox five-tool runs

These six turns are reported by their two cohorts instead of being combined with the container run. The real-warmup cohort has two measured turns per mode; the continuation cohort has one. “Sandbox original” and “sandbox extracted” are distinct from the Docker and Podman modes above.

| Cohort / mode | Turn wall (ms) | Model-round total (ms) | Tool wall |
| --- | ---: | ---: | ---: |
| Real-warmup cohort / sandbox original (n=2) | 93,867.5 (83,095–104,640) | 70,255.5 (55,490–85,021) | 7,683.5 (2,013–13,354) |
| Real-warmup cohort / sandbox extracted (n=2) | 115,260.5 (79,237–151,284) | 93,542.5 (50,452–136,633) | 5,396.5 (448–10,345) |
| Continuation cohort / sandbox original (n=1) | 127,323 | 66,349 | 8,309 |
| Continuation cohort / sandbox extracted (n=1) | 79,220 | 40,333 | 711 |

The macOS sandbox records are not container measurements. Their control records show a sandbox runner with relay-port connectivity allowed and upstream-port connectivity denied. The paired container series records a local-auth Qwen profile. This difference in execution path means the cohorts should not be pooled or interpreted as a container-versus-sandbox experiment. Provider wait is included in turn wall time in both cases; model-round totals are separate CLI telemetry.

## Reproduction and limits

Run the report exporter against the retained evidence directory:

```sh
scripts/container-measure-report.py \
  --evidence tmp/llxprt-evidence/issue467/restart-c264db00/overflow \
  --output /tmp/issue-467-qwen-report.json
```

Choose a new output path when rerunning the exporter, then compare its JSON with the tracked `docs/issue-467-qwen-raw.json`. The explicit list of 24 selected records is `scripts/issue-467-qwen-sources.json`; unlisted earlier sandbox cohorts are not selected. The verifier validates normalized five-tool arguments, call identities and lifecycle, shell effect evidence, paired binary IDs, and container lifecycle. The export omits prompts, transcripts, paths, streams and credentials. It retains binary IDs to identify the measured paired binaries.

Tool-wall telemetry is available for the paired container records and all six sandbox records. The exported rows retain each sandbox tool's `wall_ms` value as well as the per-turn sum; values are CLI telemetry, not an isolated sandbox-overhead measurement. Host peak RSS, guest memory, attach/lease phase time, control-frame bytes and worker/helper launch counts were not measured in the selected records. No p95 is reported for these small groups. Turn wall time includes provider wait and model/prompt variation, so these data do not isolate container overhead. The sandbox numbers are reported descriptively and do not support claims about sandbox overhead either.
