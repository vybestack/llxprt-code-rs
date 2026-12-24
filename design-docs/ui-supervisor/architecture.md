# Standalone chat architecture

**Proposal for [standalone chat](workbench.md#standalone-chat).** Put `llxprt-chat`
in its own Rust crate at `llxprt-chat/` in this repository. Give it a small
`main` that assembles the conversation from library modules the workbench can
reuse. Keep the existing headless command available on its own.

The [root manifest](../../Cargo.toml) defines a package, not a Cargo workspace.
Follow [xtask](../../xtask/Cargo.toml) with a separate manifest and lockfile.
This keeps terminal dependencies out of the agent build. Don't link
`llxprt_code_rs`. Only the CLI adapter invokes `llxprt-code-rs`, including for
profile resolution, sign-in and history. Chat never opens a profile, credential
store or session file and keeps no second transcript.

## Start a conversation

These are **proposed launches**, not installed commands. `CODEX_PROFILE` stands
for a configured Codex profile. The examples are alternatives.

```text
llxprt-chat --profile CODEX_PROFILE --localoauth --cwd .
llxprt-chat --profile glimmer-mi300x --cwd .
llxprt-chat --session design --profile glimmer-mi300x --cwd .
```

Open in the composer. The [mockup](mockup/app.js) simulates the
[Ctrl+K actions](standalone-chat.md#ctrlk-actions) in page memory.
**Find an action** filters only the action list. Keep
**Sessions**, **Authentication**, **Switch profile**, **List models by provider**
and **Configure model** at the top level alongside
[**Configure status bar** and **Worktrees**](standalone-chat.md#status-bar-and-worktrees).

Under **Configure model**, **Use in this chat** and **Save as profile** both
apply validated edits to later submissions in this chat. **Save as profile**
also asks for a name and requires confirmation before overwriting a profile.
The mockup keeps profiles in page memory only. See [Starting and switching](standalone-chat.md#starting-and-switching)
for the settings the CLI accepts today.

With today's [CLI](../../src/cli.rs), ask for a known profile name if none
was supplied. Run `llxprt-code-rs --profile NAME --print-config` and show only
the model. This resolves settings without testing access.

For Codex local login, **Ctrl+K → Authentication** would invoke
`llxprt-code-rs --localoauth --oauth-login`. Show the device URL and code from
stderr in a temporary panel. Check [stdout](../../src/main.rs) for success,
dismiss the panel and pass `--localoauth` on each Codex turn using that store.
The CLI handles [storage and refresh](../../docs/local-oauth.md). Omit the flag
for an existing [macOS Keychain credential](../../src/model_api/dependencies.rs)
or a [Glimmer turn](standalone-chat.md#starting-and-switching).

## Compose the terminal

I recommend compiling trusted plugins into the crate and registering them in
`main`. Replacing one requires a rebuild but avoids a shared library ABI.
Plugin loading and the terminal framework [remain open](workbench.md#decisions-still-open).
I'd try Ratatui for drawing and Crossterm for terminal input before writing a
renderer. Neither ships in the [vendored registry](../../registry-vendor/)
used by [Cargo](../../.cargo/config.toml). Check Rust 1.88 compatibility and
vendoring costs before choosing versions.

The host restores terminal state on exit, translates input and resize events,
and draws into the available cells. It knows no chat windows or colors. The
chat composition supplies named slots and their sizing rules. Register only
Green Screen (`greenscreen`) for now. Plugins ask the theme for roles such as
`muted` and `failure`.

| Plugin | Slot | What the user sees |
| --- | --- | --- |
| Reader | `body` | Conversation in the remaining rows, with a stable reading position and folded thinking where available |
| Tool activity | `body.inline` | One folded row per group. Open the group, then a call for arguments and available results. Keep failures and refusals visible. |
| Queue | `queue` | A drawer immediately above the prompt. Fold it to the count or hide it when empty. |
| Composer | `input` | Multiline draft with inline paste markers and internal scrolling |
| Status | `status` | Selected fields below the prompt, wrapping in the order the user chose |
| Selector | `panel` | Ctrl+K actions and their panels, only while requested |

On a narrow terminal, shorten the workspace label and give the active panel
the body space. On a wide terminal, let it float over the conversation. Push
the panel onto the focus stack. Only the top entry handles typing. Escape pops
it and restores the previous cursor, draft and reader anchor.

**Registration.** A `Slot<T>` specifies the input a plugin can render. For
example, `register(slot: Slot<T>, view: impl View<T>) -> Result<(), BindError>`
binds a view and its actions. Reject duplicate bindings and missing required
slots at startup. To replace the tool row, bind a different `View<ToolGroup>`
to `body.inline` and emit `ToggleDetails(CallId)`. The reader supplies the
visible group and measures the returned rows. Neither the host nor the CLI
adapter changes.

**Dispatch.** Views receive read-only data. The chat controller owns the draft,
focus stack and queue. Its `update(&mut self, action: Action) -> Option<Effect>`
handles `Submit(Draft)` by queuing the prompt or returning `RunTurn(TurnRequest)`.
Only the adapter executes CLI effects, including `Login` and `ReadPage`.
It tags events such as `ToolResult` and `TurnExited` with the request ID.
Route them to the chat that started the turn even if the user switches chats.
Views never spawn processes or mutate each other.

**Status and worktrees.** Register the bar, individual fields, panels and
actions as [replaceable plugin contributions](plugin-only.md#plugin-contracts).
Keep field names and worktree rules out of the terminal host. Live values
would need read-only data from system and repository providers and context
usage from the CLI. Show unknown values as such.

Real removal would require a separate action with explicit confirmation.
Immediately before removal, refresh the facts and compare them with the
preview, including repository, worktree path, branch and HEAD. Stop if
anything changed or remains stale or unknown.
Exclude the main worktree, the current one and any worktree in use, queued
for work, locked or dirty. Require the named merge target to contain the
branch tip. Block removal for untracked files or local work at risk, even
in ignored files. Never force removal or delete the branch.

**Portability.** Keep terminal codes in the host and platform-specific child
cancellation in the CLI adapter. Start with the adapter in the chat process.
Test the UI with a fake CLI on Windows. The [agent still requires Unix](../../Cargo.toml).
A later Windows client could run the adapter in a separate process on a
supported host, passing bounded requests and events. Each turn would still
invoke the CLI once.

## Drafts and queued turns

When **Sessions** switches conversations, restore that chat's draft, caret,
paste blocks, last sent prompt, queue, profile, model settings, thinking
display, folds and reading position. When reopening a saved session, request
the latest user prompt on the selected branch through the proposed history
interface below. If recall is unavailable, say so.

Pasting never submits. Insert text at the caret or replace the selection.
For [large pastes](standalone-chat.md#suggested-interaction), keep the body
behind an inline marker such as `[4 lines pasted #1]`. Deleting the marker
drops its body. Expand the markers in place before sending or queuing. Check
the [512 KiB prompt limit](../../src/session.rs) against the expanded UTF-8
bytes and keep an oversized draft for correction.

Capture the profile, provider, model and settings with each submitted prompt.
**Switch profile** and **Configure model** affect only later submissions in
that chat. If the CLI can't use the queued settings, pause for review.
Confirm before sharing history with a different or unknown provider, or
offer a fresh session. The new model may have less room for history.

While a turn runs or the queue is paused, append the prompt to that chat's
queue. Never append to the running turn's stdin. Run prompts in drawer order
unless paused. Limit the queue by count and bytes. Leave the draft intact
if full and warn before discarding unsent work on exit.

## One turn through the adapter

Spawn the [CLI](../../src/cli/run.rs) directly with argument values, pipe one
prompt to stdin and close it. Drain both output pipes concurrently. Separate
warnings from [`--emit all` stderr JSONL](../../src/transcript.rs). Match tool
calls to results by request, turn, round and call ID. These are round events,
not a token stream. Keep the model's thinking option in the turn settings.
The reader alone handles Ctrl+T. It folds, hides or expands available thinking
without changing the request.

Wait for exit and the [stdout JSON envelope](../../src/envelope.rs). With no
initial `--session`, the CLI [creates a fresh ID](../../tests/compiled_loopback.rs).
Reuse the returned ID and [pinned workspace](../../src/session/reserve.rs).
After a completed turn, use its `branch_id` as [`--branch`](../../src/session/history.rs)
and omit `--turn` for the next prompt. Dispatch only the queue head after
confirmed completion. Label [replay](../../tests/session_reservation.rs) and
use saved rounds without adding the summary as another reply.

Pause on failure, a busy session, cancellation or uncertain completion. Keep
the affected prompt for review. Check saved [tool activity](../../tests/tool_interruption.rs)
before offering a retry. If the first child dies before returning a session ID,
report the outcome as unknown. Never guess a session or resend automatically.

## Scroll without collecting the session

[Today's transcript command](../../src/transcript/lookback.rs) builds one
response, even for `--turn N`, which includes every attempt. `--max-bytes`
doesn't cap JSON. A known `--journal ID` can open older history. There is no
cursor through a long result. Mark inaccessible ranges as gaps. Don't load the
whole journal to simulate paging.

**Required CLI change:** return a byte-bounded tail or page before or after an
opaque cursor, with cursors at both ends. Bound reads and decoding even within
one field. Have the CLI resolve [journal rollover](../../tests/journal_rollover.rs)
and identify copied rounds once. Give live updates the same branch, attempt,
round, field and byte offsets as saved slices. Bound live frames and final
status too. Replace previews with saved slices and label missing, truncated or
digested results. On a stale cursor, keep the current view and offer to reload.

Keep visible rows plus a small byte budget on each side. Page Up and Page Down
fetch near the edge and evict text and layout from the opposite edge. Anchor
the first visible source offset across resize and incoming output. Away from
the tail, show **New output** until End returns to live text. Bound pending
events too. Coalesce updates into a request to reread the affected range.

Before implementation, specify tests in this order:

1. Queue a recalled prompt with a paste, switch profiles and change chats.
   Check stdin bytes, the original chat and settings, one active turn per
   session and no automatic retry.
2. Feed the adapter recorded CLI output, including mixed warnings, replay and
   an interrupted tool. Check the resulting rows and queue state.
3. Swap the tool view, resize with a panel open and check focus on dismissal.
   [Scroll both ways](standalone-chat.md#scrolling-in-both-directions) through
   a result larger than the buffer during rollover. Check the anchor, duplicate
   rows and peak memory in both the reader and the CLI history request.
