#!/usr/bin/env python3
"""Create a content-free #467 timing report from captured Docker/Podman rows."""

import argparse
import json
import statistics
from pathlib import Path

FIELDS = ("sample", "mode", "workload", "exit_code", "verified_outcome", "wall_seconds",
          "turn_wall_ms", "model_round_wall_ms", "per_tool", "binary_sha256")
ENGINES = ("docker", "podman")
WORKLOADS = ("no-tool", "five-tool")
TOOLS = ("list_directory", "read_file", "search_file_content", "replace", "run_shell_command")
SOURCE_MANIFEST = Path(__file__).with_name("issue-467-qwen-sources.json")


def verify_five_tool_record(record, stderr, stdout=""):
    events = []
    for line in stderr.splitlines():
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(event, dict) and event.get("type") in ("tool_call", "tool_result"):
            events.append(event)
    calls_seen = [event for event in events if event.get("type") == "tool_call"]
    results = [event for event in events if event.get("type") == "tool_result"]
    calls = record.get("observed_tool_sequence")
    if not isinstance(calls, list) or len(calls) != len(TOOLS):
        raise ValueError("five-tool record does not contain exactly five observed calls")
    if len(calls_seen) != len(TOOLS) or len(results) != len(TOOLS):
        raise ValueError("five-tool stderr does not contain five call and result events")
    expected = (
        ("list_directory", {"path": "."}),
        ("read_file", {"path": "README.md"}),
        ("search_file_content", {"path": ".", "pattern": "measurement-token"}),
        ("replace", {"new_string": "after", "old_string": "before", "path": "measurement.txt"}),
        ("run_shell_command", {"command": "cat measurement.txt"}),
    )
    ids = []
    for call, (name, arguments) in zip(calls, expected):
        try:
            actual = json.loads(call["args"])
        except (KeyError, TypeError, json.JSONDecodeError) as error:
            raise ValueError("malformed five-tool arguments") from error
        allowed = [arguments]
        if name == "replace":
            allowed.append({"new_string": "after measurement-token",
                            "old_string": "before measurement-token", "path": "measurement.txt"})
        if call.get("name") != name or actual not in allowed:
            raise ValueError(f"unexpected normalized arguments for {name}")
        call_id = call.get("id")
        if not isinstance(call_id, str) or not call_id:
            raise ValueError(f"invalid call identity for {name}")
        ids.append(call_id)
    if len(set(ids)) != len(TOOLS):
        raise ValueError("five-tool call IDs are not unique")
    if [event.get("id") for event in calls_seen] != ids:
        raise ValueError("tool call IDs do not match the observed sequence")
    if [event.get("id") for event in results] != ids or any(
            result.get("ok") is not True or result.get("refused") is not False for result in results):
        raise ValueError("tool result lifecycle or IDs do not match")
    shell_effect = (isinstance(results[-1].get("result"), str) and
                    results[-1]["result"].startswith("after measurement-token\n"))
    if not shell_effect:
        raise ValueError("shell result does not verify the file effect")
    if record.get("exit_code") != 0 or record.get("launch_error") is not None or record.get("verified_outcome") is not True:
        raise ValueError("five-tool turn did not finish successfully")
    return ids


def source_records(root):
    manifest = json.loads(SOURCE_MANIFEST.read_text(encoding="utf-8"))
    records = []
    seen = set()
    for source in manifest["sources"]:
        path = root / source["path"]
        entries = read_jsonl(path) if path.suffix == ".jsonl" else [json.loads(path.read_text(encoding="utf-8"))]
        for entry in entries:
            if any(entry.get(field) != value for field, value in source.get("where", {}).items()):
                continue
            sample = source.get("sample", entry.get("sample"))
            if sample is None and path.stem.startswith("sample-"):
                sample = int(path.stem.split("-", 2)[1])
            entry["sample"] = sample
            key = (source["cohort"], source["mode"], sample, entry.get("workload"))
            if key in seen:
                raise ValueError(f"duplicate source sample: {key}")
            seen.add(key)
            stderr = entry.get("stderr", "")
            stdout = entry.get("stdout", "")
            if "stderr_file" in entry:
                stderr = (path.parent / entry["stderr_file"]).read_text(encoding="utf-8")
            if "stdout_file" in entry:
                stdout = (path.parent / entry["stdout_file"]).read_text(encoding="utf-8")
            if source.get("workload") == "five-tool":
                ids = verify_five_tool_record(entry, stderr, stdout)
                if source.get("binary_id") and entry.get("binary_sha256") != source["binary_id"]:
                    raise ValueError("sample binary ID does not match source manifest")
                if source["cohort"].startswith("sandbox-"):
                    envelope = json.loads(stdout)
                    telemetry = envelope["telemetry"]
                    entry["turn_wall_ms"] = telemetry["turn_wall_ms"]
                    entry["model_round_wall_ms"] = [round_["wall_ms"]
                                                     for round_ in telemetry["rounds"]]
                    entry["per_tool"] = telemetry["tools"]
                entry["verified_call_ids"] = ids
            records.append((source, entry))
    if len(records) != 24 or len(seen) != 24:
        raise ValueError(f"manifest must select 24 unique samples, selected {len(seen)}")
    return records


