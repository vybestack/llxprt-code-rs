#!/usr/bin/env python3
"""Stock-release #452 local-oauth instructions-only journey.

Usage: python3 issue452_instructions.py /absolute/chat /absolute/worker /absolute/evidence-root
Each run creates a fresh attempt directory under evidence-root.
"""
import hashlib
import json
import os
import pathlib
import re
import shlex
import subprocess
import sys
import tempfile
import time

if len(sys.argv) != 4 or not all(os.path.isabs(arg) for arg in sys.argv[1:]):
    raise SystemExit(__doc__)
CHAT, WORKER, EVIDENCE_ROOT = map(os.path.abspath, sys.argv[1:])
ROOT = pathlib.Path(EVIDENCE_ROOT)
ROOT.mkdir(parents=True, exist_ok=True)
ATTEMPT = ROOT / (time.strftime("attempt-%Y%m%dT%H%M%SZ", time.gmtime()) + "-%d" % os.getpid())
ATTEMPT.mkdir(mode=0o700)
OUT = ATTEMPT
CONNECTION = "synthetic-codex-instructions"
ENDPOINT = "https://example.invalid/v1"
INSTRUCTION = "Run the worker with --localoauth --oauth-login to sign in."
COMMAND = "--localoauth --oauth-login"
DRAFT = "unsubmitted instructions draft"
RESULTS = []


