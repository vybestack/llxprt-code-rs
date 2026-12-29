#!/usr/bin/env python3
"""Measure real direct and container turns against an explicitly selected local profile."""

import argparse
import hashlib
import json
import os
import secrets
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

PROFILES = ("qwen4-dell1",)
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
    if args.original_binary is not None:
        original = args.original_binary.resolve(strict=True)
        if not original.is_file() or not os.access(original, os.X_OK):
            raise MeasureError(f"original baseline is not an executable regular file: {original}")
        original_hash = hashlib.sha256(original.read_bytes()).digest()
        extracted_hash = hashlib.sha256(binaries["llxprt-code-rs"].read_bytes()).digest()
        if original_hash == extracted_hash:
            raise MeasureError("original baseline must not be the extracted installed CLI binary")
        baseline, _, error = run([str(original), "--help"], timeout=15)
        if error or baseline.returncode != 0:
            raise MeasureError(f"original baseline startup check failed: {error or baseline.stderr.strip()}")
        baseline_help = baseline.stdout + baseline.stderr
        if "--localoauth" not in baseline_help or "--local-auth" in baseline_help:
            raise MeasureError("original baseline does not expose the expected historical --localoauth option")
        legacy_probe, _, error = run([str(original), "--localoauth", "--help"], timeout=15)
        if error or legacy_probe.returncode != 0:
            raise MeasureError("original baseline rejected --localoauth")
        alias_probe, _, error = run([str(original), "--local-auth", "--help"], timeout=15)
        if error or alias_probe is None or alias_probe.returncode == 0:
            raise MeasureError("could not verify that original baseline rejects --local-auth")
    engines = {}
    for engine_name in (("docker", "podman") if args.engine == "both" else (args.engine,)):
        engine = shutil.which(engine_name)
        if engine is None:
            raise MeasureError(f"{engine_name} is not on PATH")
        probe, _, error = run([engine, "info"], timeout=15)
        if error or probe.returncode != 0:
            raise MeasureError(f"{engine_name} engine is unavailable: {error or probe.stderr.strip()}")
        engines[engine_name] = engine
    cli, _, error = run([str(binaries["llxprt-code-rs"]), "--help"], timeout=15)
    if error or cli.returncode != 0:
        raise MeasureError(f"installed CLI startup check failed: {error or cli.stderr.strip()}")
    current_probe, _, error = run([str(binaries["llxprt-code-rs"]), "--local-auth", "--help"], timeout=15)
    if error or current_probe.returncode != 0:
        raise MeasureError("installed CLI rejected required --local-auth spelling")
    return prefix, fixture, output, binaries, engines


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


