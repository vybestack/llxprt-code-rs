#!/usr/bin/env python3
"""Run a live five-tool container turn and verify its restart and replay behavior."""

import argparse
import json
import os
import secrets
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

PROFILES = ("qwen4-dell1",)
MODEL_TURN_TIME = "900s"
MODEL_TURN_TIMEOUT = 1800
TOOLS = ("list_directory", "read_file", "search_file_content", "replace",
         "run_shell_command")


class LiveError(Exception):
    pass


def run(argv, output, label, *, timeout=510):
    try:
        result = subprocess.run(argv, capture_output=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        write_streams(output, label, b"", str(error).encode())
        raise LiveError(f"{label} could not complete") from error
    write_streams(output, label, result.stdout, result.stderr)
    if result.returncode:
        raise LiveError(f"{label} failed with exit status {result.returncode}; see output files")
    return result.stdout


def write_streams(output, label, stdout, stderr):
    for suffix, content in (("stdout", stdout), ("stderr", stderr)):
        path = output / f"{label}.{suffix}"
        path.write_bytes(content)
        os.chmod(path, 0o600)


def verify_transcript(raw):
    turns = json.loads(raw)["turns"]
    calls = [call for turn in turns for group in turn["rounds"] for call in group["calls"]]
    if ([call["name"] for call in calls] != list(TOOLS) or
            any(not call["ok"] or call["refused"] for call in calls) or
            calls[-1]["result"].splitlines()[:1] != ["blue"]):
        raise LiveError("journal did not record the five successful calls and blue result")


def verify_restart(raw, events):
    second = json.loads(raw)
    results = [event for line in events.splitlines() if line.startswith(b"{")
               if (event := json.loads(line)).get("type") == "tool_result"]
    tools = second.get("telemetry", {}).get("tools", [])
    if (second.get("status") != "ok" or second.get("replayed") or
            second.get("tool_calls") != 1 or
            [tool.get("name") for tool in tools] != ["run_shell_command"] or
            tools[0].get("exit_class") != "ok" or len(results) != 1 or
            not results[0]["ok"] or results[0]["result"].splitlines()[:1] != ["blue"]):
        raise LiveError("second turn did not read blue after restart")


def note_snapshot(note):
    # Never follow guest-written links into the host, or block on a guest FIFO.
    with os.fdopen(os.open(note, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as f:
        info = os.fstat(f.fileno())
        if not stat.S_ISREG(info.st_mode) or f.read(6) != b"blue\n" or info.st_size != 5:
            raise LiveError("expected a regular note containing blue")
        return info.st_ino, info.st_mtime_ns


def run_live(args):
    prefix = args.prefix.resolve(strict=True)
    output = args.output.resolve()
    if not prefix.is_dir():
        raise LiveError("--prefix must be a directory")
    if output.exists() or output.is_symlink():
        raise LiveError(f"output already exists: {output}")
    for supplied in (args.prefix, args.output):
        current = Path(supplied.anchor)
        for part in supplied.parts[1:]:
            current /= part
            if current.is_symlink():
                raise LiveError(f"symlink path component is not permitted: {current}")
    binaries = {name: prefix / "bin" / name
                for name in ("llxprt-code-rs", "llxprt-env")}
    for name, path in binaries.items():
        if not path.is_file() or not os.access(path, os.X_OK):
            raise LiveError(f"missing executable: {path}")

    output.mkdir(mode=0o700, parents=True)
    name = f"live-{args.engine}-{secrets.token_hex(4)}"
    manager = [str(binaries["llxprt-env"])]
    created = False
    with tempfile.TemporaryDirectory(prefix="llxprt-live-") as directory:
        fixture = Path(directory).resolve()
        note = fixture / "note"
        note.write_text("red\n", encoding="utf-8")
        prompt = ("Execute exactly these five tool calls, once each, in order: "
                  "list_directory for ., read_file for note, search_file_content for red in ., "
                  "replace the string red with blue in note, run_shell_command with cat note. "
                  "Then report the color. Do not use any other tools.")
        argv = [str(binaries["llxprt-code-rs"]), "--profile", args.profile,
                "--local-auth", "--session", name, "--container", name,
                "--cwd", str(fixture), "--allow-shell", "--emit", "all",
                "--turn-time", MODEL_TURN_TIME]
        try:
            run(manager + ["create", name, "--runtime", args.engine,
                "--mount", f"{fixture}:/workspace:rw",
                *[arg for tool in TOOLS for arg in ("--grant", tool)]], output, "create")
            created = True
            run(manager + ["start", name], output, "start")
            inspected = run(manager + ["inspect", name], output, "inspect")
            state = json.loads(inspected)
            if state.get("network") != "off" or state.get("isolation") != "verified":
                raise LiveError("environment did not report verified isolation and network off")

            first_raw = run(argv + ["-p", prompt], output, "first", timeout=MODEL_TURN_TIMEOUT)
            first = json.loads(first_raw)
            first_tools = first.get("telemetry", {}).get("tools", [])
            if (first.get("status") != "ok" or first.get("replayed") or
                    first.get("tool_calls") != len(TOOLS) or
                    [tool.get("name") for tool in first_tools] != list(TOOLS) or
                    any(tool.get("exit_class") != "ok" for tool in first_tools)):
                raise LiveError("first turn did not make the expected five-call change")
            note_snapshot(note)
            transcript = run([str(binaries["llxprt-code-rs"]), "transcript",
                "--session", name, "--turn", "1", "--json"], output, "transcript")
            verify_transcript(transcript)
            run(manager + ["stop", name], output, "stop")
            run(manager + ["start", name], output, "restart")
            second_raw = run(argv + ["--turn", "2", "-p",
                "Run exactly one shell command: `cat note`"], output, "second",
                timeout=MODEL_TURN_TIMEOUT)
            verify_restart(second_raw, (output / "second.stderr").read_bytes())
            run([str(binaries["llxprt-code-rs"]), "verify", "--session", name],
                output, "verify")
            run(manager + ["usage", name], output, "usage")
        finally:
            if created:
                run(manager + ["stop", name], output, "final-stop")
                run(manager + ["clean", name, "--yes"], output, "clean")

        before = note_snapshot(note)
        replay_raw = run(argv + ["--turn", "1", "-p", prompt], output, "replay", timeout=MODEL_TURN_TIMEOUT)
        replay = json.loads(replay_raw)
        if (replay.get("status") != "ok" or replay.get("replayed") is not True or
                replay.get("summary") != first.get("summary") or
                note_snapshot(note) != before):
            raise LiveError("clean replay changed the workspace or differed from the original result")

    print(f"live proof passed: engine={args.engine} profile={args.profile} local-auth=yes")
    print("verified five calls, changed file, restart, transcript, verify, clean replay")
    print(f"evidence: {output}")


def parser():
    result = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    result.add_argument("--prefix", required=True, type=Path)
    result.add_argument("--engine", required=True, choices=("docker", "podman"))
    result.add_argument("--output", required=True, type=Path)
    result.add_argument("--profile", required=True, choices=PROFILES)
    result.add_argument("--local-auth", action="store_true", required=True)
    result.add_argument("--run", action="store_true", required=True,
                        help="create an environment and make live model requests")
    return result


def main(argv=None):
    args = parser().parse_args(argv)
    try:
        run_live(args)
        return 0
    except (LiveError, OSError, ValueError, json.JSONDecodeError) as error:
        print(f"live proof blocked: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
