# Inspecting an interrupted worker

After the worker exits, inspect the session before retrying a command:

```sh
llxprt-code-rs transcript --session TASK_ID --json
llxprt-code-rs verify --session TASK_ID
```

Both commands take an exclusive lock and return `session busy` if another
process holds it. Neither repairs the file. Add `--turn N` to the transcript
command to select a turn, `--previous` for the immediate predecessor, or
`--journal ID` for a journal in any older generation.

Look for `turns[].lifecycle` equal to `interrupted`. The `cancellation` object
can identify an unresolved provider send in `send` and lists unfinished calls
in `tools`. An entry in that list looks like this:

```json
{
  "tool": "run_shell_command",
  "id": "call-id",
  "turn": 1,
  "round": 6,
  "position": 0,
  "args": "{\"command\":\"cargo test --offline --locked\"}"
}
```

Turn and round numbers start at one. The position in a tool batch starts at
zero. Arguments are scrubbed before truncation at a UTF-8 boundary, up to
8,192 bytes. Truncated text may be invalid JSON. Treat it as private diagnostic
text, never as a command to execute.

The worker syncs the entire batch of tool starts before dispatch. An unmatched
start means the log has no completed result for that call. The command could
have changed the workspace, or it might never have started. Check the actual
workspace and external effects before running another attempt. Completed pairs
stay in history. A provider interruption can leave the tools list empty.

The SIGINT and SIGTERM handler kills the registered tool process group and
exits with status 130 or 143 respectively. It does not write to the session.
The transcript cannot infer a signal or wall-clock start time from an unfinished
call. SIGKILL bypasses the handler. Use the supervising process's exit status
for signal evidence. For preservation, keep the [generation logs and their
shared key](session-storage.md) private and together.