def digest(path):
    h = hashlib.sha256()
    with open(path, "rb") as source:
        for chunk in iter(lambda: source.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def check(name, passed, detail=""):
    row = {"check": name, "result": "PASS" if passed else "FAIL", "detail": detail}
    RESULTS.append(row)
    with (OUT / "assertions.jsonl").open("a", encoding="utf-8") as f:
        f.write(json.dumps(row, ensure_ascii=False) + "\n")
    print(row["result"], name, detail)


def main():
    fx = pathlib.Path(tempfile.mkdtemp(prefix="issue452-instructions-", dir=str(OUT)))
    os.chmod(fx, 0o700)
    config, home, cwd, chat_home = (fx / n for n in ("config", "home", "workspace", "chat-home"))
    for path in (config, home, cwd, chat_home):
        path.mkdir(mode=0o700)
    profiles = config / "profiles"
    profiles.mkdir(mode=0o700)
    socket_dir = pathlib.Path("/tmp")
    env = {}
    env.update(HOME=str(home), LLXPRT_CONFIG_HOME=str(config), LLXPRT_CHAT_HOME=str(chat_home),
               TERM="xterm-256color", LANG="C.UTF-8", LC_ALL="C.UTF-8", TMUX_TMPDIR=str(socket_dir),
               PATH=os.environ["PATH"])
    (OUT / "environment.json").write_text(json.dumps({"HOME": str(home), "config": str(config),
        "preferences": str(chat_home), "workspace": str(cwd), "tmux_tmpdir": str(socket_dir),
        "network": "no provider is called; synthetic endpoint is example.invalid",
        "login": "auth.login queried for instructions only; no CLI login or logout"}, indent=2) + "\n")

    def ui(op, data, ident):
        request = {"v": 1, "id": ident, "op": op, "data": data}
        proc = subprocess.run([WORKER, "ui", "--api-version", "1"], input=json.dumps(request).encode(),
                              capture_output=True, env=env, timeout=10, check=False)
        (OUT / ("worker-" + ident + ".json")).write_text(json.dumps({"exit": proc.returncode,
            "request": request, "stdout": proc.stdout.decode("utf-8", "replace"),
            "stderr": proc.stderr.decode("utf-8", "replace")}, indent=2) + "\n")
        reply = json.loads(proc.stdout)
        if proc.returncode != 0 or not reply.get("ok"):
            raise RuntimeError("worker UI operation failed: " + json.dumps(reply))
        return reply["data"]

    saved = ui("providers.save", {"name": CONNECTION, "implementation": "codex", "api": "responses",
        "endpoint": ENDPOINT, "auth_source": {"kind": "local-oauth"}}, "save-connection")
    if saved.get("id") != CONNECTION or saved.get("auth_source", {}).get("kind") != "local-oauth":
        raise AssertionError("providers.save did not persist the requested synthetic connection: " + repr(saved))
    (profiles / "instructions-only.json").write_text(json.dumps({"version": 1, "provider": "openai",
        "model": "unused-instructions-test", "modelParams": {}, "ephemeralSettings": {
            "base-url": ENDPOINT}}, indent=2) + "\n", encoding="utf-8")
    saved_json = json.loads((config / "connections.json").read_text())
    items = saved_json.get("items", [])
    check("worker saved only the synthetic codex responses local-oauth connection",
          len(items) == 1 and items[0].get("id") == CONNECTION and items[0].get("implementation") == "codex"
          and items[0].get("api") == "responses" and items[0].get("auth_source", {}).get("kind") == "local-oauth"
          and items[0].get("endpoint") == ENDPOINT, json.dumps(saved_json, sort_keys=True))

    def tmux(*args, check_status=True):
        proc = subprocess.run(["tmux", "-L", "i452" + str(os.getpid()), "-f", "/dev/null", *args],
                              capture_output=True, env=env, timeout=10, check=False)
        if check_status and proc.returncode:
            raise RuntimeError("tmux %r failed: %s" % (args, proc.stderr.decode("utf-8", "replace")))
        return proc.stdout.decode("utf-8", "replace")

    def screen():
        return tmux("capture-pane", "-p", "-t", "chat", check_status=False)

    def wait_for(predicate, label, timeout=12):
        end = time.monotonic() + timeout
        stable = 0
        latest = ""
        while time.monotonic() < end:
            latest = screen()
            if predicate(latest):
                stable += 1
                if stable >= 2:
                    return latest
            else:
                stable = 0
            time.sleep(.05)
        raise RuntimeError("timed out waiting for %s\n%s" % (label, latest))

    def wait_text(text, present=True):
        return wait_for(lambda current: (text in current) == present, repr(text))

    def key(*keys):
        for item in keys:
            tmux("send-keys", "-t", "chat", item)

    def type_text(text):
        tmux("send-keys", "-t", "chat", "-l", text)

    def sanitized(text):
        for private in (str(fx), str(config), str(home), str(cwd), str(chat_home), ENDPOINT):
            text = text.replace(private, "<PRIVATE>")
        return text

    def capture(size, state):
        text = sanitized(screen())
        (OUT / ("%s-%dx%d.txt" % (state, *size))).write_text(text, encoding="utf-8")
        return text

    # Keep an early startup failure visible in the pane and retain its stderr.
    launcher = fx / "launch.sh"
    startup_log = fx / "startup.log"
    launcher.write_text("#!/bin/sh\n" + "exec " + " ".join(shlex.quote(value) for value in
        (CHAT, "--worker", WORKER, "--profile", "instructions-only", "--cwd", str(cwd),
         "--session", "issue452-instructions", "--localoauth")) +
        " 2>" + shlex.quote(str(startup_log)) + "\\n", encoding="utf-8")
    launcher.chmod(0o700)
    # tmux's `new-session` command remains inside a private server, with no desktop client.
    try:
        for cols, rows in ((120, 40), (80, 24), (40, 12)):
            tmux("start-server", ";", "set", "-g", "status", "off", ";",
                 "set", "-s", "escape-time", "10", ";",
                 "set", "-g", "default-terminal", "tmux-256color", ";",
                 "new-session", "-d", "-s", "chat", "-x", str(cols), "-y", str(rows),
                 "env", "HOME=" + str(home), "LLXPRT_CONFIG_HOME=" + str(config),
                 "LLXPRT_CHAT_HOME=" + str(chat_home), "/bin/sh", str(launcher))
            wait_text("llxprt")
            type_text(DRAFT)
            wait_text(DRAFT)
            capture((cols, rows), "before")
            key("C-k")
            wait_text("Find an action")
            type_text("Authentication")
            wait_for(lambda s: "Authentication" in s and "Find an action" in s, "Authentication action")
            key("Enter")
            wait_text("Find an action", False)
            wait_text(CONNECTION)
            capture((cols, rows), "active")
            key("Enter")
            status = wait_text("Method: local-oauth · credential absent")
            capture((cols, rows), "status-missing-file")
            check("%dx%d status reports absent local-oauth credential and verification state" % (cols, rows),
                  "credential absent" in status and "not verified" in status, status.strip())
            key("Down", "Enter")
            instructions = wait_text("Run the worker with")
            captured = capture((cols, rows), "instructions")
            normalized = re.sub(r"\s+", " ", instructions)
            check("%dx%d full worker command is legible in instructions" % (cols, rows),
                  COMMAND in normalized and "Run the worker with" in normalized, normalized.strip())
            check("%dx%d screen contains no private configuration values" % (cols, rows),
                  "<PRIVATE>" not in captured, captured)
            key("Escape")
            wait_text("Authentication", False)
            type_text("!")
            recovered = wait_text(DRAFT + "!")
            capture((cols, rows), "recovered")
            check("%dx%d Escape restores composer focus and draft" % (cols, rows), DRAFT + "!" in recovered, sanitized(recovered.strip()))
            tmux("kill-server", check_status=False)

        # The UI query is intentionally error-shaped; it only returns instructions and must not create auth state.
        request = {"v": 1, "id": "instruction-only", "op": "auth.login", "data": {"id": CONNECTION, "revision": saved["revision"]}}
        proc = subprocess.run([WORKER, "ui", "--api-version", "1"], input=json.dumps(request).encode(),
                              capture_output=True, env=env, timeout=10, check=False)
        reply = json.loads(proc.stdout)
        (OUT / "instruction-only-ui-query.json").write_text(json.dumps({"exit": proc.returncode,
            "request": request, "reply": reply}, indent=2) + "\n")
        check("auth.login returns instruction-only auth_login_required without login", proc.returncode == 2 and
              reply.get("error", {}).get("code") == "auth_login_required" and
              "--localoauth --oauth-login" in reply.get("error", {}).get("message", ""), json.dumps(reply))
        forbidden = [p for p in (config / "oauth", home / ".config" / "codex") if p.exists()]
        credential_files = [p for p in config.rglob("*") if p.is_file() and
                            any(word in p.name.lower() for word in ("token", "credential", "oauth"))]
        check("no credential store or token file was created", not forbidden and not credential_files,
              json.dumps({"forbidden": [str(p) for p in forbidden], "credential_files": [str(p) for p in credential_files]}))
        (OUT / "final-state.json").write_text(json.dumps({"config_files": sorted(str(p.relative_to(config))
            for p in config.rglob("*") if p.is_file()), "preferences_exist": chat_home.exists(),
            "credential_files": [str(p.relative_to(config)) for p in credential_files]}, indent=2) + "\n")
        (OUT / "results.json").write_text(json.dumps(RESULTS, indent=2) + "\n")
        failed = [item for item in RESULTS if item["result"] == "FAIL"]
        print(json.dumps({"attempt": str(OUT), "checks": len(RESULTS),
                          "failures": len(failed), "status": "FAIL" if failed else "PASS"}, indent=2))
    except Exception as error:
        (OUT / "failure.json").write_text(json.dumps({"error": str(error), "screen": sanitized(screen()),
            "startup_log": startup_log.read_text(encoding="utf-8", errors="replace") if startup_log.exists() else "",
            "checks": RESULTS}, indent=2) + "\n")
        (OUT / "results.json").write_text(json.dumps(RESULTS, indent=2) + "\n")
        raise
    finally:
        tmux("kill-server", check_status=False)
        (OUT / "fixture-path.txt").write_text(str(fx) + "\n")
    if any(item["result"] == "FAIL" for item in RESULTS):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