def cli_turn(binary, fixture, session, prompt, profile, workload, container=None,
             allow_shell=False, auth_flag="--local-auth"):
    argv = [str(binary), "--profile", profile, auth_flag, "--session", session,
            "--cwd", str(fixture), "--emit", "all"]
    if container:
        argv += ["--container", container]
    if allow_shell:
        argv += ["--allow-shell"]
    argv += ["-p", prompt]
    result, elapsed, launch_error = run(argv, cwd=fixture, timeout=600)
    stdout = result.stdout if result else ""
    stderr = result.stderr if result else ""
    envelopes = []
    for line in stdout.splitlines():
        try:
            candidate = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(candidate, dict) and "status" in candidate:
            envelopes.append(candidate)
    envelope = envelopes[-1] if len(envelopes) == 1 else None
    event_rows = []
    for line in stderr.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict) and event.get("type") in ("tool_call", "tool_result"):
            event_rows.append(event)
    calls = [event for event in event_rows if event.get("type") == "tool_call"]
    results = [event for event in event_rows if event.get("type") == "tool_result"]
    names = [event.get("name") for event in calls]
    expected_arguments = (
        {"path": "."},
        {"path": "README.md"},
        {"path": ".", "pattern": "measurement-token"},
        {"new_string": "after measurement-token", "old_string": "before measurement-token", "path": "measurement.txt"},
        {"command": "cat measurement.txt"},
    )
    try:
        normalized_arguments = [json.loads(event["args"]) for event in calls]
    except (KeyError, TypeError, json.JSONDecodeError):
        normalized_arguments = []
    telemetry = envelope.get("telemetry", {}) if envelope else {}
    telemetry = telemetry if isinstance(telemetry, dict) else {}
    tool_timings = telemetry.get("tools", [])
    tool_timings = tool_timings if isinstance(tool_timings, list) else None
    call_ids = [event.get("id") for event in calls]
    result_ids = [event.get("id") for event in results]
    successful_terminal = (result is not None and result.returncode == 0 and envelope is not None and
                           envelope.get("status") == "ok" and envelope.get("session_id") == session and
                           isinstance(envelope.get("turn"), int) and not isinstance(envelope["turn"], bool) and
                           envelope["turn"] > 0 and envelope.get("terminal_outcome") in (None, "wrap_up"))
    try:
        final_content_ok = ((fixture / "measurement.txt").read_text(encoding="utf-8") ==
                           "after measurement-token\n")
    except (OSError, UnicodeError):
        final_content_ok = False
    turn_events_match = all(event.get("turn") == envelope.get("turn") for event in event_rows) if envelope else False
    shell_result_ok = (len(results) == len(TOOLS) and
                       isinstance(results[-1].get("result"), str) and
                       results[-1]["result"].startswith("after measurement-token\n"))
    verified_calls = (successful_terminal and names == list(TOOLS) and
                      normalized_arguments == list(expected_arguments) and shell_result_ok and
                      len(results) == len(TOOLS) and
                      all(isinstance(call_id, str) and call_id for call_id in call_ids) and
                      len(set(call_ids)) == len(TOOLS) and result_ids == call_ids and turn_events_match and
                      envelope.get("tool_calls") == len(TOOLS) and
                      all(event.get("ok") is True and event.get("refused") is False for event in results) and
                      all(isinstance(tool, dict) and tool.get("exit_class") == "ok" and
                          isinstance(tool.get("wall_ms"), int) and
                          not isinstance(tool.get("wall_ms"), bool) and tool["wall_ms"] >= 0
                          for tool in tool_timings) and
                      [tool.get("name") for tool in tool_timings] == list(TOOLS) and final_content_ok)
    no_tool = (successful_terminal and not calls and not results and
               envelope.get("tool_calls") == 0 and tool_timings == [] and
               envelope.get("summary") == "measurement-ready")
    verified = verified_calls if workload == "five-tool" else no_tool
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
        "replace the full line 'before measurement-token' with 'after measurement-token' in 'measurement.txt', then "
        "run_shell_command with `cat measurement.txt`. Do not do anything else.")


def direct_turn(binary, source_fixture, session, workload, profile, auth_flag="--local-auth"):
    isolated = Path(tempfile.mkdtemp(prefix="llxprt-measure-direct-",
                                     dir=source_fixture.parent))
    os.chmod(isolated, 0o700)
    try:
        private_write(isolated / "README.md",
                      (source_fixture / "README.md").read_text(encoding="utf-8"))
        return cli_turn(binary, isolated, session, prompt_for(workload, isolated), profile,
                        workload, allow_shell=workload == "five-tool", auth_flag=auth_flag)
    finally:
        shutil.rmtree(isolated)


def reset_measurement_fixture(fixture, source_fixture):
    for entry in fixture.iterdir():
        if entry.is_dir() and not entry.is_symlink():
            shutil.rmtree(entry)
        else:
            entry.unlink()
    private_write(fixture / "README.md",
                  (source_fixture / "README.md").read_text(encoding="utf-8"))


