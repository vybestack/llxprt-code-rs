#!/usr/bin/env python3
"""Operator acceptance for container execution on one local engine. No model calls.

Runs the installed llxprt-env lifecycle under a private HOME, drives a guest shell
through `llxprt-env attach` the way the agent does, and checks that the installed
agent refuses broken setups before it opens a connection to its model endpoint.
The endpoint in the test profile is a local socket that counts connections and
closes them. The first `create` for a worker build downloads Debian packages.
"""

import argparse
import fcntl
import hashlib
import json
import os
import secrets
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

BINARIES = ("llxprt-code-rs", "llxprt-env", "llxprt-code-rs-tools")


class Failed(Exception):
    pass


def check(condition, label, detail=""):
    if not condition:
        raise Failed(f"{label}: {detail}" if detail else label)
    print(f"PASS {label}", flush=True)


class Tripwire:
    """A loopback model endpoint that only records that someone connected."""

    def __init__(self):
        self.socket = socket.create_server(("127.0.0.1", 0))
        self.port = self.socket.getsockname()[1]
        self.hits = 0
        threading.Thread(target=self._serve, daemon=True).start()

    def _serve(self):
        while True:
            connection, _ = self.socket.accept()
            self.hits += 1
            connection.close()


class Operator:
    def __init__(self, prefix, engine, work, name):
        self.bin = prefix / "bin"
        self.engine = engine
        self.work = work
        self.name = name
        self.home = work / "home"
        self.project = work / "project"
        self.registry = self.home / ".config" / "llxprt-env"
        self.env = {"HOME": str(self.home), "PATH": "/usr/bin:/bin"}
        self.tripwire = Tripwire()
        self.sessions = 0
        self.attachments = []
        self.image_ref = None

    def prepare(self):
        self.work.mkdir(mode=0o700, parents=True, exist_ok=True)
        if any(self.work.iterdir()):
            raise Failed(f"work directory {self.work} is not empty")
        self.home.mkdir(mode=0o700)
        self.project.mkdir(mode=0o755)
        (self.project / "README.md").write_text("Acceptance fixture. Test with `true`.\n")
        self._copy_client_config()
        (self.work / "profile.json").write_text(
            json.dumps(
                {
                    "provider": "openai",
                    "model": "tripwire",
                    "ephemeralSettings": {
                        "base-url": f"http://127.0.0.1:{self.tripwire.port}/v1"
                    },
                }
            )
        )

    def _copy_client_config(self):
        """Give the private HOME the engine selection, without credentials."""
        user = Path.home()
        connections = user / ".config/containers/podman-connections.json"
        if connections.is_file():
            target = self.home / ".config/containers"
            target.mkdir(mode=0o700, parents=True)
            shutil.copy(connections, target)
        docker = user / ".docker"
        if docker.is_dir():
            (self.home / ".docker").mkdir(mode=0o700)
            for child in ("cli-plugins", "contexts"):
                if (docker / child).is_dir():
                    (self.home / ".docker" / child).symlink_to(docker / child)
            config = docker / "config.json"
            if config.is_file():
                context = json.loads(config.read_text()).get("currentContext")
                if context:
                    (self.home / ".docker/config.json").write_text(
                        json.dumps({"currentContext": context})
                    )

    def engine_run(self, *args):
        return subprocess.run(
            [self.engine, *args], capture_output=True, text=True, check=False
        )

    def manage(self, *args):
        done = subprocess.run(
            [str(self.bin / "llxprt-env"), *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=900,
            check=False,
        )
        if done.returncode != 0:
            raise Failed(
                f"llxprt-env {' '.join(args)} exited {done.returncode}: "
                f"{done.stderr.strip()[-2000:]}"
            )
        return done.stdout

    def refused_manage(self, label, *args):
        done = subprocess.run(
            [str(self.bin / "llxprt-env"), *args],
            env=self.env,
            capture_output=True,
            text=True,
            timeout=900,
            check=False,
        )
        check(
            done.returncode != 0 and "quarantined" in done.stderr,
            label,
            f"exit={done.returncode} stderr={done.stderr.strip()}",
        )

    def inspect(self):
        return json.loads(self.manage("inspect", self.name))

    def agent(self, binary=None, container=True, path=None):
        self.sessions += 1
        argv = [
            str(binary or self.bin / "llxprt-code-rs"),
            "--profile-load",
            str(self.work / "profile.json"),
            "--session",
            f"acceptance-{self.name}-{self.sessions}",
            "--cwd",
            str(self.project),
            "--turn-time",
            "30s",
            "-p",
            "acceptance probe",
        ]
        if container:
            argv += ["--container", self.name]
        env = dict(self.env, PATH=path) if path else self.env
        before = self.tripwire.hits
        done = subprocess.run(
            argv,
            env=env,
            cwd=self.project,
            capture_output=True,
            text=True,
            timeout=180,
            check=False,
        )
        return done.returncode, json.loads(done.stdout), self.tripwire.hits - before

    def refuses(self, label, code, status=3, **kwargs):
        actual_status, envelope, hits = self.agent(**kwargs)
        error = envelope.get("error", {})
        print(f"     exit={actual_status} {json.dumps(error)}")
        check(
            actual_status == status and error.get("code") == code and hits == 0,
            f"{label}: {code}, exit {status}, no model connection",
            f"exit={actual_status} hits={hits} {envelope}",
        )


class Attachment:
    """The agent's side of `llxprt-env attach`: lease, control socket, frames."""

    def __init__(self, operator):
        record = json.loads((operator.registry / f"{operator.name}.json").read_text())
        self.build = record["worker_build"]
        self.lease = os.open(
            operator.registry / f"{operator.name}.lease",
            os.O_CREAT | os.O_RDWR,
            0o600,
        )
        fcntl.flock(self.lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
        self.control, helper_end = socket.socketpair()
        self.control.settimeout(90)
        self.helper = subprocess.Popen(
            [str(operator.bin / "llxprt-env"), "attach", operator.name],
            env=dict(
                operator.env,
                LLXPRT_ENV_CONTROL_FD=str(helper_end.fileno()),
                LLXPRT_ENV_LEASE_FD=str(self.lease),
            ),
            pass_fds=(helper_end.fileno(), self.lease),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        helper_end.close()
        self.released = False
        operator.attachments.append(self)
        self.ids = 0
        kind = self.control_frame()["kind"]
        if kind != "attach-ready":
            raise Failed(f"helper sent {kind} instead of attach-ready")
        self.send("hello", 0, build=self.build)
        ready = self.receive()
        if ready["kind"] != "ready" or ready["build"] != self.build:
            raise Failed(f"worker handshake failed: {ready}")

    @staticmethod
    def _decode(read):
        def exact(length):
            data = b""
            while len(data) < length:
                chunk = read(length - len(data))
                if not chunk:
                    raise Failed("attachment closed early")
                data += chunk
            return data

        (length,) = struct.unpack(">I", exact(4))
        return json.loads(exact(length))

    def control_frame(self):
        return self._decode(self.control.recv)

    def receive(self):
        return self._decode(self.helper.stdout.read)

    def send(self, kind, frame_id, **fields):
        payload = json.dumps({"v": 2, "kind": kind, "id": frame_id, **fields}).encode()
        self.helper.stdin.write(struct.pack(">I", len(payload)) + payload)
        self.helper.stdin.flush()

    def start_call(self, name, args):
        self.ids += 1
        self.send(
            "call",
            self.ids,
            name=name,
            result_cap=65536,
            output_cap=65536,
            shell_cap=32768,
            digest_floor=1024,
            shell_timeout_ms=120_000,
            shell_timeout_max_ms=120_000,
        )
        self.send("args", self.ids, seq=0, data=json.dumps(args))
        self.send("end", self.ids)

    def shell(self, command):
        self.start_call("run_shell_command", {"command": command})
        ok, text = None, ""
        while True:
            frame = self.receive()
            if frame["kind"] == "result":
                ok = frame["ok"]
            elif frame["kind"] == "data":
                text += frame["data"]
            elif frame["kind"] == "end":
                return ok, text
            else:
                raise Failed(f"unexpected frame {frame}")

    def close(self):
        self.send("close", 0)
        closed = self.receive()["kind"]
        evidence = self.control_frame()["kind"]
        self.helper.stdin.close()
        status = self.helper.wait(timeout=60)
        self._release()
        check(
            (closed, evidence, status) == ("closed", "terminated", 0),
            "worker closed and termination verified",
            f"{closed} {evidence} {status}",
        )

    def lose_host(self):
        self.control.shutdown(socket.SHUT_RDWR)
        self.helper.stdin.close()
        status = self.helper.wait(timeout=90)
        message = self.helper.stderr.read().decode().strip()
        self._release()
        return status, message

    def lose_helper_and_host(self):
        self.control.shutdown(socket.SHUT_RDWR)
        os.close(self.lease)
        self.released = True
        self.helper.kill()
        status = self.helper.wait(timeout=30)
        self.control.close()
        self.helper.stdin.close()
        self.helper.stdout.close()
        self.helper.stderr.close()
        return status

    def abandon(self):
        """Drop an attachment that a failed check left open, so cleanup can run."""
        if not self.released:
            self.helper.kill()
            self.helper.wait()
            self.helper.stdin.close()
            self._release()

    def _release(self):
        self.released = True
        self.control.close()
        self.helper.stdout.close()
        self.helper.stderr.close()
        os.close(self.lease)


def lifecycle(op, worker_sha):
    name, engine = op.name, op.engine
    op.manage(
        "create", name, "--runtime", engine,
        "--mount", f"{op.project}:/workspace:rw",
        "--grant", "list_directory", "--grant", "read_file",
        "--grant", "run_shell_command",
    )
    report = op.inspect()
    op.image_ref = report["image_ref"]
    check(report["observed_running"] is False, "create leaves the environment stopped")
    check(
        report["worker_build"] == worker_sha,
        "environment worker matches the installed worker",
        f"{report['worker_build']} != {worker_sha}",
    )
    check(
        report["network"] == "off" and report["isolation"] == "verified",
        "network off and isolation verified",
        json.dumps(report),
    )
    op.refuses("stopped environment", "container-attach")

    op.manage("start", name)
    check(op.inspect()["observed_running"] is True, "start runs the environment")

    attachment = Attachment(op)
    ok, text = attachment.shell(
        "id -un; uname -s; pwd; cat README.md; echo guest > from-guest.txt; "
        "echo cached > /deps/marker; "
        "if getent hosts deb.debian.org >/dev/null; then echo net-on; else echo net-off; fi"
    )
    print("     " + text.strip().replace("\n", "\n     "))
    check(
        ok and all(s in text for s in ("agent", "Linux", "/workspace", "Acceptance fixture", "net-off")),
        "guest shell runs as agent in /workspace without network",
        text,
    )
    check(
        (op.project / "from-guest.txt").read_text() == "guest\n",
        "guest write reaches the rw bind",
    )
    ok, text = attachment.shell("exit 7")
    print(f"     {text.strip()!r}")
    check("7" in text, "guest exit status is reported", text)
    attachment.close()

    second = Attachment(op)
    ok, text = second.shell("cat /deps/marker")
    check(ok and "cached" in text, "/deps persists between attachments", text)
    second.close()

    refusals(op)
    interrupted(op)
    pending_exec_close(op)

    op.manage("stop", name)
    check(op.inspect()["observed_running"] is False, "stop stops the environment")
    preview = op.manage("clean", name)
    print("     " + preview.strip())
    check(
        preview.startswith("preview:") and (op.registry / f"{name}.json").exists(),
        "clean without --yes only previews",
    )
    op.manage("clean", name, "--yes")
    check(not (op.registry / f"{name}.json").exists(), "clean removes the record")
    containers = op.engine_run("ps", "-a", "-q", "--filter", f"label=llxprt.env={name}")
    volumes = op.engine_run("volume", "ls", "-q")
    check(
        containers.returncode == 0 and volumes.returncode == 0
        and not containers.stdout.strip() and f"llxprt-env-{name}-" not in volumes.stdout,
        "no container or volume remains",
        containers.stdout + volumes.stdout,
    )
    check((op.project / "from-guest.txt").is_file(), "clean keeps host project files")


def refusals(op):
    record_path = op.registry / f"{op.name}.json"
    original = record_path.read_bytes()
    # Keep the live environment, image and registry in agreement. Only the
    # worker in a private copy of the installation differs.
    alternate = op.work / "alternate-install"
    alternate.mkdir()
    for binary in BINARIES:
        shutil.copy2(op.bin / binary, alternate / binary)
    agent = alternate / "llxprt-code-rs"
    status, _, hits = op.agent(binary=agent)
    check(status == 5 and hits >= 1, "matching installation reaches the connection counter",
          f"exit={status} hits={hits}")
    worker = alternate / "llxprt-code-rs-tools"
    with worker.open("ab") as stream:
        stream.write(b"changed-installation")
    op.refuses("different installed worker", "container-attach", binary=agent)
    worker.unlink()
    op.refuses("missing installed worker", "container-attach", binary=agent)
    check(record_path.read_bytes() == original, "installation refusals preserve the registry record")
    for label, field, value in (
        ("stale worker build", "worker_build", "0" * 64),
        ("stale worker protocol", "protocol", 1),
        ("image drift", "image_digest", "sha256:" + "0" * 64),
    ):
        record = json.loads(original)
        record[field] = value
        record_path.write_text(json.dumps(record))
        try:
            op.refuses(f"{label} (edited record)", "container-attach")
        finally:
            record_path.write_bytes(original)

    lease = os.open(op.registry / f"{op.name}.lease", os.O_CREAT | os.O_RDWR, 0o600)
    fcntl.flock(lease, fcntl.LOCK_EX | fcntl.LOCK_NB)
    try:
        op.refuses("held lease", "container-busy")
    finally:
        os.close(lease)

    bare = op.work / "agent-only"
    bare.mkdir()
    agent_only = bare / "llxprt-code-rs"
    shutil.copy2(op.bin / "llxprt-code-rs", agent_only)
    intruder = op.project / "llxprt-env"
    ran = op.work / "intruder-ran"
    intruder.write_text(f"#!/bin/sh\ntouch '{ran}'\n")
    intruder.chmod(0o755)
    path = f"{op.project}:/usr/bin:/bin"
    op.refuses("missing helper with a same-name project executable", "container-attach",
               binary=agent_only, path=path)
    check(not ran.exists(), "project llxprt-env was never executed")
    intruder.unlink()

    status, envelope, hits = op.agent(binary=agent_only, container=False)
    print(f"     exit={status} {json.dumps(envelope.get('error'))}")
    check(
        status == 5 and hits >= 1,
        "local agent without container components reaches the model endpoint",
        f"exit={status} hits={hits} {envelope}",
    )


def pending_exec_close(op):
    """A clean worker close cannot clear quarantine while a detached exec lives."""
    record = json.loads((op.registry / f"{op.name}.json").read_text())
    idle_inspect = op.engine_run("inspect", "--type", "container", record["container_id"])
    check(idle_inspect.returncode == 0, "inspect reports idle container", idle_inspect.stderr)
    idle_container = json.loads(idle_inspect.stdout)[0]
    print(
        f"     {op.engine} idle inspect ExecIDs "
        f"{'absent' if 'ExecIDs' not in idle_container else json.dumps(idle_container['ExecIDs'])}",
        flush=True,
    )
    attachment = Attachment(op)
    started = op.engine_run("exec", "-d", record["container_id"], "sleep", "120")
    check(started.returncode == 0, "detached runtime exec starts", started.stderr)
    inspected = op.engine_run("inspect", "--type", "container", record["container_id"])
    check(inspected.returncode == 0, "inspect reports detached exec state", inspected.stderr)
    containers = json.loads(inspected.stdout)
    check(len(containers) == 1, "inspect returns exactly the attached container")
    exec_ids = containers[0].get("ExecIDs")
    print(
        f"     {op.engine} inspect ExecIDs "
        f"{'absent' if 'ExecIDs' not in containers[0] else json.dumps(exec_ids)}",
        flush=True,
    )
    check(
        "ExecIDs" not in containers[0] or exec_ids is None or isinstance(exec_ids, list),
        "runtime ExecIDs uses its supported shape",
        repr(exec_ids),
    )
    top = op.engine_run("top", record["container_id"])
    check(
        top.returncode == 0 and "sleep 120" in top.stdout,
        "detached exec appears in live runtime inventory",
        top.stdout + top.stderr,
    )
    attachment.send("close", 0)
    closed = attachment.receive()["kind"]
    evidence = attachment.control_frame()["kind"]
    attachment.helper.stdin.close()
    status = attachment.helper.wait(timeout=60)
    attachment._release()
    check(
        (closed, evidence, status) == ("closed", "diagnostic", 1),
        "pending detached exec prevents verified close",
        f"{closed} {evidence} {status}",
    )
    marker = op.registry / f"{op.name}.active"
    check(marker.exists(), "unverified close retains quarantine marker")
    op.refuses("pending detached exec quarantines attach", "container-quarantined")
    op.manage("stop", op.name)
    check(not marker.exists(), "verified stop clears pending-exec quarantine")
    op.manage("start", op.name)
    record = json.loads((op.registry / f"{op.name}.json").read_text())
    top = op.engine_run("top", record["container_id"])
    check(
        top.returncode == 0 and "sleep 120" not in top.stdout,
        "verified stop removes detached exec descendant",
        top.stdout + top.stderr,
    )


def interrupted(op):
    attachment = Attachment(op)
    attachment.start_call(
        "run_shell_command",
        {
            "command": "printf 'once\\n' >> /workspace/issue466-effect; "
            "sleep 120 </dev/null >/dev/null 2>&1 & "
            "echo $! > /workspace/issue466-child.pid; wait"
        },
    )
    effect = op.project / "issue466-effect"
    deadline = time.monotonic() + 30
    while not effect.exists() and time.monotonic() < deadline:
        time.sleep(0.05)
    check(effect.exists(), "single side effect completes before helper loss")
    record = json.loads((op.registry / f"{op.name}.json").read_text())
    child_top = op.engine_run("top", record["container_id"])
    check(
        child_top.returncode == 0 and "sleep 120" in child_top.stdout,
        "the detached child is present before helper loss",
        child_top.stdout + child_top.stderr,
    )
    status = attachment.lose_helper_and_host()
    check(status != 0, "helper is forcibly lost with the host lease")
    marker = op.registry / f"{op.name}.active"
    check(marker.exists(), "simultaneous helper and host loss leaves quarantine")
    effect = op.project / "issue466-effect"
    check(effect.read_text() == "once\n", "side effect was appended exactly once")

    op.refuses("quarantined environment", "container-quarantined")
    op.refused_manage("start cannot replace a quarantined environment", "start", op.name)
    op.refused_manage("clean cannot remove a quarantined environment", "clean", op.name, "--yes")
    check(marker.exists(), "refused start and clean preserve quarantine")

    op.manage("stop", op.name)
    check(not marker.exists(), "verified stop clears quarantine")
    check(effect.read_text() == "once\n", "stop does not repeat the side effect")
    op.manage("start", op.name)
    check(effect.read_text() == "once\n", "start does not append the side effect again")
    record = json.loads((op.registry / f"{op.name}.json").read_text())
    top = op.engine_run("top", record["container_id"])
    check(
        top.returncode == 0 and "sleep 120" not in top.stdout,
        "verified stop and restart leave no detached child",
        top.stdout + top.stderr,
    )
    attachment = Attachment(op)
    ok, text = attachment.shell("cat /workspace/issue466-effect")
    check(ok and text.strip() == "once", "recovered worker observes one append", text)
    attachment.close()


def installed_worker_sha(prefix):
    sums = {}
    for line in (prefix / "share/llxprt-code-rs/SHA256SUMS").read_text().splitlines():
        digest, path = line.split()
        sums[path] = digest
    for binary in BINARIES:
        actual = hashlib.sha256((prefix / "bin" / binary).read_bytes()).hexdigest()
        check(sums.get(f"bin/{binary}") == actual, f"installed {binary} matches SHA256SUMS")
    return sums["bin/llxprt-code-rs-tools"]


def image_references(op):
    done = op.engine_run("images", "--format", "{{.Repository}}:{{.Tag}}")
    if done.returncode != 0:
        raise Failed(f"{op.engine} images: {done.stderr.strip()}")
    # Podman lists local tags with a `localhost/` prefix.
    return {line.removeprefix("localhost/") for line in done.stdout.split()}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--prefix", required=True, type=Path)
    parser.add_argument("--engine", required=True, choices=("docker", "podman"))
    parser.add_argument("--work", type=Path, help="empty private directory to keep")
    parser.add_argument(
        "--remove-image", action="store_true", help="remove the image tag this run added"
    )
    args = parser.parse_args()
    work = args.work or Path(tempfile.mkdtemp(prefix="llxprt-acceptance-"))
    work = work.resolve()
    name = f"acc-{secrets.token_hex(3)}"
    print(f"engine={args.engine} environment={name} work={work}", flush=True)
    op = None
    images_before = None
    status = 1
    try:
        prefix = args.prefix.resolve()
        worker_sha = installed_worker_sha(prefix)
        op = Operator(prefix, args.engine, work, name)
        op.prepare()
        images_before = image_references(op)
        lifecycle(op, worker_sha)
        status = 0
    except (Failed, OSError, subprocess.TimeoutExpired, json.JSONDecodeError) as error:
        print(f"FAIL {error}", file=sys.stderr)
    finally:
        for attachment in op.attachments if op is not None else ():
            attachment.abandon()
        if op is not None and (op.registry / f"{name}.json").exists():
            # Leave nothing behind after a failed check; report what cannot be removed.
            for command in (("stop", name), ("clean", name, "--yes")):
                try:
                    op.manage(*command)
                except Failed as error:
                    print(f"cleanup: {error}", file=sys.stderr)
        # A tag that predates the run may serve other environments.
        if args.remove_image and op is not None and op.image_ref not in (None, *images_before):
            done = op.engine_run("rmi", op.image_ref)
            if done.returncode == 0:
                print(f"removed image {op.image_ref}")
            else:
                print(f"FAIL removing {op.image_ref}: {done.stderr.strip()}", file=sys.stderr)
                status = 1
    if status == 0:
        if not args.work:
            shutil.rmtree(work)
        print(f"ACCEPTED {args.engine}")
    else:
        print(f"work directory kept: {work}", file=sys.stderr)
    return status


if __name__ == "__main__":
    sys.exit(main())
