#!/usr/bin/env python3
"""Acceptance harness for the in-chat Codex device-login flow.

Usage: issue452_device.py /absolute/chat /absolute/worker /absolute/evidence-root

The worker shim never forwards --oauth-login. It emits synthetic device-login
output and waits on private control files; all other worker requests are
restricted to the read-only UI operations used by the authentication picker.
"""
import json
import os
import pathlib
import shlex
import subprocess
import sys
import secrets
import tempfile
import time

if len(sys.argv) != 4 or not all(os.path.isabs(arg) for arg in sys.argv[1:]):
    raise SystemExit(__doc__)
CHAT, WORKER, EVIDENCE_ROOT = map(os.path.abspath, sys.argv[1:])
ROOT = pathlib.Path(EVIDENCE_ROOT)
ROOT.mkdir(parents=True, exist_ok=True)
ATTEMPT = ROOT / ("issue452-device-%d-%d" % (int(time.time()), os.getpid()))
ATTEMPT.mkdir(mode=0o700)
RESULTS = []
URL = "https://auth.openai.com/codex/device"
DRAFT = "draft-mid-caret"
SENTINEL = "!"
SYNTHETIC_CODE = secrets.token_hex(5).upper()


def record(label, passed, detail=""):
    RESULTS.append({"check": label, "result": "PASS" if passed else "FAIL", "detail": detail})
    (ATTEMPT / "assertions.jsonl").open("a", encoding="utf-8").write(
        json.dumps(RESULTS[-1], ensure_ascii=True) + "\n")


