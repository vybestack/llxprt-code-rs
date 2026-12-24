# Using llxprt-chat in a terminal

This page covers paste, copy, keys, links and recovery. It describes what was
measured on macOS with tmux 3.8, directly and with one tmux inside another.
Nothing here has been measured in iTerm2 or Konsole. The SSH observations below
use trusted SSH localhost through the tmux test, not a desktop SSH client.

## Native iTerm2 and Konsole exercise for #459

From the repository root, run:

```sh
python3 ./llxprt-chat/tests/desktop/issue459.py
```

Run it separately in iTerm2 and Konsole. It starts the existing release
binaries `./llxprt-chat/target/release/llxprt-chat` and
`./target/release/llxprt-code-rs`; it does not build either one. Python creates
mode-0700 temporary configuration and workspace, starts an HTTP server bound
to IPv4 loopback, removes proxy variables for the child process, and removes
all temporary files on exit. The only request route serves a synthetic
Markdown answer. The answer's `example.invalid` link is sent only to a temporary
local recorder after confirmation; the recorder makes no network request. The
script never accesses your clipboard or saved profiles. It counts requests
and compares the prompt in memory without logging your input.

Press Enter to start. Paste `native terminal check` without a trailing newline.
Check that it stays in the composer. Open the palette with Ctrl+K, then press
Esc. Press Enter once to send the prompt. Wait for `Ctrl+C quit` in the header.
While it says `Ctrl+C cancel`, quitting would interrupt the turn.

Try selecting the synthetic reply with the mouse. Press Tab to enter the
reader and Tab again to select the link. Press Enter and check that Cancel
has focus. Cancel once, reopen the link and choose Open with Tab and Enter.
The recorder must receive `https://example.invalid/issue459` exactly once.
Press Esc to leave the reader, then Ctrl+C to quit. Check that your shell
prompt and cursor appear normally.

The runner compares terminal modes before launch and after exit. If they
differ, it reports a failure and restores the original modes. The summary also
shows the HTTP request count, exact prompt match, exit status and whether the
local recorder received the link. Check physical paste framing, native
selection, palette interaction, confirmation focus and shell rendering by hand
in both iTerm2 and Konsole. A PTY run only verifies the behavior of that PTY.

### Optional input-framing probe

To check only what a foreground terminal delivers, run:

```sh
python3 ./llxprt-chat/tests/desktop/issue459.py --probe-only
```

Type `native terminal check` and press Enter. Then paste the exact same text
without a newline and press Enter to finish. The first line is read with echo
disabled; raw input begins immediately after it. The probe requests bracketed
paste and has no timeout; each phase accepts at most 128 bytes. Ctrl+C cancels
the raw phase. Terminal settings and the requested paste mode are restored or
disabled on exit and interruption.

The report contains only an expected-match boolean, byte counts, framing
classification, and ICANON, ECHO, ISIG and IXON values before, during raw input
and after. `framed` means both markers arrived, `stripped` means no start
marker arrived, and `incomplete` means a start marker arrived without an end.
`stripped` cannot distinguish a terminal that lacks bracketed paste from a
layer that removed markers. Matching bytes and framing describe this one local
TTY path; they do not prove a desktop application initiated native paste, or
that another terminal configuration behaves the same way. The probe never
requests or reads a clipboard, launches the chat, or changes the default
walkthrough.

## Launch options

| Option | Effect |
| --- | --- |
| `--copy select\|osc52\|tmux` | Where an explicit copy goes. The default, `select`, writes no clipboard. |
| `--mouse` | Start with mouse capture on. It is off by default. |
| `--no-hyperlinks` | Do not emit terminal hyperlinks. |
| `--opener PATH` | Program that receives a confirmed link as its only argument. Default: `open` on macOS, `xdg-open` elsewhere. |
| `--bind ID=KEY` | Move a binding to another key. Repeatable. |

## Paste

A terminal with bracketed paste marks where a paste starts and ends. The chat
takes the whole paste as one edit. Pasted bytes never run a key binding and
never send. CR and CRLF become LF. Tabs, trailing newlines and other whitespace
are kept and sent as pasted. A paste of four lines or 1,000 characters shows as
a marker such as `[4 lines pasted #1]`.

A paste over 2 MiB is discarded as a whole, and the screen says so.

If the end marker never arrives, the screen shows `Receiving paste`. After one
second of quiet, press Ctrl+D twice to end it, or paste anything again. Ending
it inserts what arrived and sends nothing.

### When the terminal does not mark pastes

Without the markers, a pasted newline and a typed Enter are the same byte, so
each pasted line is sent as its own prompt. Press Ctrl+V (safe paste) before
pasting. Then paste, and press Ctrl+D twice to finish. Nothing is sent until you
press Enter.

## Copy and selection

Mouse capture is off, so the terminal's own drag selection works. F2 switches
capture on and off.

