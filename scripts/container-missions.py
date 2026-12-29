#!/usr/bin/env python3
"""Collect live model evidence for container tool budgets, grants, and batching."""

import argparse
import hashlib
import json
import os
import secrets
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

MODEL_TURN_TIME = "900s"
MODEL_TURN_TIMEOUT = 1800
DENIALS = {"shell-not-granted", "host-shell-not-authorized", "no-grants"}
TOOLS = ("list_directory", "read_file", "search_file_content", "replace",
         "run_shell_command", "write_file")


class MissionError(Exception):
    pass


class ModelDivergence(MissionError):
    pass


def invoke(argv, dest, label, *, expected=0, timeout=600):
    try:
        result = subprocess.run(argv, capture_output=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        save(dest, label, b"", str(error).encode())
        raise MissionError(f"{label} could not complete: {error}") from error
    save(dest, label, result.stdout, result.stderr)
    (dest / f"{label}.status").write_text(f"{result.returncode}\n")
    if result.returncode != expected:
        raise MissionError(f"{label} exited {result.returncode}; see captured streams")
    return result.stdout


def save(dest, label, stdout, stderr):
    for suffix, data in (("stdout", stdout), ("stderr", stderr)):
        path = dest / f"{label}.{suffix}"
        path.write_bytes(data)
        os.chmod(path, 0o600)


def write_private(path, data):
    path.write_text(data, encoding="utf-8")
    os.chmod(path, 0o600)


def inspect(env, name, dest, label):
    state = json.loads(invoke([str(env), "inspect", name], dest, label))
    if state.get("network") != "off" or state.get("isolation") != "verified":
        raise MissionError("guest did not verify network-off isolation")
    return state


def live_turn(agent, env, engine, output, name, fixture, grants, label, prompt,
              *, profile, budget, allow_shell):
    created = False
    try:
        create = [str(env), "create", name, "--runtime", engine, "--mount",
                  f"{fixture}:/workspace:rw"]
        if label == "rust-cargo-offline-model":
            create += ["--layer", "rust"]
        for grant in grants:
            create.extend(["--grant", grant])
        positive = label not in DENIALS
        invoke(create, output, f"{label}-create")
        created = True
        invoke([str(env), "start", name], output, f"{label}-start")
        state = inspect(env, name, output, f"{label}-inspect")
        worker = env.with_name("llxprt-code-rs-tools")
        binds = [m for m in state["mounts"] if m["kind"] == "bind"]
        if (state["runtime"] != engine or not state["observed_running"]
                or state["worker_build"] != hashlib.sha256(worker.read_bytes()).hexdigest()
                or sorted(state["grants"]) != sorted(grants) or len(binds) != 1
                or binds[0]["dest"] != "/workspace" or binds[0]["mode"] != "rw"
                or binds[0]["source"] != str(fixture)):
            raise MissionError("installed worker, grants or mount mismatch")
        argv = [str(agent), "--profile", profile, "--local-auth", "--session", name,
                "--cwd", str(fixture), "--emit", "all",
                "--turn-time", MODEL_TURN_TIME if positive else "180s"]
        argv += ["--container", name]
        if allow_shell:
            argv.append("--allow-shell")
        argv += ["--max-tool-calls", str(budget)]
        raw = invoke(argv + ["-p", prompt], output, f"{label}-turn",
                     expected=6 if label in DENIALS else 0,
                     timeout=MODEL_TURN_TIMEOUT if positive else 600)
        result = json.loads(raw)
        if result.get("session_state_version") != 19:
            raise MissionError("opened guest journal not identified as format 19")
        transcript = invoke([str(agent), "transcript", "--session", name,
                             "--turn", "1", "--json"], output, f"{label}-transcript")
        turn = json.loads(transcript)["turns"][0]
        calls = [call for r in turn["rounds"] for call in r["calls"]]
        events = [json.loads(line) for line in (output / f"{label}-turn.stderr").read_bytes().splitlines()
                  if line.startswith(b"{")]
        ids = [c["id"] for c in calls]
        if len(set(ids)) != len(ids) or any([e["id"] for e in events if e["type"] == kind] != ids
                                             for kind in ("tool_call", "tool_result")):
            raise MissionError("live and durable tool IDs differ or repeat")
        if label in DENIALS:
            error = result.get("error", {})
            if (error.get("code") != "one-command-refused" or calls
                    or error.get("terminal_outcome") != "one-command-refused"):
                raise MissionError("expected a typed refusal with zero calls")
        elif (result.get("status") != "ok" or result.get("replayed") is not False
              or result["tool_calls"] != sum(not c["refused"] for c in calls)
              or turn["summary"] != result["summary"]):
            raise MissionError("live envelope and journal disagree")
        invoke([str(agent), "verify", "--session", name], output, f"{label}-verify")
        return result, calls, events
    finally:
        if created:
            invoke([str(env), "stop", name], output, f"{label}-stop")
            invoke([str(env), "clean", name, "--yes"], output, f"{label}-clean")


def regular_bytes(path):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise MissionError("guest fixture is not a regular file")
        return stream.read(64)


def assert_scenario(label, result, calls, events, fixture):
    expected = {
        "budget-four": TOOLS,
        "unlimited-sixth": TOOLS,
        "batch-three-requests-five-calls": TOOLS[:5],
        "rust-cargo-offline-model": ("run_shell_command",),
    }.get(label, ())
    if tuple(c["name"] for c in calls) != expected:
        raise ModelDivergence("unexpected tool sequence")
    if label == "budget-four":
        # Refused calls retain their IDs and results, but do not consume budget.
        if (result["tool_calls"] != 4 or not result["summary"].strip()
                or [r["tool_calls"] for r in result["telemetry"]["rounds"]] != [4, 0]
                or [t["exit_class"] for t in result["telemetry"]["tools"]]
                != ["ok"] * 4 + ["budget-refused"] * 2
                or [e["refused"] for e in events if e["type"] == "tool_result"]
                != [False] * 4 + [True] * 2
                or any(c["ok"] or not c["refused"] or "tool-call budget exhausted" not in c["result"]
                       for c in calls[4:])):
            raise MissionError("four-call prefix or refused suffix did not match")
        calls = calls[:4]
    if any(not c["ok"] or c["refused"] for c in calls):
        raise MissionError("tool failed or was refused")
    if label not in DENIALS and result["budget_exhausted"] != (label == "budget-four"):
        raise MissionError("wrong budget exhaustion marker")
    if regular_bytes(fixture / "note") != (b"blue\n" if "replace" in expected else b"red\n"):
        raise MissionError("unexpected note contents")
    sixth = fixture / "sixth.txt"
    if label == "unlimited-sixth":
        if regular_bytes(sixth) != b"sixth":
            raise ModelDivergence("sixth write differed")
    elif os.path.lexists(sixth):
        raise MissionError("unexpected sixth write")
    if label == "rust-cargo-offline-model":
        if (json.loads(calls[0]["args"])["command"] != "cargo test --offline"
                or "1 passed; 0 failed" not in calls[0]["result"]):
            raise MissionError("guest test success missing from journal")
    if label == "batch-three-requests-five-calls":
        if ([r["tool_calls"] for r in result["telemetry"]["rounds"]] != [3, 2, 0]
                or calls[-1]["result"].splitlines()[:1] != ["blue"]
                or result["summary"].strip() != "blue"
                or not any(e["type"] == "assistant_text" and e["text"].strip() == "blue" for e in events)):
            raise ModelDivergence("expected three rounds [3, 2, 0], blue shell result and blue final text")


def run_engine(engine, prefix, output, profile):
    output.mkdir(mode=0o700)
    env, agent = prefix / "bin/llxprt-env", prefix / "bin/llxprt-code-rs"
    results, failures, divergences = [], [], []
    denial = "Run exactly one shell command: `cat note`"
    six = ("Use two batches of three tool calls each. In the first batch call list_directory '.', "
           "read_file 'note', then search_file_content for 'red'. In the second batch call "
           "replace red with blue in note, run_shell_command `cat note`, then write_file "
           "'sixth.txt' with exactly 'sixth' and no newline. Keep that order.")
    # Each scenario gets a private, newly-created fixture. No project checkout is mounted.
    for label, budget, host_shell, prompt, grants in (
        ("budget-four", 4, True,
         "Send all six tool calls in a SINGLE assistant response, not across rounds. They execute "
         "sequentially. In this order: list_directory '.', read_file 'note', search_file_content for 'red' "
         "in '.', replace red with blue in note, run_shell_command 'cat note', write_file 'sixth.txt' "
         "with content 'sixth'. Then summarize.", TOOLS),
        ("unlimited-sixth", -1, True, six, TOOLS),
        ("shell-not-granted", -1, True, denial, ("read_file",)),
        ("host-shell-not-authorized", -1, False, denial, TOOLS),
        ("no-grants", -1, True, denial, ()),
        ("batch-three-requests-five-calls", -1, True,
         "Use two tool-call batches: first call list_directory '.', read_file 'note', and "
         "search_file_content for 'red' together. In the second batch call replace red with "
         "blue in note and run_shell_command `cat note` together. Then answer only blue.", TOOLS),
        ("rust-cargo-offline-model", -1, True,
         "Run exactly one shell command: `cargo test --offline`", ("run_shell_command",)),
    ):
        name = f"i465-{engine[:1]}-{label[:12]}-{secrets.token_hex(3)}"
        try:
            with tempfile.TemporaryDirectory(prefix="llxprt-issue465-") as temp:
                fixture = Path(temp).resolve()
                write_private(fixture / "note", "red\n")
                if label == "rust-cargo-offline-model":
                    (fixture / "src").mkdir()
                    write_private(fixture / "Cargo.toml",
                                  '[package]\nname="issue465_guest"\nversion="0.1.0"\nedition="2021"\n')
                    write_private(fixture / "src/lib.rs", "#[test] fn guest_test() { assert_eq!(2 + 2, 4); }\n")
                result, calls, events = live_turn(agent, env, engine, output, name, fixture,
                    grants, label, prompt, profile=profile, budget=budget, allow_shell=host_shell)
                row = {"scenario": label, "engine": engine, "budget": budget,
                       "host_shell_authorized": host_shell, "grants": grants,
                       "calls": [c["name"] for c in calls],
                       "rounds": [r["tool_calls"] for r in (result.get("telemetry") or {}).get("rounds", [])],
                       "outcome": result.get("error", {}).get("code", result["status"])}
                try:
                    assert_scenario(label, result, calls, events, fixture)
                except ModelDivergence as error:
                    divergence = {"scenario": label, "engine": engine, "details": str(error)}
                    divergences.append(divergence)
                    row["model_divergence"] = divergence["details"]
                results.append(row)
        except (MissionError, OSError, ValueError, json.JSONDecodeError) as error:
            failure = {"scenario": label, "engine": engine, "error": str(error)}
            failures.append(failure)
            (output / f"{label}.failure.json").write_text(json.dumps(failure, indent=2) + "\n")
            os.chmod(output / f"{label}.failure.json", 0o600)
    (output / "producer-status.json").write_text(json.dumps({"engine": engine,
        "attempted": 7, "completed": len(results), "failures": failures,
        "model_divergences": divergences}, indent=2) + "\n")
    os.chmod(output / "producer-status.json", 0o600)
    return results, failures, divergences


def validate_batch_evidence(missions, *, expected_profile):
    label = "batch-three-requests-five-calls"
    expected_names = list(TOOLS[:5])
    sources = (("docker", missions / "qwen-docker/missions", missions / "qwen-docker/summary.json"),
               ("podman", missions / "qwen-paired/podman", missions / "qwen-paired/podman.json"))
    for engine, directory, _ in sources:
        result = json.loads((directory / f"{label}-turn.stdout").read_text())
        transcript_doc = json.loads((directory / f"{label}-transcript.stdout").read_text())
        transcript = transcript_doc["turns"][0]
        calls = [call for round_ in transcript["rounds"] for call in round_["calls"]]
        events = [json.loads(line) for line in (directory / f"{label}-turn.stderr").read_text().splitlines()
                  if line.startswith("{")]
        outbound = [event for event in events if event["type"] == "tool_call"]
        returned = [event for event in events if event["type"] == "tool_result"]
        ids = [call["id"] for call in calls]
        if ([len(round_["calls"]) for round_ in transcript["rounds"]] != [3, 2, 0]
                or [call["name"] for call in calls] != expected_names
                or len(set(ids)) != 5
                or [event["id"] for event in outbound] != ids
                or [event["id"] for event in returned] != ids
                or [event["name"] for event in outbound] != expected_names):
            raise MissionError(f"{engine}: outbound IDs or transcript batches differ")
        if (any(json.loads(call["args"]) != (json.loads(event["args"])
                                              if isinstance(event["args"], str) else event["args"])
                for call, event in zip(calls, outbound))
                or any((call["ok"], call["refused"], call["result"])
                       != (event["ok"], event["refused"], event["result"])
                       for call, event in zip(calls, returned))):
            raise MissionError(f"{engine}: outbound arguments or result projections differ")
        if (result.get("session_state_version") != 18 or result.get("status") != "ok"
                or result.get("replayed") is not False or result.get("tool_calls") != 5
                or [round_["tool_calls"] for round_ in result["telemetry"]["rounds"]] != [3, 2, 0]
                or transcript["summary"].strip() != "blue"
                or result.get("summary", "").strip() != "blue"
                or not any(event["type"] == "assistant_text" and event["text"].strip() == "blue"
                           for event in events)):
            raise MissionError(f"{engine}: result projection or successful outcome differs")
        if (any(not call["ok"] or call["refused"] for call in calls)
                or calls[3]["name"] != "replace" or calls[4]["name"] != "run_shell_command"
                or calls[4]["result"].strip() != "blue"):
            raise MissionError(f"{engine}: tool effects or outcomes differ")
        if result.get("terminal_outcome") not in (None, "wrap_up"):
            raise MissionError(f"{engine}: terminal outcome differs")
        for command in ("turn", "transcript", "verify"):
            status = (directory / f"{label}-{command}.status").read_text().strip()
            if status != "0":
                raise MissionError(f"{engine}: {command} command did not succeed")
    for engine, directory, summary_path in sources:
        summary = json.loads(summary_path.read_text())
        profile = summary.get("status", {}).get("profile", summary.get("profile"))
        if profile != expected_profile:
            raise MissionError(f"{engine}: evidence profile mismatch")
        row = next(row for row in summary["rows"]
                   if row["scenario"] == "batch-three-requests-five-calls")
        if row.get("rounds") != [3, 2, 0] or row.get("outcome") != "ok":
            raise MissionError(f"{engine} aggregate does not record the successful batch")
    return 2


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="store_true")
    parser.add_argument("--local-auth", action="store_true")
    parser.add_argument("--prefixes", type=Path)
    parser.add_argument("--evidence", type=Path)
    parser.add_argument("--validate-production-evidence", type=Path)
    parser.add_argument("--profile", choices=("qwen4-dell1",))
    args = parser.parse_args()
    if args.validate_production_evidence is not None:
        if args.profile != "qwen4-dell1":
            parser.error("production evidence validation requires --profile qwen4-dell1")
        count = validate_batch_evidence(args.validate_production_evidence.resolve(strict=True),
                                        expected_profile=args.profile)
        print(f"validated {count} real Qwen4-dell1 [3, 2, 0] production runs")
        return 0
    if not args.run or not args.local_auth or args.prefixes is None or args.evidence is None or args.profile is None:
        parser.error("live runs require --run --local-auth --prefixes --evidence and --profile")
    base = args.prefixes.resolve(strict=True)
    evidence = args.evidence.absolute()
    if evidence.exists() or evidence.is_symlink():
        parser.error(f"evidence path already exists: {evidence}")
    evidence.mkdir(mode=0o700, parents=True)
    aggregate = {"profile": args.profile, "local_auth": True, "engines": {},
                 "failures": [], "model_divergences": []}
    # Deliberately serial: do not overlap Docker and Podman provider traffic.
    for engine in ("docker", "podman"):
        output = evidence / engine
        try:
            rows, failures, divergences = run_engine(engine, base / f"{engine}-prefix", output, args.profile)
            aggregate["engines"][engine] = rows
            aggregate["failures"].extend(failures)
            aggregate["model_divergences"].extend(divergences)
        except (MissionError, OSError) as error:
            failure = {"engine": engine, "error": str(error)}
            aggregate["failures"].append(failure)
            output.mkdir(mode=0o700, exist_ok=True)
            (output / "producer-status.json").write_text(json.dumps(failure, indent=2) + "\n")
    target = evidence / "aggregate.json"
    target.write_text(json.dumps(aggregate, indent=2) + "\n")
    os.chmod(target, 0o600)
    print(f"evidence: {evidence}")
    print(f"completed scenarios: {sum(map(len, aggregate['engines'].values()))}; "
          f"infrastructure failures: {len(aggregate['failures'])}; "
          f"model divergences: {len(aggregate['model_divergences'])}")
    return 1 if aggregate["failures"] or aggregate["model_divergences"] else 0


if __name__ == "__main__":
    sys.exit(main())
