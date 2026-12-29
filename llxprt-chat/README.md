# llxprt-chat

A keyboard-driven terminal chat for the `llxprt-code-rs` worker. The chat draws
the screen and starts one worker process per turn. The worker reads profiles and
credentials, calls the model and saves the session.

Build both binaries from this source tree. On macOS, the release builds
completed two turns each with Qwen4 and Codex (`gpt-6-luna`) and restored
both conversations after restart. The Luna check used `--localoauth` after
sign-in through the worker CLI. A separate loopback run checked model
discovery, profile selection and queued requests. These checks did not
cover Linux.

**Tools start off.** Press **Ctrl+K**, type `tools`, and press Enter. Type a
mode name or use the arrow keys. The `>` marker shows which row Enter will
select. Esc keeps your current mode and draft. Check the title for the active
mode before sending a new prompt.

| Mode | What the worker can do |
| --- | --- |
| Off | Chat without tools. |
| Native | List, search, read and edit workspace files. No shell commands. |
| YOLO | Use the file tools and run shell commands on the host without further prompts. |

To enable YOLO in the dialog, move from **Cancel** to **Enable YOLO** and press
Enter. Passing `--yolo` to `llxprt-chat` enables it at startup. Only use this
with a trusted workspace and model. The worker controls which modes are available.

The mode applies across chats until you change it or quit. A running turn keeps
its permissions. Queued prompts can lose permissions but cannot gain them.
Starting the chat again without `--yolo` resets the mode to Off.

Run `llxprt-chat` in the current directory or specify `--cwd PATH`. Without `--profile NAME`, compose a draft and choose **Ctrl+K → Profiles** before sending. If the list is empty, use **Configure model** to set up a profile.

## Build

You need Rust 1.88 or later. Run these from the repository root:

```sh
cargo build --offline --locked --release --bin llxprt-code-rs
cargo build --offline --locked --release --manifest-path llxprt-chat/Cargo.toml

WORKER="$PWD/target/release/llxprt-code-rs"
CHAT="$PWD/llxprt-chat/target/release/llxprt-chat"
```

The two binaries land in different directories, so pass `--worker "$WORKER"` at
launch. Without it the chat tries `LLXPRT_CODE_RS_BIN`, then a file beside its
own binary, then `PATH`.

## Save a provider and a profile

A **connection** is a saved provider: an endpoint, API type and auth source. A **profile** names a
connection and a model. Use Ctrl+K → **New connection** or **Configure model** to edit each form.
Tab moves forward through every field, Shift+Tab moves back, Enter saves, and Ctrl+T applies a
profile draft to this chat without saving it. The worker validates and saves the submitted values.

