#!/usr/bin/env python3
"""Verify held-open Chat Completions streaming with stock release binaries.

Usage: python3 issue455_stock_stream.py /absolute/chat /absolute/worker /absolute/evidence-dir
"""
import json
import os
import pathlib
import subprocess
import sys
import tempfile
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT, WORKER, EVIDENCE = map(os.path.abspath, sys.argv[1:4])
OUT = pathlib.Path(EVIDENCE)
OUT.mkdir(parents=True, exist_ok=True)
PROMPT = "stream the held reply"
FIRST = "FIRST_FRAGMENT"
FINAL = "_FINAL_TEXT"
REPLY = FIRST + FINAL
FIRST_VISIBLE = threading.Event()
FINAL_RELEASED = threading.Event()
REQUESTS = []


def main():
    with tempfile.TemporaryDirectory(prefix="issue455-stock-stream-") as temp:
        fx = pathlib.Path(temp)
        os.chmod(fx, 0o700)
        config, home, cwd = fx / "config", fx / "home", fx / "cwd"
        profiles = config / "profiles"
        profiles.mkdir(parents=True, mode=0o700)
        home.mkdir(mode=0o700)
        cwd.mkdir(mode=0o700)
        sock = str(fx / "tmux.sock")
        stty_before, stty_after = fx / "stty-before", fx / "stty-after"

        class Provider(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def do_POST(self):
                if self.path != "/v1/chat/completions":
                    self.send_error(404)
                    return
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    chunks = []
                    total = 0
                    while True:
                        line = self.rfile.readline(128)
                        if not line or len(line) >= 128:
                            self.send_error(400)
                            return
                        try:
                            size = int(line.split(b";", 1)[0].strip(), 16)
                        except ValueError:
                            self.send_error(400)
                            return
                        if size == 0:
                            self.rfile.readline(128)
                            break
                        total += size
                        if total > 1024 * 1024:
                            self.send_error(413)
                            return
                        chunk = self.rfile.read(size)
                        if len(chunk) != size or self.rfile.read(2) != b"\r\n":
                            self.send_error(400)
                            return
                        chunks.append(chunk)
                    body = b"".join(chunks)
                else:
                    length = int(self.headers.get("Content-Length", "0"))
                    if length > 1024 * 1024:
                        self.send_error(413)
                        return
                    body = self.rfile.read(length)
                    if len(body) != length:
                        self.send_error(400)
                        return
                try:
                    request = json.loads(body)
                    REQUESTS.append(request)
                except (ValueError, TypeError):
                    self.send_error(400)
                    return
                chunks = [
                    {"id": "issue455", "object": "chat.completion.chunk", "created": 1,
                     "model": "issue455", "choices": [{"index": 0, "delta": {"content": FIRST}, "finish_reason": None}]},
                    {"id": "issue455", "object": "chat.completion.chunk", "created": 1,
                     "model": "issue455", "choices": [{"index": 0, "delta": {"content": FINAL}, "finish_reason": None}]},
                    {"id": "issue455", "object": "chat.completion.chunk", "created": 1,
                     "model": "issue455", "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                ]
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(("data: " + json.dumps(chunks[0]) + "\n\n").encode())
                self.wfile.flush()
                if not FIRST_VISIBLE.wait(20):
                    return
                self.wfile.write(("data: " + json.dumps(chunks[1]) + "\n\ndata: " + json.dumps(chunks[2]) +
                                  "\n\ndata: [DONE]\n\n").encode())
                self.wfile.flush()
                FINAL_RELEASED.set()

            def log_message(self, *_args):
                pass

        server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        endpoint = "http://127.0.0.1:%d/v1" % server.server_port
        (profiles / "stock-stream.json").write_text(json.dumps({
            "version": 1,
            "provider": "openai",
            "model": "issue455",
            "modelParams": {},
            "ephemeralSettings": {
                "base-url": endpoint,
                "auth-key": "not-a-credential",
                "streaming": "enabled",
            },
        }))
        env = dict(os.environ, HOME=str(home), LLXPRT_CONFIG_HOME=str(config),
                   LLXPRT_CHAT_HOME=str(home / ".llxprt-chat"), LLXPRT_CODE_RS_BIN=WORKER,
                   TERM="xterm-256color", PATH=os.environ["PATH"])
        for key in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env.pop(key, None)

        def tmux(*args, check=True):
            p = subprocess.run(["tmux", "-u", "-S", sock, "-f", "/dev/null", *args], env=env,
                               capture_output=True, check=False)
            if check and p.returncode:
                raise RuntimeError("tmux %r: %s" % (args, p.stderr.decode()))
            return p.stdout.decode("utf-8", "replace")

        def screen():
            return tmux("capture-pane", "-p", "-t", "stream")

        def wait(text, present=True, timeout=15):
            end = time.monotonic() + timeout
            while time.monotonic() < end:
                current = screen()
                if (text in current) == present:
                    return current
                time.sleep(.05)
            raise RuntimeError("screen timeout for %r present=%s\n%s" % (text, present, screen()))

        def keys(*names):
            for name in names:
                tmux("send-keys", "-t", "stream", name)

        def type_text(text):
            tmux("send-keys", "-t", "stream", "-l", text)

        def capture(name):
            (OUT / (name + ".txt")).write_text(screen())

        def check(label, ok, detail=""):
            result = {"assertion": label, "result": "PASS" if ok else "FAIL", "detail": detail}
            with (OUT / "assertions.jsonl").open("a") as f:
                f.write(json.dumps(result) + "\n")
            if not ok:
                raise AssertionError(result)
            print("PASS", label, detail)

        wrapper = fx / "launch-chat.sh"
        wrapper.write_text(
            "#!/bin/sh\n"
            f"stty -g > {stty_before}\n"
            f"{CHAT} --profile stock-stream --worker {WORKER} --cwd {cwd} --session issue455-stream\n"
            "status=$?\n"
            f"stty -g > {stty_after}\n"
            "exit $status\n"
        )
        wrapper.chmod(0o700)
        try:
            tmux("start-server", ";", "set", "-g", "status", "off", ";",
                 "set", "-g", "default-terminal", "tmux-256color", ";",
                 "new-session", "-d", "-s", "stream", "-x", "100", "-y", "30",
                 "env", "HOME=" + str(home), "LLXPRT_CONFIG_HOME=" + str(config), str(wrapper))
            wait("llxprt")
            type_text(PROMPT)
            keys("Enter")
            first_screen = wait(FIRST)
            capture("01-first-fragment-held")
            check("first SSE fragment is rendered before final release", FIRST in first_screen and FINAL not in first_screen)
            FIRST_VISIBLE.set()
            final_screen = wait(REPLY, timeout=20)
            if not FINAL_RELEASED.wait(5):
                raise RuntimeError("provider did not release final SSE chunks")
            capture("02-final-released")
            check("final reply is rendered", REPLY in final_screen)
            check("final suffix is rendered exactly once", final_screen.count(FINAL) == 1,
                  "count=%d" % final_screen.count(FINAL))
            check("one exact user request reached local provider", len(REQUESTS) == 1 and
                  REQUESTS[0]["messages"][-1]["content"] == PROMPT)
            wait("running", present=False, timeout=30)
            def worker_op(op, **data):
                request = {"v": 1, "id": "reopen-probe", "op": op, **data}
                proc = subprocess.run([WORKER, "ui", "--api-version", "1"], input=json.dumps(request).encode(),
                                      capture_output=True, env=env, check=False)
                result = json.loads(proc.stdout)
                (OUT / ("probe-" + op.replace(".", "-") + ".json")).write_text(
                    json.dumps({"status": proc.returncode, "reply": result}, indent=2) + "\n")
                if proc.returncode != 0:
                    raise RuntimeError("worker probe failed: %s" % result)
                return result["data"]
            persisted = worker_op("sessions.get", session="issue455-stream")
            check("session exists after stream success", bool(persisted.get("branch_heads")),
                  json.dumps(persisted.get("branch_heads")))
            branch = persisted["branch_heads"][0]["branch_id"]
            page = worker_op("history.page", session="issue455-stream", branch=branch,
                             mode="tail", byte_limit=16384)
            joined = "".join(item["text"] for item in page.get("slices", []))
            check("history page contains committed streamed reply", REPLY in joined, joined)
            keys("C-c")
            end = time.monotonic() + 10
            while time.monotonic() < end and not stty_after.is_file():
                time.sleep(.05)
            check("parent shell captured stty state before and after first quit",
                  stty_before.is_file() and stty_after.is_file())
            before, after = stty_before.read_text().strip(), stty_after.read_text().strip()
            check("terminal modes are restored after first quit", before == after,
                  "before==after: %s" % (before == after))
            tmux("kill-session", "-t", "stream", check=False)
            stty_after.unlink(missing_ok=True)
            tmux("new-session", "-d", "-s", "stream", "-x", "100", "-y", "30",
                 "env", "HOME=" + str(home), "LLXPRT_CONFIG_HOME=" + str(config), str(wrapper))
            reopened = wait(REPLY, timeout=20)
            capture("03-history-reopened")
            check("reopened named session contains streamed final reply", REPLY in reopened)
            keys("C-c")
            end = time.monotonic() + 10
            while time.monotonic() < end and not stty_after.is_file():
                time.sleep(.05)
            check("reopened parent shell captured stty after quit", stty_after.is_file())
            if stty_after.is_file():
                after_reopen = stty_after.read_text().strip()
                check("terminal modes are restored after reopened quit", before == after_reopen,
                      "before==after: %s" % (before == after_reopen))
            (OUT / "run.json").write_text(json.dumps({"chat": CHAT, "worker": WORKER,
                "endpoint": endpoint, "request_count": len(REQUESTS),
                "stty_before": before, "stty_after_first_quit": after,
                "stty_after_reopen_quit": after_reopen}, indent=2) + "\n")
        except Exception as error:
            (OUT / "failure.json").write_text(json.dumps({
                "error": str(error), "screen": screen(), "request_count": len(REQUESTS),
            }, indent=2) + "\n")
            raise
        finally:
            FIRST_VISIBLE.set()
            tmux("kill-server", check=False)
            server.shutdown()
            server.server_close()


if __name__ == "__main__":
    main()
