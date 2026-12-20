#!/usr/bin/env python3
"""Measure file-state deltas around a resumed two-POST synthetic Chat tool round."""
import hashlib
import http.server
import json
import os
import pathlib
import subprocess
import tempfile
import threading
import time



def inventory(root):
    result = {}
    for path in sorted(root.rglob("*")):
        if not path.is_file():
            continue
        st = path.stat()
        data = path.read_bytes()
        result[str(path.relative_to(root))] = {
            "inode": st.st_ino,
            "size": st.st_size,
            "mtime_ns": st.st_mtime_ns,
            "sha256": hashlib.sha256(data).hexdigest(),
        }
    return result


def run(binary, work, config, session, prompt, memprofile, env, turn=None):
    cmd = [binary, "--cwd", str(work), "--session", session, "--profile", "memory",
           "--mem-profile", str(memprofile)]
    if turn is not None:
        cmd.extend(["--turn", str(turn)])
    cmd.extend(["-p", prompt])
    cp = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=240)
    if cp.returncode:
        raise RuntimeError(f"CLI exited {cp.returncode}: {cp.stderr[-2000:]} {cp.stdout[-1000:]}")
    return {"command": cmd, "returncode": cp.returncode,
            "stdout": cp.stdout, "stderr": cp.stderr}


def main():
    # Both locations are explicit. System temporary directories can be cleared while
    # a run is in progress, which loses evidence.
    if "LLXPRT_BIN" not in os.environ or "LLXPRT_PROBE_ROOT" not in os.environ:
        raise SystemExit("set LLXPRT_BIN to a trusted release executable and LLXPRT_PROBE_ROOT to a private scratch directory")
    binary = pathlib.Path(os.environ["LLXPRT_BIN"]).expanduser().resolve()
    probe_root = pathlib.Path(os.environ["LLXPRT_PROBE_ROOT"]).expanduser().resolve()
    if not probe_root.is_dir():
        raise SystemExit(f"LLXPRT_PROBE_ROOT is not a directory: {probe_root}")
    if not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit(f"release binary missing or not executable: {binary}")
    history_turns = int(os.environ.get("DISK_PROBE_SEED_TURNS", "1"))
    if not 1 <= history_turns <= 8:
        raise SystemExit("DISK_PROBE_SEED_TURNS must be between 1 and 8")
    scratch = pathlib.Path(tempfile.mkdtemp(prefix="llxprt-disk-", dir=probe_root))
    os.chmod(scratch, 0o700)
    work = scratch / "workspace"
    config = scratch / "config"
    work.mkdir(mode=0o700)
    (config / "profiles").mkdir(parents=True, mode=0o700)
    fixture = work / "fixture.txt"
    fixture.write_text("synthetic private fixture for read_file persistence measurement\n", encoding="utf-8")
    session = "diskprobe_private_1"
    phases = {}
    calls = []
    stage = {"name": "seed"}
    t0 = time.monotonic()

    class Peer(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            if self.path != "/v1/chat/completions":
                self.send_error(404)
                return
            body = bytearray()
            if self.headers.get("Transfer-Encoding") == "chunked":
                while True:
                    n = int(self.rfile.readline().split(b";", 1)[0], 16)
                    body.extend(self.rfile.read(n))
                    if self.rfile.read(2) != b"\r\n":
                        raise RuntimeError("malformed chunk framing")
                    if n == 0:
                        break
            else:
                body.extend(self.rfile.read(int(self.headers["Content-Length"])))
            calls.append({"n": len(calls) + 1, "body_bytes": len(body),
                          "body_sha256": hashlib.sha256(body).hexdigest(),
                          "elapsed_s": round(time.monotonic() - t0, 6)})
            if stage["name"] == "seed":
                phases["seed_post"] = inventory(config)
                message = {"role": "assistant", "content": "Synthetic seed completed."}
                finish = "stop"
            elif len(calls) == 1:
                phases["resume_post_1"] = inventory(config)
                message = {"role": "assistant", "content": "Reading fixture.",
                           "tool_calls": [{"id": "diskprobe_read", "type": "function",
                                           "function": {"name": "read_file", "arguments":
                                               json.dumps({"path": "fixture.txt"}, separators=(",", ":"))}}]}
                finish = "tool_calls"
            elif len(calls) == 2:
                phases["resume_post_2"] = inventory(config)
                message = {"role": "assistant", "content": "Synthetic fixture read completed."}
                finish = "stop"
            else:
                raise RuntimeError(f"unexpected extra POST #{len(calls)}")
            response = {"id": f"diskprobe-{len(calls)}", "object": "chat.completion", "created": 1,
                        "model": "diskprobe-loopback", "choices": [{"index": 0, "finish_reason": finish,
                        "message": message}], "usage": {"prompt_tokens": 10,
                        "completion_tokens": 10, "total_tokens": 20}}
            raw = json.dumps(response).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            self.wfile.write(raw)

    server = http.server.HTTPServer(("127.0.0.1", 0), Peer)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    profile = {"provider": "openai", "model": "diskprobe-loopback", "ephemeralSettings": {
        "base-url": f"http://127.0.0.1:{server.server_port}/v1", "auth-key": "synthetic-only"}}
    (config / "profiles" / "memory.json").write_text(json.dumps(profile), encoding="utf-8")
    env = {"PATH": os.defpath, "HOME": str(config), "LLXPRT_CONFIG_HOME": str(config),
           "NO_PROXY": "*", "TMPDIR": str(scratch)}
    seed_results = []
    resume_path = scratch / "resume-mem-profile.jsonl"
    try:
        phases["session_before_seed"] = inventory(config)
        for seed_turn in range(1, history_turns + 1):
            seed_path = scratch / f"seed-{seed_turn}-mem-profile.jsonl"
            before_seed_posts = len(calls)
            seed_results.append(run(str(binary), work, config, session,
                                    f"Create synthetic seed turn {seed_turn}.", seed_path, env, seed_turn))
            if len(calls) != before_seed_posts + 1:
                raise RuntimeError(f"seed turn {seed_turn} expected one POST")
        phases["resume_start"] = inventory(config)
        calls.clear()
        stage["name"] = "resume"
        t0 = time.monotonic()
        resume_result = run(str(binary), work, config, session,
                            "Read fixture.txt and report its contents.", resume_path, env, 2)
        phases["resume_after"] = inventory(config)
        if len(calls) != 2:
            raise RuntimeError(f"resumed tool round expected two POSTs, observed {len(calls)}")
    finally:
        server.shutdown()
        server.server_close()
    result = {"scratch": str(scratch), "binary": str(binary), "session": session,
              "history_turns_before_resume": history_turns,
              "fixture_bytes": fixture.stat().st_size, "calls": calls, "phases": phases,
              "seed_turns": seed_results, "resume": resume_result,
              "mem_profile": {"seed_glob": "seed-*-mem-profile.jsonl",
                              "resume": str(resume_path)}}
    out = scratch / "disk-probe.json"
    out.write_text(json.dumps(result, indent=2) + "\n", encoding="utf-8")
    os.chmod(out, 0o600)
    print(out)


if __name__ == "__main__":
    main()
