# Five-call attachment instrumentation

`container-five-calls.py` supports an optional `--measure-output PATH` mode. Without
that option, the harness retains its existing acceptance behavior and emits no
measurement file. The opt-in mode uses the same real installed `llxprt-env`, helper,
worker, and Docker or Podman environment as the acceptance run. It makes no model
requests. Choose a new evidence file under a private directory; the file is created
with mode `0600` and its parent with mode `0700`.

Example:

```sh
scripts/container-five-calls.py \
  --prefix "$PRIVATE_INSTALL_PREFIX" --engine docker \
  --work "$PRIVATE_WORK/five-calls" \
  --measure-output "$PRIVATE_EVIDENCE/five-calls.json"
```

The record includes observed `llxprt-env` manage invocations, actual attach helper
process launches and seven worker calls: the initial shell fixture setup, five named
tool calls, and the reconnect shell verification. Framed bytes in both helper protocol
directions and the control socket; attach handshake and teardown wall times; and
create/start/stop/clean setup timings. Host helper RSS is sampled from the real helper
PID using `ps`. Guest memory is captured from the engine's real `stats --no-stream`
output if available. Unavailable measurements are marked with a reason rather than
filled with estimates.

These are harness-level measurements, not production telemetry. RSS sampling is
periodic and can miss brief peaks. The host RSS value covers the helper PID, not all
its descendants or total engine memory. Engine-reported guest memory is retained in
the engine's displayed units and is not normalized across Docker and Podman. The
manage launch count covers invocations made by this harness, not subprocesses spawned
internally by the engine or CLI. Cold setup timings include real engine and image
behavior and should not be interpreted as steady-state attach overhead.
