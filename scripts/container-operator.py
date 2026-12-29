#!/usr/bin/env python3
"""Collect live read-only operator and guest Rust cache evidence for both engines."""

import argparse
import hashlib
import json
import os
import secrets
import subprocess
import sys
import tempfile
from pathlib import Path

READ_GRANTS = ("list_directory", "read_file")
MODEL_TURN_TIME = "900s"
MODEL_TURN_TIMEOUT = 1800


class OperatorError(Exception):
    pass


def invoke(argv, output, label, expected=0, timeout=600, stdin=None):
    try:
        result = subprocess.run(argv, input=stdin, capture_output=True, timeout=timeout, check=False)
    except (OSError, subprocess.TimeoutExpired) as error:
        write(output, label, b"", str(error).encode())
        raise OperatorError(f"{label} could not complete: {error}") from error
    write(output, label, result.stdout, result.stderr)
    (output / f"{label}.status").write_text(f"{result.returncode}\n")
    if result.returncode != expected:
        raise OperatorError(f"{label} exited {result.returncode}, expected {expected}")
    return result.stdout


def write(output, name, stdout, stderr):
    for suffix, data in (("stdout", stdout), ("stderr", stderr)):
        target = output / f"{name}.{suffix}"
        target.write_bytes(data)
        os.chmod(target, 0o600)


def hash_file(path):
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def verify_read_turn(raw, expected_names, replay=False):
    result = json.loads(raw)
    tools = result.get("telemetry", {}).get("tools", [])
    if result.get("status") != "ok" or result.get("replayed") is not replay:
        raise OperatorError("read-only turn status or replay marker did not match")
    if not replay:
        names = [tool.get("name") for tool in tools]
        if names[:len(expected_names)] != expected_names or any(name not in READ_GRANTS for name in names):
            raise OperatorError(f"read-only calls differed: {names}")
    return result


