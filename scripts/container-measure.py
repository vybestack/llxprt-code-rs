#!/usr/bin/env python3
"""Measure real direct and container turns against an explicitly selected local profile."""

import argparse
import hashlib
import json
import os
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROFILES = ("qwen4-dell1", "glimmer-mi300x")
TOOLS = ("list_directory", "read_file", "search_file_content", "replace", "run_shell_command")
BINS = ("llxprt-code-rs", "llxprt-env", "llxprt-code-rs-tools")


class MeasureError(Exception):
    pass


def run(argv, *, env=None, cwd=None, timeout=300):
    started = time.perf_counter()
    try:
        result = subprocess.run(argv, env=env, cwd=cwd, capture_output=True,
                                text=True, check=False, timeout=timeout)
    except (OSError, subprocess.TimeoutExpired) as error:
        return None, time.perf_counter() - started, str(error)
    return result, time.perf_counter() - started, None


def private_write(path, text):
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC
    if hasattr(os, "O_NOFOLLOW"):
        flags |= os.O_NOFOLLOW
    fd = os.open(path, flags, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as output:
        output.write(text)


def check_preflight(args):
    prefix = args.prefix.resolve(strict=True)
    fixture = args.fixture.resolve(strict=True)
    output = args.output.resolve()
    if not prefix.is_dir() or not fixture.is_dir():
        raise MeasureError("--prefix and --fixture must be directories")
    if output.exists() or output.is_symlink():
        raise MeasureError(f"output already exists: {output}")
    if output == fixture or fixture in output.parents or output in fixture.parents:
        raise MeasureError("output must be separate from the measured fixture")
    for component in (args.prefix, args.fixture, args.output):
        current = Path(component.anchor)
        for part in component.parts[1:]:
            current /= part
            if current.is_symlink():
                raise MeasureError(f"symlink path component is not permitted: {current}")
    binaries = {name: prefix / "bin" / name for name in BINS}
    for name, path in binaries.items():
        if not path.is_file() or not os.access(path, os.X_OK):
            raise MeasureError(f"missing executable: {path}")
    if not (prefix / "share/llxprt-code-rs/SHA256SUMS").is_file():
        raise MeasureError("installed SHA256SUMS is missing")
    if not (fixture / "README.md").is_file() or (fixture / "README.md").is_symlink():
        raise MeasureError("fixture must contain a regular README.md")
    validate_install(prefix, binaries)
    engine = shutil.which(args.engine)
    if engine is None:
        raise MeasureError(f"{args.engine} is not on PATH")
    probe, _, error = run([engine, "info"], timeout=15)
    if error or probe.returncode != 0:
        raise MeasureError(f"{args.engine} engine is unavailable: {error or probe.stderr.strip()}")
    cli, _, error = run([str(binaries["llxprt-code-rs"]), "--help"], timeout=15)
    if error or cli.returncode != 0:
        raise MeasureError(f"installed CLI startup check failed: {error or cli.stderr.strip()}")
    return prefix, fixture, output, binaries, engine


def validate_install(prefix, binaries):
    sums = {}
    for line in (prefix / "share/llxprt-code-rs/SHA256SUMS").read_text().splitlines():
        digest, relative = line.split(maxsplit=1)
        sums[relative.lstrip("*")] = digest
    for name in BINS:
        digest = hashlib.sha256(binaries[name].read_bytes()).hexdigest()
        if sums.get(f"bin/{name}") != digest:
            raise MeasureError(f"installed binary checksum mismatch: {name}")


def emit_jsonl(path, rows):
    with path.open("x", encoding="utf-8") as output:
        os.chmod(path, 0o600)
        for row in rows:
            output.write(json.dumps(row, sort_keys=True) + "\n")


def append_jsonl(path, row):
    with path.open("a", encoding="utf-8") as output:
        os.chmod(path, 0o600)
        output.write(json.dumps(row, sort_keys=True) + "\n")


def percentile95(values):
    ordered = sorted(values)
    return ordered[max(0, (95 * len(ordered) + 99) // 100 - 1)]


def endpoint_failure(row):
    if row["launch_error"] or row["exit_code"] is None:
        return True
    text = (row.get("error") or "").lower()
    return any(marker in text for marker in ("connection refused", "connection reset",
        "failed to connect", "could not resolve", "name or service not known",
        "timed out", "timeout", "endpoint unavailable", "service unavailable"))


def cli_turn(binary, fixture, session, prompt, profile, container=None):
    argv = [str(binary), "--profile", profile, "--local-auth", "--session", session,
            "--cwd", str(fixture), "--emit", "all"]
    if container:
        argv += ["--container", container, "--allow-shell"]
    argv += ["-p", prompt]
    result, elapsed, launch_error = run(argv, cwd=fixture, timeout=600)
    stdout = result.stdout if result else ""
    stderr = result.stderr if result else ""
    envelope = None
    for line in stdout.splitlines():
        try:
            candidate = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(candidate, dict) and isinstance(candidate.get("telemetry"), dict):
            envelope = candidate
    event_rows = []
    for line in stderr.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if event.get("type") in ("tool_call", "tool_result"):
            event_rows.append(event)
    calls = [event.get("name") for event in event_rows if event.get("type") == "tool_call"]
    results = [event for event in event_rows if event.get("type") == "tool_result"]
    telemetry = envelope.get("telemetry", {}) if envelope else {}
    tool_timings = telemetry.get("tools", [])
    verified_calls = (calls == list(TOOLS) and len(results) == len(TOOLS) and
                      all(event.get("ok") is True and event.get("refused") is False for event in results) and
                      [tool.get("name") for tool in tool_timings] == list(TOOLS) and
                      all(tool.get("exit_class") == "ok" and isinstance(tool.get("wall_ms"), int)
                          for tool in tool_timings))
    no_tool = not calls and not results and envelope is not None and envelope.get("tool_calls") == 0
    if calls:
        verified = verified_calls
    else:
        verified = no_tool
    rounds = telemetry.get("rounds", [])
    model_round_ms = [round_.get("wall_ms") for round_ in rounds
                      if isinstance(round_.get("wall_ms"), (int, float))]
    phases = {"model_rounds": rounds, "reported_phases": telemetry.get("phases", [])}
    return {"exit_code": result.returncode if result else None,
            "wall_seconds": elapsed, "launch_error": launch_error,
            "stdout_bytes": len(stdout.encode()), "stderr_bytes": len(stderr.encode()),
            "error": launch_error or (stderr[-2000:] if result and result.returncode else None),
            "observed_tool_sequence": calls, "verified_outcome": bool(verified),
            "turn_wall_ms": telemetry.get("turn_wall_ms"),
            "model_round_wall_ms": model_round_ms,
            "phase_telemetry": phases,
            "per_tool": tool_timings if verified_calls else [],
            "telemetry_present": envelope is not None,
            "stdout": stdout, "stderr": stderr}


def prompt_for(workload, fixture):
    if workload == "no-tool":
        return "Reply with exactly: measurement-ready"
    private_write(fixture / "measurement.txt", "before measurement-token\n")
    return ("Use each of these tools exactly once, in order: "
        "list_directory for '.', read_file for 'README.md', "
        "search_file_content for 'measurement-token' in '.', "
        "replace 'before' with 'after' in 'measurement.txt', then "
        "run_shell_command with `cat measurement.txt`. Do not do anything else.")


def run_measurement(args, context):
    prefix, fixture, output, bins, _engine = context
    output.mkdir(mode=0o700, parents=True)
    work = output / "streams"
    work.mkdir(mode=0o700)
    name = f"measure-{os.getpid()}-{time.time_ns():x}"
    env = dict(os.environ)
    env["PATH"] = str(prefix / "bin") + os.pathsep + env.get("PATH", "")
    manager = [str(bins["llxprt-env"])]
    lifecycle, samples, warmups = [], [], []
    created = False
    guest_fixture = Path(tempfile.mkdtemp(prefix="llxprt-measure-guest-", dir=fixture.parent))
    os.chmod(guest_fixture, 0o700)
    try:
        private_write(guest_fixture / "README.md", (fixture / "README.md").read_text(encoding="utf-8"))
        create, _, error = run(manager + ["create", name, "--runtime", args.engine,
            "--mount", f"{guest_fixture}:/workspace:rw", "--grant", "list_directory",
            "--grant", "read_file", "--grant", "search_file_content", "--grant", "replace",
            "--grant", "run_shell_command"], env=env)
        lifecycle.append({"stage": "create", "exit_code": create.returncode if create else None,
                          "error": error or (create.stderr[-2000:] if create and create.returncode else None)})
        if error or not create or create.returncode:
            raise MeasureError(f"environment create failed: {error or create.stderr[-2000:]}")
        created = True
        for stage, command in (("inspect-created", ["inspect", name]), ("start", ["start", name]),
                               ("inspect-running", ["inspect", name])):
            result, _, error = run(manager + command, env=env)
            lifecycle.append({"stage": stage, "exit_code": result.returncode if result else None,
                              "error": error or (result.stderr[-2000:] if result and result.returncode else None)})
            if error or not result or result.returncode:
                raise MeasureError(f"environment {stage} failed: {error or result.stderr[-2000:]}")
            if stage.startswith("inspect"):
                state = json.loads(result.stdout)
                if state.get("network") != "off" or state.get("isolation") != "verified":
                    raise MeasureError("environment preflight rejected network/isolation state")
                if stage == "inspect-running" and state.get("observed_running") is not True:
                    raise MeasureError("environment is not observed running")

        modes = (("direct", None, "no-tool"), (args.engine, name, "no-tool"),
                 (args.engine, name, "five-tool"))
        for mode, container, workload in modes:
            turn_fixture = guest_fixture if container else fixture
            row = cli_turn(bins["llxprt-code-rs"], turn_fixture, f"{name}-warm-{mode}-{workload}",
                           prompt_for(workload, turn_fixture), args.profile, container)
            row.update({"mode": mode, "workload": workload})
            for stream in ("stdout", "stderr"):
                path = work / f"warmup-{mode}-{workload}.{stream}"
                private_write(path, row.pop(stream))
                row[f"{stream}_file"] = str(path.relative_to(output))
            warmups.append(row)
        emit_jsonl(output / "warmups.jsonl", warmups)

        private_write(output / "samples.jsonl", "")
        private_write(output / "provider-divergences.jsonl", "")
        for sample in range(args.samples):
            for mode, container, workload in modes:
                turn_fixture = guest_fixture if container else fixture
                row = cli_turn(bins["llxprt-code-rs"], turn_fixture,
                               f"{name}-sample-{sample:02d}-{mode}-{workload}",
                               prompt_for(workload, turn_fixture), args.profile, container)
                row.update({"sample": sample, "mode": mode, "workload": workload})
                for stream in ("stdout", "stderr"):
                    path = work / f"sample-{sample:02d}-{mode}-{workload}.{stream}"
                    private_write(path, row.pop(stream))
                    row[f"{stream}_file"] = str(path.relative_to(output))
                samples.append(row)
                append_jsonl(output / "samples.jsonl", row)
                if not row["verified_outcome"]:
                    append_jsonl(output / "provider-divergences.jsonl", row)
                print(f"sample {sample + 1}/{args.samples}: {mode}/{workload} "
                      f"exit={row['exit_code']} verified={str(row['verified_outcome']).lower()}",
                      flush=True)
                if endpoint_failure(row):
                    raise MeasureError(f"provider endpoint failure during sample {sample} "
                                       f"{mode}/{workload}; partial evidence retained")

        divergences = [r for r in samples if not r["verified_outcome"]]
        comparable = {}
        for workload in ("no-tool", "five-tool"):
            comparable[workload] = {}
            for mode in ("direct", args.engine):
                eligible = [r for r in samples if r["mode"] == mode and r["workload"] == workload and
                            r["exit_code"] == 0 and r["verified_outcome"] and
                            isinstance(r["turn_wall_ms"], (int, float))]
                times = [r["turn_wall_ms"] for r in eligible]
                comparable[workload][mode] = {"verified_count": len(eligible),
                    "turn_wall_ms": times,
                    "median_turn_wall_ms": statistics.median(times) if times else None,
                    "p95_turn_wall_ms": percentile95(times) if times else None,
                    "model_round_wall_ms": [r["model_round_wall_ms"] for r in eligible],
                    "phase_telemetry": [r["phase_telemetry"] for r in eligible],
                    "per_tool": [r["per_tool"] for r in eligible]}
        direct_by_sample = {r["sample"]: r["turn_wall_ms"] for r in samples
                            if r["mode"] == "direct" and r["workload"] == "no-tool" and
                            r["exit_code"] == 0 and r["verified_outcome"] and
                            isinstance(r["turn_wall_ms"], (int, float))}
        container_by_sample = {r["sample"]: r["turn_wall_ms"] for r in samples
                               if r["mode"] == args.engine and r["workload"] == "no-tool" and
                               r["exit_code"] == 0 and r["verified_outcome"] and
                               isinstance(r["turn_wall_ms"], (int, float))}
        pairs = [{"sample": index,
                  "container_minus_direct_ms": container_by_sample[index] - direct_by_sample[index]}
                 for index in sorted(direct_by_sample.keys() & container_by_sample.keys())]
        report = {"profile": args.profile, "local_auth": True, "engine": args.engine,
                  "warmups_per_mode_workload": 1, "samples_per_mode_workload": args.samples,
                  "samples": samples, "verified_outcomes_by_mode": comparable,
                  "paired_no_tool_container_minus_direct_ms": pairs,
                  "unavailable": {"direct five-tool": "disabled to avoid model-controlled host shell execution",
                    "lease/attach timing and provider wait split": "not exposed by the CLI envelope",
                    "framed bytes, helper launches, host RSS, guest memory": "not exposed by the CLI envelope"}}
        (output / "summary.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        os.chmod(output / "summary.json", 0o600)
    finally:
        if created:
            for stage, command in (("stop", ["stop", name]), ("clean", ["clean", name, "--yes"])):
                result, _, error = run(manager + command, env=env)
                lifecycle.append({"stage": stage, "exit_code": result.returncode if result else None,
                                  "error": error or (result.stderr[-2000:] if result and result.returncode else None)})
        if output.exists():
            emit_jsonl(output / "lifecycle.jsonl", lifecycle)
        shutil.rmtree(guest_fixture)


def parser():
    result = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    result.add_argument("--prefix", required=True, type=Path)
    result.add_argument("--engine", required=True, choices=("docker", "podman"))
    result.add_argument("--fixture", required=True, type=Path)
    result.add_argument("--output", required=True, type=Path)
    result.add_argument("--profile", required=True, choices=PROFILES)
    result.add_argument("--samples", type=int, choices=range(1, 31), default=1)
    result.add_argument("--local-auth", action="store_true", required=True)
    action = result.add_mutually_exclusive_group(required=True)
    action.add_argument("--preflight-only", action="store_true")
    action.add_argument("--run", action="store_true")
    return result


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        context = check_preflight(args)
        print(f"preflight passed: profile={args.profile} local-auth=yes engine={args.engine}")
        if args.preflight_only:
            print("no model request or environment creation performed")
            return 0
        run_measurement(args, context)
        print(f"measurement complete: {args.output.resolve()}")
        return 0
    except (MeasureError, OSError, ValueError, json.JSONDecodeError) as error:
        print(f"measurement blocked: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
