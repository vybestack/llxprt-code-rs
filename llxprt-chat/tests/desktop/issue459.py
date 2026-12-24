#!/usr/bin/env python3
"""Run the #459 native terminal exercise with the stock release binaries."""

import http.server
import json
import os
import pathlib
import shlex
import subprocess
import tempfile
import termios
import threading
import time
import tty

ROOT = pathlib.Path.cwd()
CHAT = ROOT / "llxprt-chat/target/release/llxprt-chat"
WORKER = ROOT / "target/release/llxprt-code-rs"
PROMPT = "native terminal check"
LINK = "https://example.invalid/issue459"
REPLY = (
    "## Desktop terminal exercise\n\n"
    "Synthetic reply. This link is harmless: [open the local recorder]"
    f"({LINK}).\n\nNo outside network is used by this exercise."
)


def flag_state(attrs):
    local = attrs[3]
    input_flags = attrs[0]
    return {
        "ICANON": bool(local & termios.ICANON),
        "ECHO": bool(local & termios.ECHO),
        "ISIG": bool(local & termios.ISIG),
        "IXON": bool(input_flags & termios.IXON),
    }


def read_probe_line(fd, expected):
    count = 0
    matched = True
    while True:
        chunk = os.read(fd, 1)
        if not chunk:
            return count, False
        if chunk in (b"\n", b"\r"):
            return count, matched and count == len(expected)
        if count < len(expected) and chunk != expected[count:count + 1]:
            matched = False
        elif count >= len(expected):
            matched = False
        count += 1


def read_probe_paste(fd, expected):
    start, end = b"\x1b[200~", b"\x1b[201~"
    head = bytearray()
    tail = bytearray()
    started = False
    decided = False
    count = 0
    matched = True

    def payload_byte(value):
        nonlocal count, matched
        if count >= len(expected) or value != expected[count]:
            matched = False
        count += 1

    while True:
        chunk = os.read(fd, 1)
        if not chunk:
            return count, False, "incomplete"
        if chunk == b"\x03":
            raise KeyboardInterrupt
        if chunk in (b"\r", b"\n"):
            if not decided:
                framing = "incomplete" if start.startswith(head) else "stripped"
                for value in head:
                    payload_byte(value)
                return count, matched and count == len(expected), framing
            if not started:
                return count, matched and count == len(expected), "stripped"
            if tail == end:
                return count, matched and count == len(expected), "framed"
            for value in tail:
                payload_byte(value)
            return count, matched and count == len(expected), "incomplete"
        value = chunk[0]
        if not decided:
            head.append(value)
            if head == start:
                started = True
                decided = True
                head.clear()
            elif not start.startswith(head):
                decided = True
                for byte in head:
                    payload_byte(byte)
                head.clear()
            continue
        if not started:
            payload_byte(value)
            continue
        tail.append(value)
        while tail and not end.startswith(tail):
            payload_byte(tail.pop(0))


def probe_only():
    expected = b"native terminal check"
    if not os.isatty(0) or not os.isatty(1):
        raise SystemExit("probe requires a foreground TTY")
    fd = 0
    if os.tcgetpgrp(fd) != os.getpgrp():
        raise SystemExit("probe requires a foreground TTY")
    original = termios.tcgetattr(fd)
    before = flag_state(original)
    raw_flags = before
    after = before
    line_count = raw_count = 0
    line_match = raw_match = False
    framing = "incomplete"
    enabled = False
    interrupted = False
    input_error = False
    try:
        line_attrs = termios.tcgetattr(fd)
        line_attrs[3] &= ~termios.ECHO
        termios.tcsetattr(fd, termios.TCSANOW, line_attrs)
        os.write(1, b"Type the diagnostic phrase, then press Enter: ")
        line_count, line_match = read_probe_line(fd, expected)
        if line_match:
            os.write(1, b"\r\nNow paste the diagnostic phrase, then press Enter: ")
            os.write(1, b"\x1b[?2004h")
            enabled = True
            tty.setraw(fd, termios.TCSANOW)
            raw_flags = flag_state(termios.tcgetattr(fd))
            raw_count, raw_match, framing = read_probe_paste(fd, expected)
    except KeyboardInterrupt:
        interrupted = True
        framing = "incomplete"
    except OSError:
        input_error = True
        framing = "incomplete"
    finally:
        success = line_match and raw_match and framing == "framed"
        try:
            if enabled:
                os.write(1, b"\x1b[?2004l")
            if not success:
                termios.tcflush(fd, termios.TCIFLUSH)
        finally:
            termios.tcsetattr(fd, termios.TCSANOW, original)
            after = flag_state(termios.tcgetattr(fd))
    print(f"expected_match={line_match and raw_match}")
    print(f"counts=ordinary:{line_count},raw:{raw_count}")
    print(f"framing={framing}")
    print(f"cancelled={interrupted}")
    print(f"input_error={input_error}")
    for phase, flags in (("before", before), ("raw", raw_flags), ("after", after)):
        values = ",".join(f"{key}:{int(flags[key])}" for key in
                          ("ICANON", "ECHO", "ISIG", "IXON"))
        print(f"{phase}={values}")
    return int(not line_match or not raw_match or framing != "framed" or before != after or input_error)


