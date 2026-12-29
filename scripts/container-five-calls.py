#!/usr/bin/env python3
"""Exercise the five real worker tools through one installed container attachment."""

import argparse
import importlib.util
import json
import os
import secrets
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path


SCRIPT_DIR = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location(
    "container_acceptance", SCRIPT_DIR / "container-acceptance.py"
)
_acceptance = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_acceptance)
Attachment = _acceptance.Attachment


class MeasuredAttachment(Attachment):
    """Count actual framed protocol bytes exchanged by this harness."""

    def __init__(self, operator):
        self.measurements = {"host_to_helper_framed_bytes": 0,
                             "helper_to_host_framed_bytes": 0,
                             "control_framed_bytes": 0}
        started = time.perf_counter_ns()
        super().__init__(operator)
        self.measurements["attach_handshake_wall_ns"] = time.perf_counter_ns() - started
        self.measurements["helper_launch_count"] = 1

    def send(self, kind, frame_id, **fields):
        payload = json.dumps({"v": 2, "kind": kind, "id": frame_id, **fields}).encode()
        frame = _acceptance.struct.pack(">I", len(payload)) + payload
        self.measurements["host_to_helper_framed_bytes"] += len(frame)
        self.helper.stdin.write(frame)
        self.helper.stdin.flush()

    def _read_frame(self, read, counter):
        header = read(4)
        while len(header) < 4:
            chunk = read(4 - len(header))
            if not chunk:
                raise Failed("attachment closed before frame header")
            header += chunk
        (length,) = _acceptance.struct.unpack(">I", header)
        payload = b""
        while len(payload) < length:
            chunk = read(length - len(payload))
            if not chunk:
                raise Failed("attachment closed before frame body")
            payload += chunk
        self.measurements[counter] += len(header) + len(payload)
        return json.loads(payload)

    def receive(self):
        return self._read_frame(self.helper.stdout.read, "helper_to_host_framed_bytes")

    def control_frame(self):
        return self._read_frame(self.control.recv, "control_framed_bytes")

    def close(self):
        started = time.perf_counter_ns()
        super().close()
        self.measurements["teardown_wall_ns"] = time.perf_counter_ns() - started


class PeakRss:
    def __init__(self):
        self.peak_kib = None
        self.stop = threading.Event()
        self.thread = None

    def start(self, pid):
        def sample():
            while not self.stop.is_set():
                try:
                    result = subprocess.run(["ps", "-o", "rss=", "-p", str(pid)],
                                            capture_output=True, text=True, check=False)
                    value = int(result.stdout.strip()) if result.returncode == 0 and result.stdout.strip() else None
                    if value is not None:
                        self.peak_kib = max(self.peak_kib or value, value)
                except (OSError, ValueError):
                    pass
                self.stop.wait(0.02)
        self.thread = threading.Thread(target=sample, daemon=True)
        self.thread.start()

    def finish(self):
        self.stop.set()
        self.thread.join()
        return self.peak_kib


class GuestMemory:
    def __init__(self, operator, container_id):
        self.operator = operator
        self.container_id = container_id
        self.samples = []
        self.stop = threading.Event()
        self.thread = None

    def start(self):
        def sample():
            while not self.stop.is_set():
                result = self.operator.engine_run(
                    "stats", "--no-stream", "--format", "{{.MemUsage}}", self.container_id
                )
                if result.returncode == 0 and result.stdout.strip():
                    self.samples.append(result.stdout.strip())
                self.stop.wait(0.1)
        self.thread = threading.Thread(target=sample, daemon=True)
        self.thread.start()

    def finish(self):
        self.stop.set()
        self.thread.join()
        if self.samples:
            return {"available": True, "container_id": self.container_id,
                    "samples": self.samples}
        return {"available": False, "container_id": self.container_id,
                "reason": "engine stats unavailable during live execution"}


def write_measurement(path, record):
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as stream:
        json.dump(record, stream, indent=2)
        stream.write("\n")