| Action | How |
| --- | --- |
| Copy the reply or the selected source | F3 |
| Copy the text on screen without gutters or wrap breaks | palette: Copy visible text |
| Show the source unwrapped for native selection | palette: Plain text view |
| Copy a link | activate it, then press `c` |

With `--copy select`, a copy action opens the plain view. The terminal wraps
long lines itself there, so a selection keeps them as one line. In tmux copy
mode this held for both layers of a nested session.

`--copy osc52` asks the terminal to set its clipboard. The terminal may refuse
and the chat cannot tell. In tmux, `set-clipboard` must be `on` in the server
that runs the chat. An outer tmux with `set-clipboard off` leaves the text in
the inner server's buffer only.

`--copy tmux` loads the buffer of the tmux server the chat runs in. Paste it
with prefix `]`. In a nested session that is the inner server. Outside tmux the
chat shows the text instead.

A copy is limited to 64 KiB. Larger text opens the plain view. The chat never
reads a clipboard.

## Keys

The palette (Ctrl+K) lists actions. "Keyboard shortcuts" lists every binding.

| ID | Keys |
| --- | --- |
| `palette` | Ctrl+K |
| `newline` | Ctrl+J, Shift+Enter, Alt+Enter, Ctrl+Enter |
| `thinking` | Ctrl+T |
| `queue-show` | Ctrl+Q |
| `queue-pause` | Ctrl+Alt+Q |
| `inspect-pastes` | Ctrl+P |
| `inspect-recall` | Ctrl+Up, Alt+Up, Ctrl+R |
| `jump-top` | Ctrl+Home, Alt+Home |
| `jump-latest` | Ctrl+End, Ctrl+Down, Alt+End, Alt+Down |
| `safe-paste` | Ctrl+V |
| `mouse` | F2 |
| `copy-reply` | F3 |
| `suspend` | Ctrl+Z |
| `redraw` | Ctrl+L |

In tmux with its default settings, Shift+Enter and Ctrl+Enter arrive as plain
Enter and send the prompt. Use Ctrl+J or Alt+Enter for a new line.

In a nested tmux, a lone Escape took about half a second to reach the chat,
although `escape-time` was 10 ms in both servers. It arrived at once with a
single tmux.

A desktop or terminal may take some chords first, such as Ctrl+Up on macOS.
Use the listed alternative or `--bind`, for example
`--bind queue-pause=F4`. The chat refuses at launch a binding that conflicts,
that would stop a key from typing, or that terminals cannot send apart from
Backspace, Tab or Enter.

Ctrl+C closes an open panel. At the composer it cancels a running turn, or
quits. With an unsent draft or queued prompts it takes two presses to quit.

## Links

Only `http` and `https` links without credentials or control characters are
active. Activating one opens a confirmation that shows the destination, with
Cancel focused.

## Restoration and recovery

The chat restores the terminal on exit, on error, on panic, on SIGTERM, SIGHUP,
SIGINT and SIGQUIT, and around suspend. SIGKILL cannot be handled. If the chat
is killed that way, type this and press Ctrl+J:

```sh
stty sane; printf '\033[?1000l\033[?1006l\033[?2004l\033[?25h\033[?1049l'
```

Exit status is 0 for a normal quit, 2 for a launch or runtime error, 3 when the
terminal went away, and 128 plus the signal number after a handled signal.

## Testing

`cargo test` runs the real binary under a pseudo terminal
(`tests/terminal_*.rs`). The tmux journey is run by hand. It needs `tmux`,
`python3` and `rsvg-convert`:

```sh
cargo build --offline --locked
python3 tests/tmux/journey.py "$PWD/target/debug/llxprt-chat" /tmp/chat-journey
```

It uses private tmux sockets, a scripted worker and synthetic text. It writes
results, numbered screen text, raw captures and images to the output directory.

To check an SSH PTY, build a release binary when no other gate is using the
Cargo target directory, then capture the run in an evidence directory:

```sh
cargo build --release --offline --locked -p llxprt-chat
python3 tests/tmux/journey.py "$PWD/target/release/llxprt-chat" \
  "$PWD/../tmp/llxprt-evidence/issue459/ssh" --ssh
```

The SSH mode uses the existing SSH localhost service only, forced to IPv4,
with `BatchMode=yes`, `StrictHostKeyChecking=yes`, and all forwarding disabled.
It does not add client keys, alter account configuration, or write to the home
directory. The suite runs a fresh synthetic worker and exercises raw paste,
safe-paste fallback, Ctrl+K, synthetic links, native tmux selection, cursor
reporting and terminal resizing through SSH. It leaves the existing SSH service
running. These are SSH-over-PTY observations, not iTerm2, Konsole or physical
desktop clipboard observations. If localhost SSH is not already trusted and
available in BatchMode, stop without weakening host verification; do not
connect to another host. The saved captures and JSON results are the evidence
for each run.