Both are stored in your llxprt configuration directory: `LLXPRT_CONFIG_HOME` if
set, otherwise the [usual llxprt location](../README.md#profile--key-resolution).
Using saved connections sets that directory to mode `0700`.

```sh
ui() { printf '%s\n' "$1" | "$WORKER" ui --api-version 1; }

ui '{"v":1,"id":"c1","op":"providers.save","data":{"name":"local",
  "implementation":"openai-compatible","api":"chat",
  "endpoint":"http://127.0.0.1:8080/v1","auth_source":{"kind":"none"}}}'
```

A successful reply contains `"ok":true`, the connection `id` (`local` here) and
`revision` 1. Then save the profile, replacing `your-model-id`:

```sh
ui '{"v":1,"id":"p1","op":"profiles.save","data":{"base_revision":0,
  "patch":{"name":"local-chat","connection":"local","model":"your-model-id"}}}'
```

A `codex` profile also needs a positive `context_limit` in `patch`.

Use `base_revision` 0 to create a new profile. To update a worker-managed
profile, supply its current revision. The worker refuses stale writes and
does not overwrite hand-written profiles.

Endpoints must use `https`, except on loopback where `http` is accepted. They
cannot contain credentials, a query or a fragment. To change a saved connection,
send all its fields again with its `id` and current `revision` in `data`. Replies
show the auth reference as `ref_`, but requests must spell it `ref`.

### API type

| `implementation` | `api` |
| --- | --- |
| `openai-compatible`, `openaivercel` | `chat` |
| `openai` | `chat` or `responses` |
| `openai-responses` | `responses` |
| `anthropic` | `anthropic-messages` |
| `codex` | `responses` |

### Auth source

| `auth_source` | Use |
| --- | --- |
| `{"kind":"none"}` | A server that needs no key. Not allowed for `codex`. |
| `{"kind":"named-key","ref":"demo-key"}` | A key held by the worker. Not allowed for `codex`. |
| `{"kind":"local-oauth"}` | `codex` only. Start with `--localoauth` and sign in from **Authentication**. |
| `{"kind":"keychain","ref":"demo-key"}` | Resolves through the same worker credential lookup as `named-key`. This does not select a Codex OAuth account. |

### Sign in to Codex

Press **Ctrl+K → Authentication → Sign in to Codex**, even if you have no
saved connections. On macOS the worker uses the default Keychain bucket.
To use a token file instead, launch the chat with `--localoauth`. This flag
is required on platforms without macOS Keychain and for connections that
specify `local-oauth`.

Check the store shown in the confirmation. **Cancel** has focus first.
Choose **Continue** to replace the shared Codex login in that store. The
worker never falls back to the other store. For a named Keychain bucket,
use `llxprt-code-rs --oauth-login --oauth-bucket NAME` in a terminal instead.

Visit the URL shown in the panel and enter the code in your browser. Keep it
private. Esc cancels the waiting worker. On success you return to your draft.
The chat never sends a failed prompt again on its own. The device code stays
out of chat history and preferences. [Local storage details](../docs/local-oauth.md).

### Authentication status

Press **Ctrl+K** and choose **Authentication** to inspect a saved connection. The
chat shows its configured auth method and credential-presence status from the
worker's read-only status operation. For `local-oauth`, the worker checks local
store metadata without reading or resolving a profile. Unknown presence remains
unknown. Presence is not a sign-in check: the chat does not verify credentials
by contacting the provider. It does not display credential references or
endpoints. **Sign-in instructions** shows the separate worker CLI command
without starting login. Without `--localoauth`, the chat never switches to
local storage. The chat does not support logout.

For `named-key`, the worker reads `LLXPRT_PROVIDER_KEY_<NAME>` first, then the
secure store (service `llxprt-code-provider-keys`, account `<ref>`). `<NAME>` is
the ref in capitals with `-` and `.` changed to `_`. To set it for one shell
without writing it to history:

```sh
read -rs LLXPRT_PROVIDER_KEY_DEMO_KEY && export LLXPRT_PROVIDER_KEY_DEMO_KEY
```

Ctrl+K → **List models by provider** opens the saved connection picker. Selecting
a connection asks the worker to list models for a supported `chat` API endpoint
ending in `/v1`, using `none`, `named-key` or `keychain` auth. Model discovery is performed
by the worker, not by the chat process. The compiled worker's loopback tests
cover distinct model lists and auth handling.

```sh
ui '{"v":1,"id":"m1","op":"models.list","data":{"id":"local","revision":1}}'
```

## Use an existing profile

A compatible profile is a file named `<name>.json` in the `profiles` directory
of your configuration directory. This one uses a keyless local server:

```json
{
  "version": 1,
  "provider": "openai",
  "model": "your-model-id",
  "modelParams": {},
  "ephemeralSettings": { "base-url": "http://127.0.0.1:8080/v1" }
}
```

Copy your file there and launch with `--profile <name>`. The name may contain
letters, digits, `_` and `-`, up to 64 characters. Profiles that set
`auth-keyfile` or `auth-key-name` also work.

Not every classic llxprt profile works. A top-level `auth` object is refused
with `top-level 'auth' credential policy is not supported`. Load-balancer
profiles and unknown top-level settings are refused too. See
[profile compatibility](../docs/profile-compatibility.md).

## Start and reopen a session

```sh
"$CHAT" --worker "$WORKER" --profile local-chat \
  --cwd /path/to/your/project --session notes-1
```

Omit both session flags for a **fresh session**. Chat generates an ID once per
launch and keeps using it until you switch chats.

Use `--continue` to reopen the most recently active session in `--cwd`. If
none matches, chat tells you and starts fresh. If any stored session is busy or
unavailable, chat refuses to guess which conversation is newest. Don't combine
it with `--session`.

Use `--session ID` to create or reopen a session, including `default`.
Both chat and the worker also accept an exact saved display name, for example
`--session "Menu improvements"`. An existing ID wins over a matching name.
Names only match in the current workspace. If several conversations share a
name, choose one of the IDs in the error message. Renaming a conversation
does not change its ID or workspace.

IDs allow letters, digits, `_` and `-`, up to 64 characters. The ID may be sent
to the provider as a cache key, so keep project names and secrets out of it.

**Sessions** shows this directory's sessions first. Other entries show their
pinned directory. Relaunch with that `--cwd` to continue there. If the directory
was replaced, use **New chat** instead. List saved IDs with:

```sh
ui '{"v":1,"id":"s1","op":"sessions.list","limit":50}'
```

This build reads and writes **session format 19** only. Earlier sessions are
refused and there is no migration. See
[session storage](../docs/session-storage.md).

Use **New chat** to create a distinct session, even when the chat was launched
with `--session`. The new ID is generated by the chat and remains selected until
you switch sessions again. Use **Sessions** to reopen a saved session; turn
confirmation is checked against the session submitted for that turn.

Choose **List models by provider** to open the **Providers** picker. It lists
saved connections, not built-in providers. Use **New connection** if it is empty.
Selecting a connection opens model discovery.
Choosing a model binds that connection and model to later turns. The **Profiles**
picker binds the selected saved profile to later turns. **Configure model** and
**New connection** open editable forms; Tab moves between fields, Shift+Tab moves
back, Enter submits, and Esc cancels.

**Rename chat** opens a name field and persists the label in chat preferences.
**Recall last prompt** restores the latest prompt to the composer. Switching or
creating a chat while another turn runs leaves that turn bound to its submitted
session. The queue remains attached to its captured chat and resumes dispatch as
soon as it is unpaused while idle.

## Keys

Enter sends. Esc cancels a running turn from the composer. Ctrl+C quits when idle. Ctrl+J or Alt+Enter adds a line. Ctrl+K opens **Find an action**,
and its "Keyboard shortcuts" entry lists every binding.

### Safe paste

Use this when your terminal sends each pasted line as a separate prompt. Press
**Ctrl+V**, paste, then press **Ctrl+D twice**. The text goes into the composer
and nothing is sent until you press Enter. **Ctrl+P** shows collapsed paste
blocks.

### Links

Links in the transcript open only after you confirm the destination.

1. Press **Tab** to focus the transcript.
2. Press **Tab** until the link is selected, then **Enter**.
3. The dialog shows the destination with Cancel selected. Press **Tab** then
   **Enter** to open it, **c** to copy it, or **Esc** to cancel.

### Queue

Press Enter while a turn is running to queue the prompt. **Ctrl+Q** shows the
queue and **Ctrl+Alt+Q** pauses or resumes it. It holds up to 8 prompts and
2 MiB in total, and is lost when you quit.

A failed or cancelled turn pauses the queue. The failed prompt is retained
separately, so a draft or pasted blocks entered while the turn ran stay intact.
Use Ctrl+K → **Recover failed prompt** to append the retained prompt to the
composer; it is never retried automatically. Check whether it reached the
provider before sending it again. Resuming an idle queue dispatches its first
prompt immediately. Each queued prompt keeps its captured session, profile and
model. **Move queue item up**, **Move queue item down**, and **Remove queue item**
open a picker. Use Up/Down to select any queued item, Enter to apply the action,
and Esc to leave the queue unchanged. The first and last items cannot move
beyond the queue boundaries.

If your terminal intercepts a shortcut, move it at launch, for example
`--bind safe-paste=F4 --bind queue-pause=F5`. Copy, mouse, tmux limits and
recovery are in [Using llxprt-chat in a terminal](docs/terminal.md).

## Other limits

- **Worktrees** offers a removal dry run. It never removes a worktree.

## Troubleshooting

| Message | Cause and fix |
| --- | --- |
| `auth-key-name could not be resolved` | Export the variable in the shell that starts the chat, or add the key to the secure store. |
| `session is pinned to ...` | Use the session's original `--cwd`, or a new session ID. |
| `model-connectivity` | Check that the server is running and the endpoint is right. |
| `ignored unrecognized ephemeralSettings key(s): llxprt-connection` | Expected with profiles saved above. The chat may label it `unparseable stderr line`. |
| `completion uncertain` | The chat could not confirm the result. Reopen the session before resending. |

## Rendered terminal tests

These tests run the real chat binary under a pseudo terminal with a scripted
worker. They need `python3`:

```sh
cargo test --offline --locked --manifest-path llxprt-chat/Cargo.toml \
  --test pty_restoration --test terminal_copy \
  --test terminal_modes --test terminal_paste
```

The tmux journey also needs `tmux` and `rsvg-convert`. It uses private sockets
and writes screen text, raw captures and images to the output directory. Run it
with:

```sh
cargo build --offline --locked --manifest-path llxprt-chat/Cargo.toml
python3 llxprt-chat/tests/tmux/journey.py \
  "$PWD/llxprt-chat/target/debug/llxprt-chat" /tmp/chat-journey
```

## Project chat trial (through #556)

Open **Ctrl+K → Projects** (or Ctrl+B outside tmux). To open directly from the
repository root, with the release binaries built:

```sh
./workbench.sh
```

Append your normal `--profile NAME` or `--localoauth` options. The launcher
uses `--project llxprt-code-rs`. The first launch names the home project and
opens its coordinator. Subsequent launches reopen that coordinator without
creating another session. Explicit `--session ID` or `--continue` takes
precedence. Opening Projects from standalone chat keeps your current chat.

- **Tab** moves between Projects and the composer. Arrows and typing move or
  filter the selection; **Enter** opens it. **Esc** backs out of Sessions to
  Projects, then back to chat. On a small screen the focused browser takes
  the whole screen. In the workbench, use **Ctrl+K → Focus reader** to read.
- **Coordinator** opens the project's designated chat at full height. **Sessions**
  opens a searchable list above chat. The heading over the composer shows the
  actual destination. **+ New session** creates a conversation in this project;
  **Import** identifies unassigned sessions from the same checkout. Rename a
  conversation with **Ctrl+K → Rename chat**.
- **+ New project** asks for a name and starts a separate coordinator. All
  projects in this trial use the **same launch directory**; this does not
  create a worktree or isolate filesystem edits. Selecting a different project
  returns to its coordinator. Wait for a running turn to finish before switching.
- **Ctrl+K → Profiles** changes the current conversation. **Set project default**
  uses its saved profile for new sessions, otherwise they use the launch profile.
  **Set coordinator default** overrides the project default for a new successor
  created with **New coordinator**. **Use as coordinator** designates the current
  chat instead. New sessions start with tools off. A coordinator is a chat, not
  an automatic dispatcher in this trial.
- Project membership, coordinator and saved profile references persist in private
  chat preferences. Unsent drafts survive switching, **not quitting**. If the
  provider reports `model_not_found`, select a working saved profile in
  **Ctrl+K → Profiles**. Then use **Ctrl+K → Recover failed prompt** before
  quitting. This restores text to the editor without sending it.

**Ctrl+K → Hide projects** hides the panels. To change the preset, pass an ordered JSON
array in `LLXPRT_CHAT_LAYOUT` on launch. For example, to swap sides and move
Sessions below Chat, prefix the launch command with this assignment:

```sh
LLXPRT_CHAT_LAYOUT='[{"id":"nav","plugin":"projects","edge":"right","size":30},{"id":"list","plugin":"sessions","edge":"bottom","size":8},{"id":"main","plugin":"chat","edge":"fill"}]'
```

The host accepts registered compiled plugins, not executable code in JSON.
Each ID must be unique. Docks consume space in order (left/right columns or
upper/lower rows, minimum 3); exactly one `fill` mount gets the remaining area.
Small screens show a focused dock full-screen. Multiple mounts do not create
additional independent chat engines. Unset both variables for normal startup.