def read_only(prefix, engine, output, profile):
    env = prefix / "bin/llxprt-env"
    agent = prefix / "bin/llxprt-code-rs"
    name = f"op-ro-{engine}-{secrets.token_hex(4)}"
    with tempfile.TemporaryDirectory(prefix="llxprt-operator-ro-") as temp:
        project = Path(temp).resolve()
        (project / "README.md").write_text("# Review fixture\nTests run with cargo test.\n", encoding="utf-8")
        (project / "note").write_text("red\n", encoding="utf-8")
        before = {f.name: hash_file(f) for f in project.iterdir()}
        session = name
        base = [str(agent), "--profile", profile, "--local-auth", "--container", name,
                "--session", session, "--cwd", str(project), "--emit", "all"]
        model_turn = base + ["--turn-time", MODEL_TURN_TIME]
        negative_turn = base + ["--turn-time", "180s"]
        created = False
        try:
            invoke([str(env), "create", name, "--runtime", engine, "--mount",
                    f"{project}:/workspace:ro", *sum((["--grant", grant] for grant in READ_GRANTS), [])], output, "ro-create")
            created = True
            invoke([str(env), "start", name], output, "ro-start")
            inspected = json.loads(invoke([str(env), "inspect", name], output, "ro-inspect"))
            if inspected.get("network") != "off" or inspected.get("isolation") != "verified":
                raise OperatorError("read-only environment was not verified with network off")
            binds = [m for m in inspected["mounts"] if m["kind"] == "bind"]
            if (not inspected["observed_running"] or inspected["runtime"] != engine
                    or set(inspected["grants"]) != set(READ_GRANTS) or len(binds) != 1
                    or binds[0]["dest"] != "/workspace" or binds[0]["mode"] != "ro"
                    or binds[0]["source"] != str(project)
                    or inspected["worker_build"] != hash_file(prefix / "bin/llxprt-code-rs-tools")):
                raise OperatorError("read-only installation, grants or mount mismatch")
            prompt = "List the files, then read README.md. Do not change anything. Summarize the README."
            first = invoke(model_turn + ["-p", prompt], output, "ro-first",
                           timeout=MODEL_TURN_TIMEOUT)
            first_obj = verify_read_turn(first, list(READ_GRANTS))
            read_journal = invoke([str(agent), "transcript", "--session", session, "--turn", "1", "--json"], output, "ro-transcript")
            turn = json.loads(read_journal)["turns"][0]
            calls = [c for r in turn["rounds"] for c in r["calls"]]
            if ([c["name"] for c in calls] != [t["name"] for t in first_obj["telemetry"]["tools"]]
                    or any(not c["ok"] or c["refused"] for c in calls)
                    or turn["summary"] != first_obj["summary"]):
                raise OperatorError("read-only transcript does not match successful turn")
            replay = invoke(model_turn + ["--turn", "1", "-p", prompt], output, "ro-replay",
                            timeout=MODEL_TURN_TIMEOUT)
            verify_read_turn(replay, list(READ_GRANTS), replay=True)
            changed = invoke(model_turn + ["--turn", "2"], output, "ro-changed-prompt",
                             timeout=MODEL_TURN_TIMEOUT,
                             stdin=b"What exact test command does README.md mention?")
            changed_obj = verify_read_turn(changed, [])
            if "cargo test" not in changed_obj.get("summary", "").lower():
                raise OperatorError("second turn did not identify the test command")
            if (project / "note").read_text(encoding="utf-8") != "red\n":
                raise OperatorError("read-only project contents changed")
            invoke([str(agent), "verify", "--session", session], output, "ro-verify")
            write(output, "ro-summary", json.dumps({"first_tool_calls": first_obj.get("tool_calls"),
                  "replay": json.loads(replay).get("replayed"), "changed_prompt_tool_calls": changed_obj.get("tool_calls"),
                  "mount": "ro", "network": "off", "grant_count": len(READ_GRANTS)}, indent=2).encode(), b"")
        finally:
            if created:
                invoke([str(env), "stop", name], output, "ro-stop")
                invoke([str(env), "clean", name], output, "ro-preview")
                invoke([str(env), "clean", name, "--yes"], output, "ro-clean")
        saved = invoke(model_turn + ["--turn", "1", "-p", prompt], output, "ro-removed-replay",
                       timeout=MODEL_TURN_TIMEOUT)
        if verify_read_turn(saved, [], replay=True).get("summary") != first_obj.get("summary"):
            raise OperatorError("removed-environment replay changed the saved answer")
        if any(line.startswith(b"{") for line in (output / "ro-removed-replay.stderr").read_bytes().splitlines()):
            raise OperatorError("unexpected replay events")
        if before != {f.name: hash_file(f) for f in project.iterdir()}:
            raise OperatorError("read-only fixture changed")
        miss = invoke(negative_turn + ["--turn", "1", "-p", prompt + " Check again."], output,
                      "ro-removed-changed", expected=3)
        if json.loads(miss).get("error", {}).get("code") != "container-attach":
            raise OperatorError("changed prompt after cleanup did not attempt a live turn")


