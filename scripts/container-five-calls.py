#!/usr/bin/env python3
"""Exercise the five real worker tools through one installed container attachment."""

import argparse
import importlib.util
import secrets
import shutil
import sys
from pathlib import Path


SCRIPT_DIR = Path(__file__).resolve().parent
_spec = importlib.util.spec_from_file_location(
    "container_acceptance", SCRIPT_DIR / "container-acceptance.py"
)
_acceptance = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_acceptance)
Attachment = _acceptance.Attachment
Failed = _acceptance.Failed
Operator = _acceptance.Operator
check = _acceptance.check


def call(attachment, name, args):
    attachment.start_call(name, args)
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
    args = parser.parse_args()
    prefix = args.prefix.resolve()
    work = args.work.resolve()
    name = f"five-{secrets.token_hex(5)}"
    op = None
    attachment = None
    created = False
    try:
        work.mkdir(mode=0o700, parents=True, exist_ok=True)
        if any(work.iterdir()):
            raise Failed(f"work directory {work} is not empty")
        op = Operator(prefix, args.engine, work, name)
        op.home.mkdir(mode=0o700)
        op._copy_client_config()
        op.manage("create", name, "--runtime", args.engine,
                  "--grant", "list_directory", "--grant", "read_file",
                  "--grant", "search_file_content", "--grant", "replace",
                  "--grant", "run_shell_command")
        created = True
        report = op.inspect()
        check(report["observed_running"] is False, "create leaves environment stopped")
        check(report["network"] == "off" and report["isolation"] == "verified",
              "private environment is isolated with network off")
        op.manage("start", name)

        attachment = Attachment(op)
        ok, text = attachment.shell("printf 'red\\n' > /workspace/issue465-note.txt")
        check(ok, "guest fixture created inside private workspace", text)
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
        attachment = None

        reconnected = Attachment(op)
        persisted = call(reconnected, "run_shell_command",
                         {"command": "cat /workspace/issue465-note.txt"})
        check(persisted.strip() == "blue", "reconnect sees persistent guest file")
        reconnected.close()
        check(not (work / "issue465-note.txt").exists(),
              "guest fixture has no host copy in private work directory")
        op.manage("stop", name)
        op.manage("clean", name, "--yes")
        created = False
        check(not (op.registry / f"{name}.json").exists(), "owned environment cleaned")
        print(f"ACCEPTED {args.engine} {name}")
        return 0
    except (Failed, OSError, _acceptance.subprocess.TimeoutExpired,
            _acceptance.json.JSONDecodeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
        return 1
    finally:
        if attachment is not None:
            attachment.abandon()
        if created and op is not None and (op.registry / f"{name}.json").exists():
            for command in (("stop", name), ("clean", name, "--yes")):
                try:
                    op.manage(*command)
                except Failed as error:
                    print(f"cleanup: {error}", file=sys.stderr)


if __name__ == "__main__":
    sys.exit(main())
