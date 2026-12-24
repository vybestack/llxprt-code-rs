#!/usr/bin/env python3
"""Create a content-free #467 timing report from captured Docker/Podman rows."""

import argparse
import json
import statistics
from pathlib import Path


FIELDS = ("sample", "mode", "workload", "exit_code", "verified_outcome", "wall_seconds",
          "turn_wall_ms", "model_round_wall_ms")


def read_rows(root):
    rows = []
    for engine in ("docker", "podman"):
        batches = root / f"{engine}-series"
        for batch in sorted(batches.glob("batch-*")):
            path = batch / "samples.jsonl"
            if not path.is_file() or not (batch / "summary.json").is_file():
                continue
            for line in path.read_text(encoding="utf-8").splitlines():
                row = json.loads(line)
                rows.append({field: row.get(field) for field in FIELDS} |
                            {"engine": engine, "batch": batch.name})
    return rows


def summarize(rows):
    results = {}
    for engine in ("docker", "podman"):
        results[engine] = {}
        engine_rows = [row for row in rows if row["engine"] == engine]
        for workload in ("no-tool", "five-tool"):
            modes = ("direct", engine) if workload == "no-tool" else (engine,)
            results[engine][workload] = {}
            for mode in modes:
                valid = [row for row in engine_rows if row["mode"] == mode and
                         row["workload"] == workload and row["exit_code"] == 0 and
                         row["verified_outcome"] is True and
                         isinstance(row["turn_wall_ms"], (int, float))]
                times = [row["turn_wall_ms"] for row in valid]
                results[engine][workload][mode] = {
                    "count": len(times),
                    "median_turn_wall_ms": statistics.median(times) if times else None,
                    "p95_nearest_rank_turn_wall_ms": (
                        sorted(times)[(95 * len(times) + 99) // 100 - 1] if times else None),
                }
        by_pair = {}
        for row in engine_rows:
            if (row["workload"] == "no-tool" and row["exit_code"] == 0 and
                    row["verified_outcome"] is True and
                    isinstance(row["turn_wall_ms"], (int, float))):
                by_pair[(row["batch"], row["sample"], row["mode"])] = row["turn_wall_ms"]
        pair_keys = sorted({(batch, sample) for batch, sample, _ in by_pair})
        paired = [{"batch": batch, "sample": sample,
                   "container_minus_direct_ms": by_pair[(batch, sample, engine)] -
                   by_pair[(batch, sample, "direct")]} for batch, sample in pair_keys
                  if (batch, sample, engine) in by_pair and
                  (batch, sample, "direct") in by_pair]
        results[engine]["paired_no_tool"] = {
            "valid_pair_count": len(paired),
            "pairs": paired,
            "median_delta_ms": statistics.median(
                [pair["container_minus_direct_ms"] for pair in paired]) if paired else None,
        }
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if args.output.exists():
        parser.error("output must not already exist")
    rows = read_rows(args.evidence)
    report = {
        "source": "issue467/v2 Docker and Podman samples.jsonl",
        "profile_scope": "qwen4-dell1; local auth; original recorded release runs",
        "rows": rows,
        "summary": summarize(rows),
        "interpretation": "Inference turn differences include provider and prompt variation; they do not isolate attachment overhead.",
        "unavailable": {
            "host_peak_rss": "not sampled during captured runs",
            "guest_memory": "not sampled during captured runs",
            "worker_and_helper_launch_counts": "not sampled during captured runs",
            "control_frame_bytes": "not present in CLI telemetry or sanitized source rows",
            "attach_and_lease_phase_wall_time": "not present in CLI telemetry",
            "direct_five_tool": "not run because it would enable model-controlled host shell execution",
        },
    }
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    args.output.chmod(0o600)


if __name__ == "__main__":
    main()