def guest_rust(prefix, engine, output):
    env = prefix / "bin/llxprt-env"
    name = f"op-rust-{engine}-{secrets.token_hex(4)}"
    with tempfile.TemporaryDirectory(prefix="llxprt-operator-rust-") as temp:
        project = Path(temp).resolve()
        (project / "src").mkdir()
        (project / "Cargo.toml").write_text('[package]\nname = "operator_fetch_fixture"\nversion = "0.1.0"\nedition = "2021"\n[dependencies]\nitoa = "1.0.15"\n', encoding="utf-8")
        (project / "src/main.rs").write_text('fn main() { println!("{}", itoa::Buffer::new().format(467)); }\n', encoding="utf-8")
        (project / "src/lib.rs").write_text('#[test] fn formats_value() { assert_eq!(itoa::Buffer::new().format(467), "467"); }\n', encoding="utf-8")
        mount = f"{project}:/workspace:rw"
        created = False
        container_id = None
        try:
            invoke([str(env), "create", name, "--runtime", engine, "--layer", "rust", "--network", "on",
                    "--mount", mount, "--env", "CARGO_BUILD_JOBS=2", "--grant", "list_directory",
                    "--grant", "read_file", "--grant", "write_file", "--grant", "replace"], output, "rust-create")
            created = True
            invoke([str(env), "start", name], output, "rust-start")
            inspect = json.loads(invoke([str(env), "inspect", name], output, "rust-inspect"))
            if inspect.get("network") != "on" or inspect.get("isolation") != "verified":
                raise OperatorError("Rust environment was not verified with explicitly enabled network")
            # The operator executes only fixed Cargo commands directly in the disposable guest.
            container_id = inspect.get("container_id")
            if not container_id:
                raise OperatorError("llxprt-env inspect returned no guest container identifier")
            guest_exec = [engine, "exec", "--user", "agent", "--env", "PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin",
                          "--env", "CARGO_BUILD_JOBS=2", "--env", "HOME=/home/agent", "--env", "CARGO_HOME=/deps/cargo",
                          "--env", "CARGO_TARGET_DIR=/build/target", container_id, "sh", "-c"]
            exec_cmd = guest_exec + ["cd /workspace && cargo test --locked --offline"]
            # First invocation creates the lockfile while fetching the real crates.io dependency.
            first_cmd = guest_exec + ["cd /workspace && cargo test --message-format=json"]
            built = invoke(first_cmd, output, "rust-fetch-test", timeout=900)
            if not (project / "Cargo.lock").is_file():
                raise OperatorError("Cargo did not produce Cargo.lock")
            messages = [json.loads(line) for line in built.splitlines() if line.startswith(b"{")]
            libraries = [path for m in messages if m.get("reason") == "compiler-artifact"
                         and m["target"]["name"] == "itoa" for path in m["filenames"]
                         if path.endswith(".rlib") and path.startswith("/build/target/")]
            if len(libraries) != 1:
                raise OperatorError("expected one compiled itoa library under /build/target")
            cache_probe = guest_exec + ['stat -c %i:%s:%Y /deps/cargo/registry/cache/*/itoa-*.crate "$1"',
                                        "cache-probe", libraries[0]]
            before = invoke(cache_probe, output, "rust-cache-before")
            invoke([str(env), "usage", name], output, "rust-usage")
            invoke([str(env), "stop", name], output, "rust-stop")
            invoke([str(env), "start", name], output, "rust-restart")
            invoke(exec_cmd, output, "rust-cached-test", timeout=900)
            if before != invoke(cache_probe, output, "rust-cache-after"):
                raise OperatorError("cached dependency or compiled library changed after restart")
            usage = invoke([str(env), "usage", name], output, "rust-usage-after-cache")
            invoke([engine, "exec", "--user", "agent", container_id, "test", "-d", "/build/target"],
                   output, "rust-target-present")
            write(output, "rust-summary", json.dumps({"network": "on", "dependency": "itoa ^1.0.15",
                  "lockfile": hash_file(project / "Cargo.lock"), "target_present": True,
                  "target_path": "/build/target", "restart_cached_test_exit": 0,
                  "usage": usage.decode(errors="replace")}, indent=2).encode(), b"")
        finally:
            if created:
                invoke([str(env), "stop", name], output, "rust-final-stop")
                invoke([str(env), "clean", name, "--yes"], output, "rust-clean")

        offline_name = f"op-offline-{engine}-{secrets.token_hex(4)}"
        offline_created = False
        try:
            invoke([str(env), "create", offline_name, "--runtime", engine, "--layer", "rust",
                    "--network", "off", "--mount", mount], output, "offline-create")
            offline_created = True
            invoke([str(env), "start", offline_name], output, "offline-start")
            offline_info = json.loads(invoke([str(env), "inspect", offline_name], output, "offline-inspect"))
            if offline_info.get("network") != "off" or offline_info.get("isolation") != "verified":
                raise OperatorError("offline environment was not verified with network off")
            offline_id = offline_info.get("container_id")
            if not offline_id:
                raise OperatorError("offline inspect returned no guest container identifier")
            offline_result = invoke([engine, "exec", "--user", "agent", "--env",
                    "PATH=/usr/local/cargo/bin:/usr/local/bin:/usr/bin:/bin", "--env", "CARGO_BUILD_JOBS=2", "--env", "HOME=/home/agent",
                    "--env", "CARGO_HOME=/deps/cargo", "--env", "CARGO_TARGET_DIR=/build/target",
                    offline_id, "sh", "-c", "cd /workspace && cargo test --offline"],
                    output, "offline-missing-dependency", expected=101)
            if b"no matching package named" not in offline_result + (output / "offline-missing-dependency.stderr").read_bytes():
                raise OperatorError("offline Cargo failure did not identify a missing dependency")
            write(output, "offline-summary", json.dumps({"network": "off", "expected_cargo_exit": 101,
                  "observed_cargo_exit": 101, "missing_dependency_reported": True}, indent=2).encode(), b"")
        finally:
            if offline_created:
                invoke([str(env), "stop", offline_name], output, "offline-stop")
                invoke([str(env), "clean", offline_name, "--yes"], output, "offline-clean")

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--prefixes", type=Path, required=True)
    parser.add_argument("--profile", choices=("qwen4-dell1",), required=True)
    parser.add_argument("--local-auth", action="store_true", required=True)
    parser.add_argument("--run", action="store_true", required=True,
                        help="run live read-only turns and fetch a Rust dependency in a disposable guest")
    args = parser.parse_args()
    evidence = args.evidence.resolve()
    if evidence.exists() or evidence.is_symlink():
        parser.error(f"evidence path must not exist: {evidence}")
    evidence.mkdir(mode=0o700, parents=True)
    totals = {"profile": args.profile, "engines_attempted": 0, "read_only_passed": 0, "rust_fetch_passed": 0,
              "restart_cached_test_passed": 0, "offline_missing_dependency_passed": 0, "failures": []}
    for engine in ("docker", "podman"):
        prefix = args.prefixes.resolve(strict=True) / f"{engine}-prefix"
        dest = evidence / engine
        dest.mkdir(mode=0o700)
        totals["engines_attempted"] += 1
        try:
            identity = {"engine_version": subprocess.run([engine, "version"], capture_output=True, text=True).stdout.strip(),
                        "prefix": str(prefix), "build_info": (prefix / "share/llxprt-code-rs/build-info").read_text(),
                        "binary_sha256": {name: hash_file(prefix / "bin" / name) for name in
                                          ("llxprt-code-rs", "llxprt-env", "llxprt-code-rs-tools")}}
            write(dest, "identity", json.dumps(identity, indent=2).encode(), b"")
            read_only(prefix, engine, dest, args.profile)
            totals["read_only_passed"] += 1
            guest_rust(prefix, engine, dest)
            totals["rust_fetch_passed"] += 1
            totals["restart_cached_test_passed"] += 1
            totals["offline_missing_dependency_passed"] += 1
        except (OperatorError, OSError, ValueError, json.JSONDecodeError) as error:
            totals["failures"].append({"engine": engine, "error": str(error)})
            write(dest, "failure", str(error).encode(), b"")
    (evidence / "aggregate.json").write_text(json.dumps(totals, indent=2) + "\n", encoding="utf-8")
    os.chmod(evidence / "aggregate.json", 0o600)
    print(json.dumps(totals, indent=2))
    return 0 if not totals["failures"] else 1


if __name__ == "__main__":
    sys.exit(main())