def run_measurement(args, context):
    prefix, fixture, output, bins, engines = context
    original_binary = args.original_binary.resolve() if args.original_binary else None
    output.mkdir(mode=0o700, parents=True)
    work = output / "streams"
    work.mkdir(mode=0o700)
    run_id = secrets.token_hex(16)
    next_session = 0

    def session_id():
        nonlocal next_session
        value = f"measure-{run_id}-{next_session:x}"
        next_session += 1
        return value

    env = dict(os.environ)
    env["PATH"] = str(prefix / "bin") + os.pathsep + env.get("PATH", "")
    manager = [str(bins["llxprt-env"])]
    lifecycle, samples, warmups = [], [], []
    created = {}
    guest_fixtures = {}
    names = {engine: f"measure-{run_id[:12]}-{engine}" for engine in engines}
    try:
        for engine in engines:
            guest_fixture = Path(tempfile.mkdtemp(prefix=f"llxprt-measure-{engine}-", dir=fixture.parent))
            os.chmod(guest_fixture, 0o700)
            guest_fixtures[engine] = guest_fixture
            private_write(guest_fixture / "README.md", (fixture / "README.md").read_text(encoding="utf-8"))
            name = names[engine]
            create, _, error = run(manager + ["create", name, "--runtime", engine,
                "--mount", f"{guest_fixture}:/workspace:rw", "--grant", "list_directory",
                "--grant", "read_file", "--grant", "search_file_content", "--grant", "replace",
                "--grant", "run_shell_command"], env=env)
            lifecycle.append({"engine": engine, "stage": "create",
                              "exit_code": create.returncode if create else None,
                              "error": error or (create.stderr[-2000:] if create and create.returncode else None)})
            if error or not create or create.returncode:
                raise MeasureError(f"{engine} environment create failed: {error or create.stderr[-2000:]}")
            created[engine] = True
            for stage, command in (("inspect-created", ["inspect", name]), ("start", ["start", name]),
                                   ("inspect-running", ["inspect", name])):
                result, _, error = run(manager + command, env=env)
                lifecycle.append({"engine": engine, "stage": stage,
                                  "exit_code": result.returncode if result else None,
                                  "error": error or (result.stderr[-2000:] if result and result.returncode else None)})
                if error or not result or result.returncode:
                    raise MeasureError(f"{engine} environment {stage} failed: {error or result.stderr[-2000:]}")
                if stage.startswith("inspect"):
                    state = json.loads(result.stdout)
                    if state.get("network") != "off" or state.get("isolation") != "verified":
                        raise MeasureError(f"{engine} environment preflight rejected network/isolation state")
                    if stage == "inspect-running" and state.get("observed_running") is not True:
                        raise MeasureError(f"{engine} environment is not observed running")

        direct_modes = [("extracted-direct", bins["llxprt-code-rs"])]
        if original_binary is not None:
            direct_modes.insert(0, ("original-direct", original_binary))
        mode_binaries = [(mode, binary, None) for mode, binary in direct_modes]
        mode_binaries.extend((engine, bins["llxprt-code-rs"], names[engine])
                             for engine in engines)
        modes, omitted = schedule_workloads(mode_binaries, args.allow_direct_shell)
        for mode, binary, container, workload in modes:
            if container:
                guest_fixture = guest_fixtures[mode]
                reset_measurement_fixture(guest_fixture, fixture)
                row = cli_turn(binary, guest_fixture, session_id(),
                               prompt_for(workload, guest_fixture), args.profile, workload, container,
                               allow_shell=workload == "five-tool")
            else:
                row = direct_turn(binary, fixture, session_id(), workload, args.profile,
                                  auth_flag="--localoauth" if mode == "original-direct" else "--local-auth")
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
            for mode, binary, container, workload in modes:
                if container:
                    guest_fixture = guest_fixtures[mode]
                    reset_measurement_fixture(guest_fixture, fixture)
                    row = cli_turn(binary, guest_fixture, session_id(),
                                   prompt_for(workload, guest_fixture), args.profile, workload, container,
                                   allow_shell=workload == "five-tool")
                else:
                    row = direct_turn(binary, fixture, session_id(), workload, args.profile,
                                      auth_flag="--localoauth" if mode == "original-direct" else "--local-auth")
                row.update({"sample": sample, "mode": mode, "workload": workload,
                            "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest()})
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

        comparable = {}
        observed_modes = sorted({row["mode"] for row in samples})
        for workload in ("no-tool", "five-tool"):
            comparable[workload] = {}
            for mode in observed_modes:
                eligible = [r for r in samples if r["mode"] == mode and r["workload"] == workload and
                            r["exit_code"] == 0 and r["verified_outcome"] and
                            isinstance(r["turn_wall_ms"], (int, float))]
                times = [r["turn_wall_ms"] for r in eligible]
                summary = {"row_count": sum(r["mode"] == mode and r["workload"] == workload
                                             for r in samples),
                    "verified_count": len(eligible),
                    "turn_wall_ms": times,
                    "median_turn_wall_ms": statistics.median(times) if times else None,
                    "range_turn_wall_ms": [min(times), max(times)] if times else None,
                    "model_round_wall_ms": [r["model_round_wall_ms"] for r in eligible],
                    "phase_telemetry": [r["phase_telemetry"] for r in eligible],
                    "per_tool": [r["per_tool"] for r in eligible]}
                if len(times) >= 20:
                    summary["p95_turn_wall_ms"] = percentile95(times)
                comparable[workload][mode] = summary
        by_sample = {(row["sample"], row["mode"]): row["turn_wall_ms"] for row in samples
                     if row["workload"] == "no-tool" and row["exit_code"] == 0 and
                     row["verified_outcome"] and isinstance(row["turn_wall_ms"], (int, float))}
        pairs = {}
        for baseline in ("original-direct", "extracted-direct"):
            for engine in engines:
                matched = [{"sample": sample, "container_minus_baseline_ms":
                            by_sample[(sample, engine)] - by_sample[(sample, baseline)]}
                           for sample in range(args.samples)
                           if (sample, engine) in by_sample and (sample, baseline) in by_sample]
                if matched:
                    pairs[f"{engine}-vs-{baseline}"] = matched
        report = {"profile": args.profile, "local_auth": True, "engine": args.engine,
                  "warmups_per_mode_workload": 1, "samples_per_mode_workload": args.samples,
                  "samples": samples, "verified_outcomes_by_mode": comparable,
                  "omitted": omitted,
                  "paired_no_tool_container_minus_direct_ms": pairs,
                  "unavailable": ({"original-direct": "not run because --original-binary was not supplied"}
                    if original_binary is None else {}) | {
                    "lease/attach timing and provider wait split": "not exposed by the CLI envelope",
                    "framed bytes, helper launches, host RSS, guest memory": "not exposed by the CLI envelope"}}
        (output / "summary.json").write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        os.chmod(output / "summary.json", 0o600)
    finally:
        cleanup_failures = []
        for engine in created:
            for stage, command in (("stop", ["stop", names[engine]]),
                                   ("clean", ["clean", names[engine], "--yes"])):
                result, _, error = run(manager + command, env=env)
                failure = error or (result.stderr[-2000:] if result and result.returncode else None)
                lifecycle.append({"engine": engine, "stage": stage,
                                  "exit_code": result.returncode if result else None,
                                  "error": failure})
                if failure:
                    cleanup_failures.append(f"{engine} {stage}: {failure}")
        if output.exists():
            emit_jsonl(output / "lifecycle.jsonl", lifecycle)
        for guest_fixture in guest_fixtures.values():
            shutil.rmtree(guest_fixture)
        if cleanup_failures:
            raise MeasureError("environment cleanup failed: " + "; ".join(cleanup_failures))


def schedule_workloads(mode_binaries, allow_direct_shell):
    modes = []
    omitted = []
    for mode, binary, container in mode_binaries:
        for workload in ("no-tool", "five-tool"):
            if workload == "five-tool" and container is None and not allow_direct_shell:
                omitted.append({"mode": mode, "workload": workload,
                                "reason": "direct shell disabled"})
                continue
            modes.append((mode, binary, container, workload))
    return modes, omitted


def parser():
    result = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    result.add_argument("--prefix", type=Path)
    result.add_argument("--engine", required=True, choices=("docker", "podman", "both"))
    result.add_argument("--fixture", type=Path)
    result.add_argument("--output", type=Path)
    result.add_argument("--profile", choices=PROFILES)
    result.add_argument("--original-binary", type=Path,
                        help="executable for the original-direct baseline")
    shell_mode = result.add_mutually_exclusive_group()
    shell_mode.add_argument("--allow-direct-shell", action="store_true",
                            help="include direct five-tool turns, which allow model-selected shell")
    shell_mode.add_argument("--skip-direct-shell", action="store_true",
                            help="omit direct five-tool turns while keeping both container workloads")
    result.add_argument("--samples", type=int, choices=range(1, 31), default=3)
    result.add_argument("--plan-only", action="store_true",
                        help="print scheduled counts without checking engines or making model requests")
    result.add_argument("--local-auth", action="store_true", required=True)
    action = result.add_mutually_exclusive_group(required=False)
    action.add_argument("--preflight-only", action="store_true")
    action.add_argument("--run", action="store_true")
    return result


def main(argv=None):
    args = parser().parse_args(argv)
    if args.plan_only:
        engines = ("docker", "podman") if args.engine == "both" else (args.engine,)
        direct_modes = (("original-direct", "extracted-direct") if args.original_binary
                        else ("extracted-direct",))
        mode_binaries = [(mode, None, None) for mode in direct_modes]
        mode_binaries.extend((engine, None, engine) for engine in engines)
        schedule, omitted = schedule_workloads(mode_binaries, args.allow_direct_shell)
        print(json.dumps({"warmups": len(schedule),
                          "samples": len(schedule) * args.samples,
                          "samples_per_mode_workload": args.samples,
                          "modes": list(dict.fromkeys(item[0] for item in schedule)),
                          "workloads": list(dict.fromkeys(item[3] for item in schedule)),
                          "scheduled_mode_workloads": [{"mode": mode, "workload": workload}
                                                       for mode, _, _, workload in schedule],
                          "omitted": omitted,
                          "direct_runs_shared_across_engines": True}, indent=2))
        return 0
    if args.prefix is None or args.fixture is None or args.output is None or args.profile is None:
        parser().error("--prefix, --fixture, --output and --profile are required outside --plan-only")
    if args.preflight_only == args.run:
        parser().error("choose exactly one of --preflight-only or --run")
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
