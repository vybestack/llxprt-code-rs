#!/usr/bin/env python3
"""Synthetic PTY coverage for the opt-in #459 input probe."""

import errno
import os
import pty
import select
import signal
import termios
import time
import unittest

SCRIPT = os.path.join(os.path.dirname(__file__), "issue459.py")
EXPECTED = b"native terminal check"
START = b"\x1b[200~"
END = b"\x1b[201~"
TIMEOUT = 3


class ProbeTests(unittest.TestCase):
    def read_ready(self, master, timeout=0.1):
        ready, _, _ = select.select([master], [], [], timeout)
        if not ready:
            return b""
        try:
            return os.read(master, 4096)
        except OSError as error:
            if error.errno == errno.EIO:
                return b""
            raise

    def run_probe(self, raw, expected_status=0, ordinary=EXPECTED):
        pid, master = pty.fork()
        if pid == 0:
            os.execvpe("python3", ["python3", SCRIPT, "--probe-only"], os.environ.copy())
        output = bytearray()
        try:
            deadline = time.monotonic() + TIMEOUT
            while termios.tcgetattr(master)[3] & termios.ECHO:
                if time.monotonic() > deadline:
                    self.fail("probe did not disable line echo")
                time.sleep(0.01)
            while b"Type the diagnostic phrase" not in output:
                output.extend(self.read_ready(master))
                if time.monotonic() > deadline:
                    self.fail("probe did not show the ordinary-input cue")
            os.write(master, ordinary + b"\n")
            if ordinary == EXPECTED:
                while b"\x1b[?2004h" not in output:
                    output.extend(self.read_ready(master))
                    if time.monotonic() > deadline:
                        self.fail("probe did not request bracketed paste")
                parts = (raw,) if isinstance(raw, bytes) else raw
                for part in parts:
                    os.write(master, part)
            deadline = time.monotonic() + TIMEOUT
            while True:
                output.extend(self.read_ready(master))
                done, status = os.waitpid(pid, os.WNOHANG)
                if done:
                    pid = None
                    code = os.waitstatus_to_exitcode(status)
                    break
                if time.monotonic() > deadline:
                    self.fail("probe did not finish")
            rendered = output.decode("ascii", "replace")
            self.assertEqual(code, expected_status, rendered)
            self.assertNotIn(EXPECTED.decode(), rendered)
            self.assertIn("Type the diagnostic phrase", rendered)
            if ordinary == EXPECTED:
                self.assertIn("paste the diagnostic phrase", rendered)
            return rendered
        finally:
            if pid is not None:
                os.kill(pid, signal.SIGKILL)
                os.waitpid(pid, 0)
            os.close(master)

    def test_bracketed_split_markers(self):
        result = self.run_probe((START[:2], START[2:], EXPECTED, END[:3], END[3:], b"\r"))
        self.assertIn("expected_match=True", result)
        self.assertIn("framing=framed", result)
        self.assertIn("before=ICANON:1,ECHO:1,ISIG:1,IXON:1", result)
        self.assertIn("after=ICANON:1,ECHO:1,ISIG:1,IXON:1", result)

    def test_unframed(self):
        result = self.run_probe(EXPECTED + b"\r", expected_status=1)
        self.assertIn("framing=stripped", result)

    def test_mismatch(self):
        result = self.run_probe(START + b"different" + END + b"\r", expected_status=1)
        self.assertIn("expected_match=False", result)
        self.assertIn("framing=framed", result)

    def test_cancellation_restores_terminal(self):
        result = self.run_probe(b"\x03", expected_status=1)
        self.assertIn("framing=incomplete", result)
        self.assertIn("after=ICANON:1,ECHO:1,ISIG:1,IXON:1", result)

    def test_empty_ordinary_input_fails(self):
        self.run_probe(START + EXPECTED + END + b"\r", expected_status=1, ordinary=b"")

    def test_prefix_ordinary_input_fails(self):
        self.run_probe(START + EXPECTED + END + b"\r", expected_status=1,
                       ordinary=EXPECTED[:5])

    def test_truncated_framed_paste_fails(self):
        result = self.run_probe(START + EXPECTED[:5] + END + b"\r", expected_status=1)
        self.assertIn("framing=framed", result)

    def test_complete_paste_without_end_marker_fails(self):
        result = self.run_probe(START + EXPECTED + b"\r", expected_status=1)
        self.assertIn("framing=incomplete", result)

    def test_overlong_ordinary_input_fails_without_traceback(self):
        result = self.run_probe(START + EXPECTED + END + b"\r", expected_status=1,
                                ordinary=b"x" * 129)
        self.assertNotIn("Traceback", result)

    def test_overlong_paste_fails_without_traceback(self):
        result = self.run_probe(START + b"x" * 129 + END + b"\r", expected_status=1)
        self.assertNotIn("Traceback", result)

    def test_eof_ordinary_input_fails_without_traceback(self):
        result = self.run_probe(START + EXPECTED + END + b"\r", expected_status=1,
                                ordinary=b"\x04")
        self.assertNotIn("Traceback", result)

    def test_line_cancellation_restores_terminal(self):
        result = self.run_probe(b"", expected_status=1, ordinary=b"\x03")
        self.assertIn("cancelled=True", result)
        self.assertIn("after=ICANON:1,ECHO:1,ISIG:1,IXON:1", result)


if __name__ == "__main__":
    unittest.main()