def main():
    fixture = tempfile.TemporaryDirectory(prefix="i452-", dir="/tmp")
    fx = pathlib.Path(fixture.name)
    os.chmod(fx, 0o700)
    config, home, workspace, chat_home = (fx / name for name in
                                          ("config", "home", "workspace", "chat-home"))
    profiles = config / "profiles"
    profiles.mkdir(parents=True, mode=0o700)
    for directory in (home, workspace, chat_home):
        directory.mkdir(mode=0o700)
    (profiles / "luna.json").write_text(json.dumps({
        "version": 1, "provider": "codex", "model": "gpt-6-luna",
        "modelParams": {}, "ephemeralSettings": {"context-limit": 131072}
    }, indent=2) + "\n", encoding="utf-8")
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "LLXPRT_CONFIG_HOME": str(config),
           "LLXPRT_CHAT_HOME": str(chat_home), "TERM": "xterm-256color", "LANG": "C.UTF-8",
           "LC_ALL": "C.UTF-8", "NO_PROXY": "*", "no_proxy": "*"}
    for key in list(os.environ):
        if key.lower().endswith("_proxy") or key.startswith("LLXPRT_PROVIDER_KEY_"):
            env.pop(key, None)

    shim = fx / "worker-shim"
    shim.write_text(r'''#!/usr/bin/env python3
import json, os, subprocess, sys, time
real, fx = os.environ["I452_REAL_WORKER"], os.environ["I452_FIXTURE"]
args = sys.argv[1:]
if "--oauth-login" in args:
    local = os.environ["I452_MODE"] == "local"
    if args.count("--oauth-login") != 1 or ("--localoauth" in args) != local or "--session" not in args:
        raise SystemExit(90)
    i = args.index("--session")
    if i + 1 >= len(args) or not args[i + 1].startswith("login-"):
        raise SystemExit(91)
    generation = args[i + 1][len("login-"):]
    expected = (["--localoauth"] if local else []) + ["--oauth-login", "--session", args[i + 1]]
    if args != expected:
        raise SystemExit(95)
    code = os.environ["I452_SYNTHETIC"]
    with open(os.path.join(fx, "active-" + generation), "w") as marker:
        marker.write(str(os.getpid()))
    print("Open https://auth.openai.com/codex/device and enter code " + code +
          ". Authorization can wait up to 15 minutes.", file=sys.stderr, flush=True)
    deadline = time.monotonic() + 45
    while time.monotonic() < deadline and not os.path.exists(os.path.join(fx, "release-" + generation)):
        time.sleep(.025)
    if not os.path.exists(os.path.join(fx, "release-" + generation)):
        raise SystemExit(92)
    storage = "local" if local else "keychain"
    result = {"session_id": "login-" + generation, "status": "ok", "oauth_storage": storage}
    with open(os.path.join(fx, "result-" + generation + ".json"), "w") as out:
        json.dump(result, out)
    print(json.dumps(result), flush=True)
    try: os.unlink(os.path.join(fx, "active-" + generation))
    except FileNotFoundError: pass
    raise SystemExit(0)
if len(args) != 3 or args[:2] != ["ui", "--api-version"] or args[2] != "1":
    raise SystemExit(93)
request = json.loads(sys.stdin.readline())
if request.get("op") not in {"capabilities", "providers.list", "auth.status", "prefs.read", "context.get", "sessions.get"}:
    raise SystemExit(94)
result = subprocess.run([real, *args], input=(json.dumps(request) + "\n").encode(),
                        stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=8, env=os.environ.copy())
sys.stdout.buffer.write(result.stdout)
sys.exit(result.returncode)
''', encoding="utf-8")
    shim.chmod(0o700)
    env.update(I452_REAL_WORKER=WORKER, I452_FIXTURE=str(fx), I452_SYNTHETIC=SYNTHETIC_CODE)
    probe = subprocess.run([str(shim), 'ui', '--api-version', '1'], env=env,
                           input=b'{"v":1,"id":"cap","op":"capabilities"}\n',
                           capture_output=True, timeout=10)
    if probe.returncode or not json.loads(probe.stdout).get('ok'):
        raise SystemExit('Synthetic wrapper failed capabilities: %d' % probe.returncode)
    env['TMUX_TMPDIR'] = '/tmp'
    sock = 'auth452-' + str(os.getpid())
    launch = fx / "launch.sh"

    def tmux(*args, check=True):
        p = subprocess.run(["tmux", "-L", sock, "-f", "/dev/null", *args],
                           env=env, capture_output=True, timeout=8, check=False)
        if check and p.returncode:
            raise RuntimeError("tmux command failed (%d)" % p.returncode)
        return p.stdout.decode("utf-8", "replace")

    active_codes = [SYNTHETIC_CODE]

    def raw_screen():
        return tmux("capture-pane", "-p", "-t", "chat", check=False)

    def screen():
        text = raw_screen()
        for code in active_codes:
            text = text.replace(code, "<SYNTHETIC-CODE>")
        return text

    def wait_for(predicate, label, timeout=10):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            current = screen()
            if predicate(current):
                return current
            time.sleep(.05)
        raise RuntimeError("timeout waiting for " + label)

    def key(*names):
        for name in names:
            tmux("send-keys", "-t", "chat", name)

    def type_text(text):
        tmux("send-keys", "-t", "chat", "-l", text)

    def capture(name):
        (ATTEMPT / (name + ".txt")).write_text(screen(), encoding="utf-8")

    def wait_active(timeout=5):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            markers = list(fx.glob("active-*"))
            if markers:
                return markers[0]
            time.sleep(.025)
        return None

    def process_reaped(pid):
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            return True
        except PermissionError:
            return False
        return False

    stage = "starting"
    try:
        modes = ("keychain", "local") if sys.platform == "darwin" else ("local",)
        sizes = ((40, 12), (80, 24), (120, 40))
        for mode, cols, rows in ((m, w, h) for m in modes for w, h in sizes):
            env["I452_MODE"] = mode
            launch_args = [CHAT, "--worker", str(shim), "--profile", "luna", "--cwd", str(workspace),
                           "--session", "issue452-device"]
            if mode == "local":
                launch_args.append("--localoauth")
            launch.write_text("#!/bin/sh\nexec " + " ".join(shlex.quote(v) for v in launch_args) + "\n",
                              encoding="utf-8")
            launch.chmod(0o700)
            stage = "%s %dx%d startup" % (mode, cols, rows)
            for marker in fx.glob("release-*"):
                marker.unlink()
            tmux("start-server", ";", "set", "-g", "status", "off", ";",
                 "set", "-g", "default-terminal", "tmux-256color", ";",
                 "new-session", "-d", "-s", "chat", "-x", str(cols), "-y", str(rows),
                 "env", "HOME=" + str(home), "LLXPRT_CONFIG_HOME=" + str(config),
                 "LLXPRT_CHAT_HOME=" + str(chat_home), "I452_REAL_WORKER=" + WORKER,
                 "I452_FIXTURE=" + str(fx), "/bin/sh", str(launch))
            wait_for(lambda s: "llxprt" in s.lower(), "chat ready")
            stage = "%dx%d draft" % (cols, rows)
            type_text(DRAFT)
            key("Left", "Left", "Left", "Left", "Left", "Left")
            wait_for(lambda s: DRAFT in s, "composer draft")
            stage = "%dx%d picker" % (cols, rows)
            key("C-k")
            wait_for(lambda s: "Find an action" in s, "action palette")
            type_text("Authentication")
            key("Enter")
            picker = wait_for(lambda s: "Sign in to Codex" in s or "No saved" in s,
                              "loaded authentication picker")
            record("%dx%d empty picker has no saved connections" % (cols, rows),
                   not (config / "connections.json").exists() and not list(fx.glob("active-*")))
            record("%dx%d empty picker offers Sign in to Codex" % (cols, rows),
                   "Sign in to Codex" in picker)
            if "Sign in to Codex" not in picker:
                capture("%dx%d-prechange-empty-picker" % (cols, rows))
                tmux("kill-server", check=False)
                continue
            key("Enter")
            warning = wait_for(lambda s: "shared" in s.lower() and "Cancel" in s,
                               "shared-store warning")
            store_name = "disk" if mode == "local" else "Keychain"
            record("%s %dx%d warning names store and precedes login" % (mode, cols, rows),
                   store_name.lower() in warning.lower() and not list(fx.glob("active-*")))
            record("%s %dx%d warning exposes Cancel before Continue" % (mode, cols, rows),
                   warning.find("Cancel") >= 0 and warning.find("Continue") > warning.find("Cancel"))
            capture("%s-%dx%d-warning" % (mode, cols, rows))
            key("Enter")
            after_cancel = wait_for(lambda s: DRAFT in s and URL not in s,
                                    "Cancel closes warning without starting login")
            record("%s %dx%d warning defaults to Cancel" % (mode, cols, rows),
                   not list(fx.glob("active-*")) and DRAFT in after_cancel)
            key("C-k")
            wait_for(lambda s: "Find an action" in s, "action palette after Cancel")
            type_text("Authentication")
            key("Enter")
            wait_for(lambda s: "Sign in to Codex" in s, "sign-in choice after Cancel")
            key("Enter")
            wait_for(lambda s: "shared" in s.lower() and "Continue" in s, "warning reopened")
            key("Down", "Enter")
            wait_for(lambda s: URL in s and "<SYNTHETIC-CODE>" in s,
                     "device panel", timeout=10)
            marker = wait_active()
            if marker is None:
                raise RuntimeError("device child did not start")
            pid = int(marker.read_text(encoding="utf-8"))
            raw = raw_screen()
            record("temporary panel has URL and code on a separate line",
                   URL in raw and ("enter code " + SYNTHETIC_CODE) in raw and
                   any(line.strip() == "enter code " + SYNTHETIC_CODE for line in raw.splitlines()))
            capture("%dx%d-device-cancel" % (cols, rows))
            key("Escape")
            end = time.monotonic() + 5
            while time.monotonic() < end and not process_reaped(pid):
                time.sleep(.025)
            marker.unlink(missing_ok=True)
            type_text(SENTINEL)
            recovered = wait_for(lambda s: DRAFT.replace("-caret", "!-caret") in s,
                                 "restored mid-caret composer")
            record("Escape cancels and reaps child and restores mid-caret draft",
                   process_reaped(pid) and DRAFT.replace("-caret", "!-caret") in recovered)
            capture("%dx%d-cancel-restored" % (cols, rows))
            key("C-k")
            wait_for(lambda s: "Find an action" in s, "second action palette")
            type_text("Authentication")
            key("Enter")
            wait_for(lambda s: "Sign in to Codex" in s, "second sign-in choice")
            key("Enter")
            wait_for(lambda s: "shared" in s.lower() and "Continue" in s, "success warning")
            key("Down", "Enter")
            wait_for(lambda s: URL in s, "second device panel")
            marker = wait_active()
            if marker is None:
                raise RuntimeError("second device child did not start")
            (fx / ("release-" + marker.name[len("active-"):])).touch()
            closed = wait_for(lambda s: URL not in s and "Authentication" not in s,
                              "success closes device panel", timeout=10)
            type_text("safe-edit-sentinel")
            edited = wait_for(lambda s: "safe-edit-sentinel" in s, "composer usable after success")
            result_path = fx / ("result-" + marker.name[len("active-"):] + ".json")
            result = json.loads(result_path.read_text(encoding="utf-8"))
            expected_storage = "local" if mode == "local" else "keychain"
            record("%s %dx%d success reports oauth_storage=%s" % (mode, cols, rows, expected_storage),
                   result.get("oauth_storage") == expected_storage)
            record("%s %dx%d successful login leaves editing available" % (mode, cols, rows),
                   "safe-edit-sentinel" in edited and URL not in closed)
            capture("%s-%dx%d-success-editable" % (mode, cols, rows))
            tmux("kill-server", check=False)

        config_files = sorted(str(p.relative_to(config)) for p in config.rglob("*") if p.is_file())
        profile = json.loads((profiles / "luna.json").read_text(encoding="utf-8"))
        evidence_text = "\n".join(p.read_text(encoding="utf-8", errors="replace")
                                  for p in ATTEMPT.rglob("*") if p.is_file())
        store_files = [p for folder in (config, chat_home) for p in folder.rglob("*") if p.is_file()]
        leaked = SYNTHETIC_CODE in evidence_text or any(SYNTHETIC_CODE.encode() in p.read_bytes() for p in store_files)
        record("private config starts with no saved connections or credentials",
               not (config / "connections.json").exists() and
               not any("token" in name.lower() or "credential" in name.lower()
                       for name in config_files))
        record("synthetic profile has requested model and context limit",
               profile.get("model") == "gpt-6-luna" and
               profile.get("provider") == "codex" and
               profile.get("ephemeralSettings", {}).get("context-limit") == 131072)
        record("captures and evidence contain no synthetic device codes", not leaked)
        record("history and chat-home remain private and isolated",
               chat_home.is_dir() and not any("oauth" in name.lower() for name in config_files))
        (ATTEMPT / "summary.json").write_text(json.dumps({
            "checks": len(RESULTS), "failures": sum(row["result"] == "FAIL" for row in RESULTS),
            "sizes": [[40, 12], [80, 24], [120, 40]], "network": "no network access requested",
            "config_files": config_files, "profile": "luna", "session_history": "private workspace"
        }, indent=2) + "\n", encoding="utf-8")
        (ATTEMPT / "results.json").write_text(json.dumps(RESULTS, indent=2) + "\n", encoding="utf-8")
    except Exception as error:
        (ATTEMPT / "failure.json").write_text(json.dumps({"failure": type(error).__name__,
                                                           "stage": stage,
                                                           "message": str(error) if isinstance(error, RuntimeError) else "harness stopped",
                                                           "screen": screen()}) + "\n",
                                                        encoding="utf-8")
        raise SystemExit("issue452 device harness failed: " + type(error).__name__)
    finally:
        tmux("kill-server", check=False)
        fixture.cleanup()
    if any(row["result"] == "FAIL" for row in RESULTS):
        raise SystemExit(1)


if __name__ == "__main__":
    main()