def main():
    if os.sys.argv[1:] == ["--probe-only"]:
        return probe_only()
    if not os.isatty(0) or not os.isatty(1):
        raise SystemExit("Run this exercise inside a terminal.")
    if not CHAT.is_file() or not WORKER.is_file():
        raise SystemExit("Run at repository root with both documented release binaries present.")

    with tempfile.TemporaryDirectory(prefix="llxprt-issue459-") as temp:
        private = pathlib.Path(temp)
        os.chmod(private, 0o700)
        config = private / "config"
        profiles = config / "profiles"
        profiles.mkdir(parents=True, mode=0o700)
        prefs = private / "chat"
        observed = {"submit_count": 0, "exact_prompt": False}
        recorder = private / "link-confirmed"
        invocation = private / "opener-argument"

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                if self.path != "/v1/chat/completions":
                    self.send_error(404)
                    return
                if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
                    chunks = []
                    while True:
                        size = int(self.rfile.readline().split(b";", 1)[0], 16)
                        if size == 0:
                            self.rfile.readline()
                            break
                        chunks.append(self.rfile.read(size))
                        self.rfile.read(2)
                    body = b"".join(chunks)
                else:
                    body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                try:
                    data = json.loads(body)
                    messages = data["messages"]
                    content = messages[-1]["content"]
                    if isinstance(content, list):
                        content = "".join(
                            part.get("text", "")
                            for part in content
                            if isinstance(part, dict)
                        )
                except (ValueError, KeyError, TypeError, IndexError):
                    self.send_error(400)
                    return
                observed["submit_count"] += 1
                observed["exact_prompt"] = content == PROMPT
                chunks = [
                    {"id": "desktop-check", "object": "chat.completion.chunk", "created": 0,
                     "model": "desktop-check", "choices": [{"index": 0,
                     "delta": {"content": REPLY}, "finish_reason": None}]},
                    {"id": "desktop-check", "object": "chat.completion.chunk", "created": 0,
                     "model": "desktop-check", "choices": [{"index": 0,
                     "delta": {}, "finish_reason": "stop"}]},
                ]
                payload = ("".join("data: " + json.dumps(chunk) + "\n\n" for chunk in chunks)
                           + "data: [DONE]\n\n").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        class Server(http.server.ThreadingHTTPServer):
            daemon_threads = True

        server = Server(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        (profiles / "desktop-check.json").write_text(json.dumps({
            "version": 1,
            "provider": "openai",
            "model": "desktop-check",
            "modelParams": {},
            "ephemeralSettings": {
                "base-url": f"http://127.0.0.1:{port}/v1",
                "auth-key": "not-a-credential",
                "streaming": "enabled",
            },
        }))
        threading.Thread(target=server.serve_forever, daemon=True).start()

        opener = private / "record-link"
        opener.write_text(
            "#!/bin/sh\n"
            f"[ \"$#\" -eq 1 ] || exit 2\n"
            f"printf '%s\\n' \"$1\" >> {shlex.quote(str(invocation))}\n"
            f"[ \"$1\" = {shlex.quote(LINK)} ] || exit 2\n"
            f"printf confirmed > {shlex.quote(str(recorder))}\n"
        )
        opener.chmod(0o700)
        env = os.environ.copy()
        for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy", "all_proxy"):
            env.pop(name, None)
        env["LLXPRT_CONFIG_HOME"] = str(config)
        env["LLXPRT_CHAT_HOME"] = str(prefs)
        env["LLXPRT_CODE_RS_BIN"] = str(WORKER)
        print("#459 native terminal check | loopback only | no clipboard or credentials", flush=True)
        print(f"Paste only {PROMPT!r} without a newline. Check the draft and Ctrl+K, then Esc.", flush=True)
        print("Send once with Enter. Wait for 'Ctrl+C quit' and try selecting the reply.", flush=True)
        print("Tab twice, then Enter. Cancel the link once, reopen and choose Open once.", flush=True)
        print("Press Esc to leave the reader. Quit with Ctrl+C and check shell rendering.", flush=True)
        input("Press Enter to start the exercise. ")
        original = termios.tcgetattr(0)
        try:
            status = subprocess.run([
                str(CHAT), "--profile", "desktop-check", "--cwd", str(private),
                "--worker", str(WORKER), "--opener", str(opener),
            ], env=env).returncode
        finally:
            restored = termios.tcgetattr(0) == original
            if not restored:
                termios.tcsetattr(0, termios.TCSANOW, original)
            server.shutdown()
            server.server_close()

        deadline = time.monotonic() + 2
        while not recorder.exists() and time.monotonic() < deadline:
            time.sleep(0.01)
        opened = invocation.read_text().splitlines() if invocation.exists() else []
        link_confirmed = recorder.exists()
        print("\nObserved checks (prompt contents are never logged):")
        print(f"HTTP submit count: {'PASS' if observed['submit_count'] == 1 else 'FAIL'} ({observed['submit_count']})")
        print(f"Exact prompt: {'PASS' if observed['exact_prompt'] else 'FAIL'}")
        exact_open = opened == [LINK] and link_confirmed
        link_result = "PASS" if exact_open else f"FAIL (opener arguments: {opened!r})"
        print(f"Link routed to local no-network recorder: {link_result}")
        print(f"Normal exit: {'PASS' if status == 0 else 'FAIL'} (status {status})")
        print("Terminal modes:", "PASS" if restored else "FAIL (repaired by test runner)")
        print("Manual-only checks are not inferred from these results.")
        return int(not restored or status != 0 or observed["submit_count"] != 1
                   or not observed["exact_prompt"] or not exact_open)


if __name__ == "__main__":
    raise SystemExit(main())