def read_jsonl(path):
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line]


def sanitized_row(row, *, engine, batch):
    return {field: row.get(field) for field in FIELDS} | {"engine": engine, "batch": batch}


def read_rows(root):
    rows = []
    combined = root / "samples.jsonl"
    if combined.is_file() and (root / "summary.json").is_file():
        for row in read_jsonl(combined):
            mode = row.get("mode")
            owners = ENGINES if mode in ("original-direct", "extracted-direct") else (mode,)
            for engine in owners:
                if engine in ENGINES:
                    rows.append(sanitized_row(row, engine=engine, batch=root.name))
        return rows

    for engine in ENGINES:
        batches = root / f"{engine}-series"
        for batch in sorted(batches.glob("batch-*")):
            path = batch / "samples.jsonl"
            if not path.is_file() or not (batch / "summary.json").is_file():
                continue
            for row in read_jsonl(path):
                rows.append(sanitized_row(row, engine=engine, batch=batch.name))
    return rows


def numeric(value):
    return isinstance(value, (int, float)) and not isinstance(value, bool)


def distribution(values):
    return {"count": len(values),
            "median": statistics.median(values) if values else None,
            "range": [min(values), max(values)] if values else None}


def summarize(rows):
    results = {}
    for engine in ENGINES:
        engine_rows = [row for row in rows if row["engine"] == engine]
        result = {}
        modes = sorted({row["mode"] for row in engine_rows})
        for workload in WORKLOADS:
            result[workload] = {}
            for mode in modes:
                cell = [row for row in engine_rows if row["mode"] == mode and
                        row["workload"] == workload]
                valid = [row for row in cell if row["exit_code"] == 0 and
                         row["verified_outcome"] is True and numeric(row["turn_wall_ms"])]
                turns = [row["turn_wall_ms"] for row in valid]
                rounds = [sum(v for v in row["model_round_wall_ms"] if numeric(v))
                          for row in valid if isinstance(row["model_round_wall_ms"], list)]
                tool_times = [sum(tool["wall_ms"] for tool in row["per_tool"]
                                  if isinstance(tool, dict) and numeric(tool.get("wall_ms")))
                              for row in valid if isinstance(row["per_tool"], list)]
                cell_summary = {
                    "row_count": len(cell),
                    "verified_count": len(valid),
                    "turn_wall_ms": distribution(turns),
                    "summed_model_round_wall_ms": distribution(rounds),
                    "summed_tool_wall_ms": distribution(tool_times),
                }
                if len(turns) >= 20:
                    cell_summary["p95_nearest_rank_turn_wall_ms"] = sorted(turns)[
                        (95 * len(turns) + 99) // 100 - 1]
                result[workload][mode] = cell_summary
        by_pair = {}
        for row in engine_rows:
            if (row["workload"] == "no-tool" and row["exit_code"] == 0 and
                    row["verified_outcome"] is True and numeric(row["turn_wall_ms"])):
                by_pair[(row["batch"], row["sample"], row["mode"])] = row["turn_wall_ms"]
        paired = {}
        for baseline in ("direct", "extracted-direct", "original-direct"):
            pairs = [{"batch": batch, "sample": sample,
                      "container_minus_baseline_ms": by_pair[(batch, sample, engine)] -
                      by_pair[(batch, sample, baseline)]}
                     for batch, sample in sorted({(b, s) for b, s, _ in by_pair})
                     if (batch, sample, engine) in by_pair and
                     (batch, sample, baseline) in by_pair]
            if pairs:
                paired[baseline] = {
                    "valid_pair_count": len(pairs), "pairs": pairs,
                    "median_delta_ms": statistics.median(
                        pair["container_minus_baseline_ms"] for pair in pairs),
                    "range_delta_ms": [min(pair["container_minus_baseline_ms"] for pair in pairs),
                                       max(pair["container_minus_baseline_ms"] for pair in pairs)],
                }
        result["paired_no_tool"] = paired
        results[engine] = result
    return results


def lifecycle_outcomes(root):
    path = root / "lifecycle.jsonl"
    if not path.is_file():
        return {"available": False, "reason": "lifecycle.jsonl not present"}
    outcomes = []
    for row in read_jsonl(path):
        outcomes.append({"engine": row.get("engine"), "stage": row.get("stage"),
                         "exit_code": row.get("exit_code"),
                         "outcome": "ok" if row.get("exit_code") == 0 and not row.get("error")
                         else "failed"})
    cleanup = [row for row in outcomes if row["stage"] in ("stop", "clean")]
    return {"available": True, "stages": outcomes,
            "cleanup": {"attempt_count": len(cleanup),
                        "success_count": sum(row["outcome"] == "ok" for row in cleanup),
                        "outcomes": cleanup}}


def omitted_cells(root):
    summary = root / "summary.json"
    if not summary.is_file():
        return []
    data = json.loads(summary.read_text(encoding="utf-8"))
    return [{"mode": row.get("mode"), "workload": row.get("workload"),
             "reason": row.get("reason")}
            for row in data.get("omitted", [])]


def issue467_overflow_rows(root):
    if not (root / "paired" / "samples.jsonl").is_file():
        return None
    rows = []
    binary_ids = {}
    for source, record in source_records(root):
        binary_id = record.get("binary_sha256") or source.get("binary_id")
        if source["cohort"] == "paired-container":
            if (not isinstance(binary_id, str) or len(binary_id) != 64 or
                    any(character not in "0123456789abcdef" for character in binary_id)):
                raise ValueError("paired sample lacks a valid binary ID")
            expected = binary_ids.setdefault(source["mode"], binary_id)
            if binary_id != expected:
                raise ValueError("binary ID changed within a mode")
        rows.append({
            "cohort": source["cohort"], "sample": record["sample"],
            "mode": source["mode"], "workload": source["workload"],
            "exit_code": record["exit_code"], "verified_outcome": record["verified_outcome"],
            "binary_id": binary_id,
            "turn_wall_ms": record.get("turn_wall_ms"),
            "model_round_total_ms": sum(record.get("model_round_wall_ms", [])),
            "per_tool": record.get("per_tool", []),
            "tool_wall_ms": (sum(tool["wall_ms"] for tool in record.get("per_tool", [])
                                 if numeric(tool.get("wall_ms")))
                             if isinstance(record.get("per_tool"), list) else None),
        })
    return rows


def summarize_issue467_rows(rows):
    groups = {}
    for row in rows:
        key = (row["cohort"], row["mode"], row["workload"])
        groups.setdefault(key, []).append(row)
    return [{
        "cohort": cohort,
        "mode": mode,
        "workload": workload,
        "verified_count": sum(r["exit_code"] == 0 and r["verified_outcome"] is True for r in group),
        "turn_wall_ms": distribution([r["turn_wall_ms"] for r in group
                                       if r["exit_code"] == 0 and r["verified_outcome"] is True]),
        "model_round_total_ms": distribution([r["model_round_total_ms"] for r in group
                                               if r["exit_code"] == 0 and r["verified_outcome"] is True]),
        "tool_wall_ms": distribution([r["tool_wall_ms"] for r in group
                                       if r["exit_code"] == 0 and r["verified_outcome"] is True and
                                       numeric(r["tool_wall_ms"])]),
    } for (cohort, mode, workload), group in sorted(groups.items())]


def integrated_capture(root):
    aggregate_path = root / "missions" / "aggregate.json"
    if not aggregate_path.is_file():
        return None
    aggregate = json.loads(aggregate_path.read_text(encoding="utf-8"))
    expected = {"unlimited-sixth", "shell-not-granted", "host-shell-not-authorized",
                "no-grants", "batch-three-requests-five-calls", "rust-cargo-offline-model"}
    expected_calls = ("list_directory", "read_file", "search_file_content", "replace", "run_shell_command")
    expected_args = ({"path": "."}, {"path": "note"}, {"pattern": "red"},
                     {"new_string": "blue", "old_string": "red", "path": "note"},
                     {"command": "cat note"})
    rows = []
    for engine in ENGINES:
        scenarios = aggregate.get("engines", {}).get(engine)
        if not isinstance(scenarios, list) or {row.get("scenario") for row in scenarios} != expected:
            raise ValueError(f"integrated {engine} scenario set is incomplete")
        for scenario in scenarios:
            name = scenario["scenario"]
            directory = root / "missions" / engine
            for stage in ("create", "start", "stop", "clean"):
                status = directory / f"{name}-{stage}.status"
                if not status.is_file() or status.read_text().strip() != "0":
                    raise ValueError(f"integrated lifecycle stage failed or missing: {engine}/{name}/{stage}")
            if name == "batch-three-requests-five-calls":
                events = []
                for line in (directory / f"{name}-turn.stderr").read_text(encoding="utf-8").splitlines():
                    try:
                        event = json.loads(line)
                    except json.JSONDecodeError:
                        continue
                    if isinstance(event, dict) and event.get("type") in ("tool_call", "tool_result"):
                        events.append(event)
                calls = [event for event in events if event["type"] == "tool_call"]
                results = [event for event in events if event["type"] == "tool_result"]
                if len(calls) != 5 or len(results) != 5:
                    raise ValueError(f"integrated {engine} five-call event count is invalid")
                for event, tool, arguments in zip(calls, expected_calls, expected_args):
                    if event.get("name") != tool or json.loads(event.get("args", "null")) != arguments:
                        raise ValueError(f"integrated {engine} arguments are invalid for {tool}")
                ids = [event.get("id") for event in calls]
                if len(set(ids)) != 5 or [event.get("id") for event in results] != ids:
                    raise ValueError(f"integrated {engine} call/result lifecycle is invalid")
                if any(event.get("ok") is not True or event.get("refused") is not False for event in results):
                    raise ValueError(f"integrated {engine} tool result failed")
            rows.append({"engine": engine, "scenario": name, "outcome": scenario.get("outcome")})
    return {"profile": aggregate.get("profile"), "local_auth": aggregate.get("local_auth"),
            "scenario_count": len(rows), "scenarios": rows,
            "validated_lifecycle_stages": ["create", "start", "stop", "clean"]}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        parser.error("output must not already exist")
    integrated = integrated_capture(args.evidence)
    if integrated is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(integrated, indent=2) + "\n", encoding="utf-8")
        args.output.chmod(0o600)
        return
    overflow_rows = issue467_overflow_rows(args.evidence)
    if overflow_rows is not None:
        lifecycle = lifecycle_outcomes(args.evidence / "paired")
        if not lifecycle["available"] or any(row["outcome"] != "ok" for row in lifecycle["stages"]):
            raise ValueError("paired container lifecycle is incomplete or failed")
        report = {
            "source": "selected measured Qwen cases; content-free timing fields only",
            "sample_count": len(overflow_rows),
            "rows": overflow_rows,
            "summary": summarize_issue467_rows(overflow_rows),
            "lifecycle": lifecycle,
            "source_manifest": SOURCE_MANIFEST.name,
            "unavailable": ["host peak RSS", "guest memory", "attach/lease phase time",
                            "control-frame bytes", "worker/helper launch counts"],
            "interpretation": "Turn wall time includes model/provider wait and is not an isolated container-overhead measurement.",
        }
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        args.output.chmod(0o600)
        return
    rows = read_rows(args.evidence)
    source_summary_path = args.evidence / "summary.json"
    source_summary = (json.loads(source_summary_path.read_text(encoding="utf-8"))
                      if source_summary_path.is_file() else {})
    source_metadata = {field: source_summary[field]
                       for field in ("profile", "local_auth", "engine", "samples_per_mode_workload")
                       if field in source_summary}
    report = {
        "source": "captured sanitized samples.jsonl rows",
        "source_metadata": source_metadata,
        "profile_scope": "Combined-run profile metadata is copied from the source summary when present; historical v2 rows retain their recorded mode and binary hash.",
        "mode_workload_rows": {
            f"{engine}/{mode}/{workload}": sum(
                row["engine"] == engine and row["mode"] == mode and row["workload"] == workload
                for row in rows)
            for engine in ENGINES
            for mode in sorted({row["mode"] for row in rows if row["engine"] == engine})
            for workload in WORKLOADS
        },
        "omitted_cells": omitted_cells(args.evidence),
        "rows": rows,
        "summary": summarize(rows),
        "lifecycle": lifecycle_outcomes(args.evidence),
        "interpretation": "Turn differences include provider and prompt variation; they do not isolate container overhead.",
        "unavailable": {
            "host_peak_rss": "not sampled in the source batches",
            "guest_memory": "not sampled in the source batches",
            "worker_and_helper_launch_counts": "not sampled in the source batches",
            "control_frame_bytes": "not present in CLI telemetry or sanitized source rows",
            "attach_and_lease_phase_wall_time": "not present in CLI telemetry",
            "p95": "not reported for these small samples; 20 or more verified observations are required",
        },
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    args.output.chmod(0o600)


if __name__ == "__main__":
    main()