def worker_process_inventory(operator, container_id):
    result = operator.engine_run("top", container_id, "-eo", "pid,args")
    if result.returncode != 0:
        return {"available": False, "reason": result.stderr.strip() or
                "engine process inventory command failed"}
    pids = set()
    for line in result.stdout.splitlines()[1:]:
        fields = line.strip().split(None, 1)
        if len(fields) == 2 and fields[0].isdigit() and "llxprt-code-rs-tools" in fields[1]:
            pids.add(int(fields[0]))
    if not pids:
        return {"available": False, "reason": "worker absent from engine process inventory"}
    return {"available": True, "pids": sorted(pids)}


Failed = _acceptance.Failed
Operator = _acceptance.Operator
check = _acceptance.check


def call(attachment, name, args):
    attachment.start_call(name, args)
    if isinstance(attachment, MeasuredAttachment):
        attachment.measurements["tool_call_count"] = attachment.measurements.get("tool_call_count", 0) + 1
    ok, text = None, ""
    while True:
        frame = attachment.receive()
        if frame["kind"] == "result":
            ok = frame["ok"]
        elif frame["kind"] == "data":
            text += frame["data"]
        elif frame["kind"] == "end":
            if not ok:
                raise Failed(f"{name} failed: {text}")
            return text
        else:
            raise Failed(f"unexpected frame from {name}: {frame}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--engine", required=True, choices=("docker", "podman"))
    parser.add_argument("--work", required=True, type=Path,
                        help="empty private directory, retained for results")
    parser.add_argument("--measure-output", type=Path,
                        help="opt in to private JSON instrumentation at a new output path")
    args = parser.parse_args()
    if args.measure_output is not None:
        if args.measure_output.exists() or args.measure_output.is_symlink():
            parser.error("--measure-output must be a new path")
        args.measure_output = args.measure_output.resolve()
        args.measure_output.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        if args.measure_output.parent.stat().st_mode & 0o077:
            parser.error("--measure-output parent must be private (mode 0700)")
    measured = args.measure_output is not None
    measurements = {"instrumentation": "opt-in real-process harness; no model calls",
                    "launch_counts": {"llxprt-env_attach": 0, "worker_tool_calls": 0},
                    "cold_setup": {}, "attachments": [],
                    "host_helper_peak_rss_kib": None,
                    "guest_memory": {"available": False, "reason": "not sampled"}}
    prefix = args.prefix.resolve()
    work = args.work.resolve()
    name = f"five-{secrets.token_hex(5)}"
    op = None
    attachment = None
    created = False
    status = 0
    try:
        work.mkdir(mode=0o700, parents=True, exist_ok=True)
        if any(work.iterdir()):
            raise Failed(f"work directory {work} is not empty")
        op = Operator(prefix, args.engine, work, name)
        op.home.mkdir(mode=0o700)
        op._copy_client_config()
        setup_started = time.perf_counter_ns() if measured else None
        op.manage("create", name, "--runtime", args.engine,
                  "--grant", "list_directory", "--grant", "read_file",
                  "--grant", "search_file_content", "--grant", "replace",
                  "--grant", "run_shell_command")
        if measured:
            measurements["launch_counts"]["llxprt-env_manage"] = 1
            measurements["cold_setup"]["create_wall_ns"] = time.perf_counter_ns() - setup_started
        created = True
        report = op.inspect()
        if measured:
            measurements["launch_counts"]["llxprt-env_manage"] += 1
        check(report["observed_running"] is False, "create leaves environment stopped")
        check(report["network"] == "off" and report["isolation"] == "verified",
              "private environment is isolated with network off")
        setup_started = time.perf_counter_ns() if measured else None
        op.manage("start", name)
        if measured:
            measurements["launch_counts"]["llxprt-env_manage"] += 1
            measurements["cold_setup"]["start_wall_ns"] = time.perf_counter_ns() - setup_started
            record = json.loads((op.registry / f"{name}.json").read_text(encoding="utf-8"))
            guest_sampler = GuestMemory(op, record["container_id"])
            guest_sampler.start()

        attachment = MeasuredAttachment(op) if measured else Attachment(op)
        if measured:
            measurements["launch_counts"]["llxprt-env_attach"] += 1
            measurements.setdefault("worker_processes", []).append(
                worker_process_inventory(op, record["container_id"])
            )
            rss = PeakRss()
            rss.start(attachment.helper.pid)

        ok, text = attachment.shell("printf 'red\\n' > /workspace/issue465-note.txt")
        check(ok, "guest fixture created inside private workspace", text)
        if measured:
            attachment.measurements["tool_call_count"] = 1
        listing = call(attachment, "list_directory", {"path": "."})
        check("issue465-note.txt" in listing, "list sees guest fixture")
        read = call(attachment, "read_file", {"path": "issue465-note.txt"})
        check("red" in read, "read sees initial guest content")
        search = call(attachment, "search_file_content", {"pattern": "red"})
        check("red" in search and "issue465-note.txt" in search,
              "search finds guest content")
        call(attachment, "replace", {"path": "issue465-note.txt",
                                      "old_string": "red", "new_string": "blue"})
        cat = call(attachment, "run_shell_command",
                   {"command": "cat /workspace/issue465-note.txt"})
        check(cat.strip() == "blue", "cat reads replaced guest content")
        attachment.close()
        if measured:
            measurements["host_helper_peak_rss_kib"] = rss.finish()
            measurements["attachments"].append(dict(attachment.measurements))
        attachment = None

        reconnected = MeasuredAttachment(op) if measured else Attachment(op)
        if measured:
            measurements["launch_counts"]["llxprt-env_attach"] += 1
            measurements.setdefault("worker_processes", []).append(
                worker_process_inventory(op, record["container_id"])
            )
            second_rss = PeakRss()
            second_rss.start(reconnected.helper.pid)
        persisted = call(reconnected, "run_shell_command",
                         {"command": "cat /workspace/issue465-note.txt"})
        check(persisted.strip() == "blue", "reconnect sees persistent guest file")
        reconnected.close()
        if measured:
            measurements["host_helper_peak_rss_kib"] = max(
                measurements["host_helper_peak_rss_kib"] or 0, second_rss.finish() or 0
            ) or None
            measurements["attachments"].append(dict(reconnected.measurements))
        check(not (work / "issue465-note.txt").exists(),
              "guest fixture has no host copy in private work directory")
        if measured:
            measurements["launch_counts"]["worker_tool_calls"] = sum(
                item["tool_call_count"] for item in measurements["attachments"]
            )
        teardown_started = time.perf_counter_ns() if measured else None
        op.manage("stop", name)
        if measured:
            measurements["launch_counts"]["llxprt-env_manage"] += 1
        op.manage("clean", name, "--yes")
        if measured:
            measurements["launch_counts"]["llxprt-env_manage"] += 1
            measurements["cold_setup"]["stop_and_clean_wall_ns"] = time.perf_counter_ns() - teardown_started
        created = False
        check(not (op.registry / f"{name}.json").exists(), "owned environment cleaned")
        print(f"ACCEPTED {args.engine} {name}")
    except (Failed, OSError, _acceptance.subprocess.TimeoutExpired,
            _acceptance.json.JSONDecodeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        status = 1
    finally:
        if attachment is not None:
            attachment.abandon()
        if measured and "guest_sampler" in locals():
            measurements["guest_memory"] = guest_sampler.finish()
        if created and op is not None and (op.registry / f"{name}.json").exists():
            for command in (("stop", name), ("clean", name, "--yes")):
                try:
                    op.manage(*command)
                    if measured:
                        measurements["launch_counts"]["llxprt-env_manage"] = measurements["launch_counts"].get("llxprt-env_manage", 0) + 1
                except Failed as error:
                    print(f"cleanup: {error}", file=sys.stderr)
        if measured:
            if measurements["host_helper_peak_rss_kib"] is None:
                measurements["host_helper_peak_rss_kib"] = {"available": False,
                                                              "reason": "helper RSS sampler did not produce a sample"}
            measurements["measurement_scope"] = "harness-observed llxprt-env invocations and two real helper processes; no model calls"
            try:
                write_measurement(args.measure_output, measurements)
            except OSError as error:
                print(f"measurement output failed: {error}", file=sys.stderr)
                status = 1
    return status


if __name__ == "__main__":
    sys.exit(main())
