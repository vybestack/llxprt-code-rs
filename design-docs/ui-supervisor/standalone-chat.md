# Standalone chat

[Andrew's direction](workbench.md#standalone-chat) sets the scope. The
[proposed Rust architecture](architecture.md) puts `llxprt-chat` (working name)
in a separate crate in this repository. Chat would own the terminal and draft
input and invoke `llxprt-code-rs` once per turn. The CLI owns the agent, tools,
profiles, authentication and session history.

## Suggested interaction

The [Green Screen mockup](mockup/index.html) opens in the conversation with
focus on the multiline prompt. [The page](mockup/app.js) simulates replies,
tool calls, sign-in and model choices. It runs no commands, contacts no
provider and asks for no credentials. Reloading clears changes.
Offer theme selection when there's another theme besides `greenscreen`.

```text
llxprt  turn 1000 · glimmer-1.5
        ▸ thinking
        Keep the first visible line in place when output arrives.
        ▸ 2 tool calls · read_file, read_file                 ok

▾ queue (1) · paused                                resume  clear
  #1  What happens on resize?                         up  down  rm
> Compare [4 lines pasted #1] with the previous reply.
```

Consecutive tool calls fold into one row in the reply. Expand the group,
then a call to see its arguments and any result. The failure count stays
visible when you fold the group.

**Ctrl+T** sets the thinking display for this conversation. **Folded**
(the default) lets you open individual turns. **Hidden** omits the rows
and **Expanded** shows all available thinking. Changing the display never
asks the model to generate thinking.

**Up** in an empty prompt recalls the last prompt you sent. **Ctrl+Up**
inspects it without replacing the draft.

Paste directly into the composer at the caret or over a selection.
Small pastes stay as text. A paste of at least four lines or 1,000 characters
gets an inline marker. A long single line shows its character count, for
example `[1000 characters pasted #2]`. **Inspect pastes** appears in Ctrl+K
only when the draft contains paste blocks. Press **Ctrl+P** to review, edit
or remove a block.
Sending or queuing replaces each marker with its text in place.

While a turn runs or the queue is paused, **Enter** [queues a separate
turn](architecture.md#drafts-and-queued-turns). The drawer opens immediately
above the prompt. Prompts run in order unless you move one up or down.
Remove one or clear the queue. **Ctrl+Q** folds the drawer to its count or
opens it again. **Ctrl+Alt+Q** pauses or resumes the queue without interrupting
the running turn.

## Ctrl+K actions

Press **Ctrl+K** and type in **Find an action** to filter the list of actions.
The filter never searches transcript text.

Use **History** only to navigate the conversation. **View** controls tool
folding and thinking display. **Demos** sits at the bottom of the list and
contains the turn simulations and sample pastes.

Choose **Sessions** to switch conversations. Coming back restores the draft,
caret, paste blocks, recall, queue, profile, model settings, folds and reading
position. **New chat** starts empty with a copy of the current settings.
Chats share sign-in state and saved profiles for the life of the page.

These actions sit alongside **Sessions** at the top of Ctrl+K:

| Action | What happens in the mockup |
| --- | --- |
| Authentication | Pick a provider to sign in or out. Local needs no sign-in. |
| Switch profile | Choose saved settings for future prompts in this chat. |
| List models by provider | Pick a provider, then a sample model to open in **Configure model**. |
| Configure model | Edit the current model settings, including **thinking** (off, low, medium or high). |
| Configure status bar | Show, hide or reorder fields. Preview the layout, then apply it across chats or discard it. |
| Worktrees | Search by branch, path or status and review a simulated removal. |

**Configure model** validates your edits for either choice:

* **Use in this chat** (**Ctrl+Enter**) applies the edits to this chat without
  saving a profile.
* **Save as profile** (**Ctrl+S**) asks for a name, saves the edits under that
  name and applies them to this chat. Confirm before overwriting a profile.

The mockup keeps profiles in page memory only. **Ctrl+T** remains a separate
display preference.

Running and queued prompts keep the profile and model settings they had
when you submitted them. If you queue a prompt with Glimmer and switch to
Codex, that prompt still goes to Glimmer.

**Open decision:** Should discussion allow workspace reads or start with no
tools? I recommend reads. The mockup says “read only” when idle. Use that
label in the client only once the CLI blocks edits and shell commands at
registration and execution. Omitting [`--allow-shell`](../../src/tools.rs) still permits
`write_file` and `replace`. [Profile exclusions](../../tests/disabled_tools_profile.rs)
don't provide that guarantee.

## Status bar and worktrees

The first six fields below the prompt are directory, Git branch, free disk
space, memory used/total, context tokens used/limit and worktree count.
Use **Ctrl+K → Configure status bar** to choose which fields appear and in
what order. The [mockup](mockup/app.js) simulates workspace and system data
and counts sample worktrees. Each chat shows simulated token usage against
its configured context limit.

**Ctrl+K → Worktrees** shows creation, last write and last used dates.
**Last used** records the most recent session activity known to the UI.
Show **unknown** if there's no record. Reading a file counts as use without
changing **last write**. In the sample data, `feat/docs-sync` was **pushed**
to its upstream but remains unmerged. `feat/queue-polish` shows **merged into main**.

**Remove worktree (dry run)** shows the path, branch and reasons for blocking
removal. Cancel is the default. Confirming an eligible entry rechecks the
same fixture and drops it from page memory only. The preview can't establish
whether a [real removal](architecture.md#compose-the-terminal) would lose files.

## Starting and switching

These are [existing CLI forms](../../src/cli.rs), checked against source.
`CODEX_PROFILE` stands for a configured Codex profile. For each turn, pipe
one prompt to stdin and close it, or pass `-p` or `--prompt`.

```text
llxprt-code-rs --localoauth --oauth-login
llxprt-code-rs --profile CODEX_PROFILE --localoauth --session design --cwd . --emit all
llxprt-code-rs --profile glimmer-mi300x --session design --cwd . --emit all
llxprt-code-rs transcript --session design --turn 1 --json
```

**Codex.** Use a [Responses profile](../../src/model_api/interpret.rs) with
the [fixed endpoint and a positive context limit](../../src/profile/codex.rs).
The [default source](../../src/model_api/dependencies.rs) reads an existing
macOS Keychain credential and is unsupported elsewhere. For explicit local
storage, let the CLI handle [device login](../../docs/local-oauth.md). Show
the [URL and code](../../src/model_api/local_oauth/protocol.rs) from stderr
only during login, outside chat. Check stdout for success. Pass `--localoauth`
on every turn using that store. The CLI [refreshes at backend construction](../../src/model_api/local_oauth.rs)
with [no fallback](../../tests/local_oauth_cli.rs).

**Glimmer.** Andrew reports using `glimmer-mi300x` for `glimmer-1.5` over
an SSH tunnel. For loopback HTTP the [CLI](../../src/model.rs) allows a
keyless endpoint without `--allow-insecure-http`. An [earlier smoke run](../../project-plans/streaming-request-body/journal-results.md#live-smoke)
succeeded after removing `socket-timeout`. The [parser](../../src/profile/host.rs)
still [rejects conflicting values](../../src/profile/tests/chat_wire_settings.rs)
for that setting and `stream-first-response-timeout-ms`. We haven't checked
the installed profile.

**Model choice.** The CLI takes `--profile NAME` or `--profile-load PATH`.
With neither, it selects `dsflash-mi300x`. The profile's model takes precedence
over [user settings](../../src/settings/resolve.rs). The [environment](../../src/settings/mod.rs)
can override the base URL. `--print-config` resolves settings without testing
access. `--model-params-mode` controls parameter validation. There is no
`--model` or profile listing.

**CLI gaps.** Start with known session IDs and profile names. The pickers
need CLI queries for saved sessions, profiles and models by provider. The CLI
would also need to validate and apply unsaved settings, save named profiles
and support sign-in and sign-out by provider. The device login above covers
Codex only. Keep profile files and credentials out of the UI.

**Next turn.** Reuse the returned session ID and workspace. [Omitting the ID
starts fresh](../../tests/compiled_loopback.rs). The [runner](../../src/cli/run.rs)
resolves settings and builds the backend before [reservation](../../src/session/reserve.rs),
which pins the directory and filesystem identity. The same session can use a
different profile on the next invocation. Omit `--turn` to advance from the
[latest completed branch or one selected by `--branch`](../../src/session/history.rs).

A matching parent, turn and prompt can [replay a completed answer](../../tests/session_reservation.rs)
even with a different profile. Label `replayed` and expect no new model call
or live events. A changed prompt can fork. Allow one outstanding turn per
session. If the CLI reports a busy session or rejects the new profile, keep
the draft and explain why. Never resend or switch providers automatically.

Confirm before sending history to a different provider. [Loopback tests](../../tests/reasoning_continuity.rs)
show that when history fits, public text and tool evidence can cross models
with remapped call IDs. [Codex to Chat](../../tests/reasoning_codex.rs) excludes
private reasoning. [Usage estimates reset](../../tests/request_calibration.rs)
when the model changes. A smaller context can cause [compaction or refusal](../../docs/session-storage.md#journal-rollover).
Test both directions with Codex and Glimmer fixtures before promising that pair.

## Scrolling in both directions

**History today.** [Transcript](../../src/transcript/lookback.rs) defaults to
the active journal. `--turn` selects every attempt at that turn. The CLI
[loads journal state](../../src/session/snapshot/read_only.rs) before filtering
and builds the selected output as one string. `--max-bytes` clips only human
output for thinking and results. `--journal ID` opens a [known older journal](../../tests/journal_rollover.rs),
including `initial`. There is no journal listing or cursor within a reply.
After [rollover](../../docs/session-storage.md#journal-rollover), the old journal
can show a pending turn whose completed rounds also appear in the new one.

**Live output today.** Drain both pipes concurrently. A normal turn ends with
[one stdout JSON envelope](../../src/main.rs). Separate warnings from [stderr
JSONL](../../src/transcript.rs). Readable thinking arrives by default when
available. `--emit all` adds text, calls, results and stream retry notices.
These describe rounds, with no token feed or heartbeat.

Thinking and text share [1 MiB per turn](../../src/limits.rs). Arguments have
another 1 MiB. Both can truncate. [Live results](../../src/agent/emission.rs)
can fail emission above `--max-turn-output`. [Saved results](../../tests/transcript_cli.rs)
may be digests. Label gaps and reconcile saved rounds on exit instead of
appending the summary again. After [cancellation](../../src/process.rs), wait
for exit and check [tool evidence](../../tests/tool_interruption.rs) even if
there's no envelope. SIGINT or SIGTERM can leave a cancellation marker.
SIGKILL can leave the turn pending.

**Proposed CLI contract.** Request the tail or a page before or after an
opaque cursor. Cap bytes from storage through decoding and serialization,
even within one long line, argument or result. Return UTF-8 slices and both
cursors. Have core follow `journal_id` and `generation` across rollover,
preserve branch and attempt identity and count copied rounds once. Send
bounded live updates and a compact final status pointing to saved text.
Give each update a round and field offset so the reader can replace a preview
with committed text. Dropping large events after parsing still costs memory.

**Reader.** Keep the viewport and a small byte-capped buffer on either side.
Prefetch near an edge and evict the far side, including layout data. Pin the
first visible source offset through resize and append. While away from the
bottom, show “New output” and let End return to live text. Keep no transcript
copy, session index or unbounded event queue.

Before implementation, define tests for a single reply larger than the buffer.
Scroll both ways while output arrives, then resize and verify the same text
stays in view. Check for duplicates after rollover and replay. Measure peak
memory in the CLI reader and UI as history grows, including a single tool
result larger than the buffer.
