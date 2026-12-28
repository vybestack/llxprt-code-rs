#!/usr/bin/env python3
"""Drive llxprt-chat inside private tmux servers, directly and nested.

usage: journey.py /absolute/path/to/llxprt-chat OUTDIR [--ssh]

Every server has its own socket under a temporary directory and reads no
configuration. No client is attached to the outermost server, so OSC 52 and
load-buffer can reach nothing but these servers' own buffers. The worker is a
script with synthetic replies. Exit status 0 means every check passed.

OUTDIR receives results.json, observations.json and, per captured screen,
numbered text, the raw ANSI capture and an image.
"""
import html, json, os, re, shlex, shutil, subprocess, sys, tempfile, time, unicodedata

if len(sys.argv) not in (3, 4) or not os.path.isabs(sys.argv[1]):
    raise SystemExit(__doc__)
BIN, OUT = sys.argv[1], os.path.abspath(sys.argv[2])
os.makedirs(OUT, exist_ok=True)
FX = tempfile.mkdtemp(prefix="llx459-ssh-" if len(sys.argv) == 4 else "llx459-", dir="/tmp")
WORK = os.path.join(FX, "work")
os.makedirs(WORK)

LONG = ("A long synthetic line that is wider than any of the three test terminals so that "
        "it wraps, and a faithful copy has to bring it back as one line with no break added.")
REPLY = ("## Synthetic heading\n\n> a quoted remark\n\nRead [the guide](https://example.test/guide)"
         " first.\n\n```sh\nfor f in *; do echo \"$f\"; done\n```\n" + LONG + "\nwide \u6f22\u5b57 and e\u0301 end.")
PASTE = ("alpha\tone\ncombining e\u0301 wide \u6f22\u5b57 \U0001F600\n[4 lines pasted #1]\n"
         "chords \x03 \x0b \x11 end\nlast line\n")

WORKER = r'''#!/usr/bin/env python3
import json, os, sys
base = os.path.dirname(os.path.abspath(__file__))
r = json.loads(sys.stdin.readline())
open(os.path.join(base, "requests.jsonl"), "a").write(json.dumps(r) + "\n")
if r["op"] == "capabilities":
    d = {"ops": ["capabilities", "turn.run"]}
elif r["op"] == "turn.run":
    d = {"status": "ok", "session_id": r["session"], "branch_id": "b1", "turn": 1,
         "summary": open(os.path.join(base, "reply.txt"), encoding="utf-8").read()}
else:
    print(json.dumps({"v": 1, "id": r["id"], "ok": False, "error": {
        "code": "unsupported", "message": "unsupported", "retryable": False, "exit": 2}}))
    sys.exit(2)
print(json.dumps({"v": 1, "id": r["id"], "ok": True, "data": d}))
'''

# Records the bytes an application receives while it holds the terminal raw.
PROBE = r'''#!/usr/bin/env python3
import os, select, sys, termios, tty
out, bracket = sys.argv[1], sys.argv[2] == "bracketed"
saved = termios.tcgetattr(0)
tty.setraw(0)
if bracket:
    os.write(1, b"\x1b[?2004h")
os.write(1, b"PROBE READY")
data = b""
if select.select([0], [], [], 10)[0]:
    while select.select([0], [], [], 0.7)[0]:
        data += os.read(0, 65536)
if bracket:
    os.write(1, b"\x1b[?2004l")
termios.tcsetattr(0, termios.TCSAFLUSH, saved)
open(out, "wb").write(data)
print("PROBE DONE")
'''

for name, text in (("worker", WORKER), ("probe", PROBE), ("reply.txt", REPLY)):
    path = os.path.join(FX, name)
    open(path, "w", encoding="utf-8").write(text)
    os.chmod(path, 0o755)
WORKER_PATH, PROBE_PATH = os.path.join(FX, "worker"), os.path.join(FX, "probe")

ENV = {"PATH": os.environ["PATH"], "HOME": FX, "LANG": "en_US.UTF-8",
       "LC_CTYPE": "en_US.UTF-8", "TERM": "xterm-256color", "SHELL": "/bin/sh"}
RESULTS, NOTES = [], {}


SSH = None


class ExistingLocalSsh:
    """Use only an already-trusted localhost SSH service and account."""
    def __init__(self):
        self.ssh = ["ssh", "-4", "-F", "/dev/null", "-tt", "-o", "BatchMode=yes",
                    "-o", "StrictHostKeyChecking=yes", "-o", "ClearAllForwardings=yes",
                    "localhost"]
        subprocess.run(self.ssh + ["true"], check=True, env=ENV,
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)

    def command(self, remote):
        return " ".join(shlex.quote(arg) for arg in self.ssh) + " " + shlex.quote(remote)

    def close(self):
        pass




class Server:
    def __init__(self, name):
        self.sock = os.path.join(FX, name)
        self.run("kill-server", check=False)

    def run(self, *args, data=None, check=True):
        p = subprocess.run(["tmux", "-u", "-S", self.sock, "-f", "/dev/null", *args], env=ENV,
                           input=data, capture_output=True, check=False)
        if check and p.returncode:
            raise RuntimeError("tmux %s: %s" % (args, p.stderr.decode()))
        return p.stdout.decode("utf-8", "replace")

    def start(self, cols, rows, command):
        self.run("start-server", ";", "set", "-g", "status", "off", ";",
                 "set", "-s", "escape-time", "10", ";",
                 "set", "-g", "default-terminal", "tmux-256color", ";",
                 "set", "-as", "terminal-features", ",*:clipboard:hyperlinks:RGB", ";",
                 "new-session", "-d", "-s", "t", "-x", str(cols), "-y", str(rows), command)

    def buffers(self):
        return self.run("list-buffers", "-F", "#{buffer_name}", check=False).split()

    def buffer(self):
        return self.run("show-buffer", check=False)

    def clear_buffers(self):
        for name in self.buffers():
            self.run("delete-buffer", "-b", name)

    def stop(self):
        self.run("kill-server", check=False)


class Terminal:
    """The pane a user types into. `inner` is where the application runs."""

    def __init__(self, layers, cols=80, rows=24):
        self.layers = layers
        self.outer = Server(layers + "-o")
        self.inner = self.outer if layers in ("direct", "ssh") else Server(layers + "-i")
        shell = "env PS1='$ ' bash --norc --noprofile -i"
        if layers == "direct":
            self.outer.start(cols, rows, shell)
        elif layers == "ssh":
            self.outer.start(cols, rows, SSH.command(shell))
            self.outer.run("set", "-s", "set-clipboard", "off")
        else:
            self.inner.start(cols, rows, shell)
            attach = "env -u TMUX tmux -u -S %s -f /dev/null attach -t t" % self.inner.sock
            self.outer.start(cols, rows, attach)
        try:
            self.wait("$")
        except RuntimeError:
            self.stop()
            raise

    def capture(self, *extra, server=None):
        return (server or self.outer).run("capture-pane", "-p", "-t", "t", *extra)

    def text(self):
        return self.capture()

    def wait(self, needle, gone=False, seconds=15):
        end = time.time() + seconds
        while time.time() < end:
            if (needle in self.text()) != gone:
                return True
            time.sleep(0.05)
        raise RuntimeError("%s: %s %r\n%s" % (self.layers, "still shows" if gone else "no",
                                               needle, self.text()))

    def keys(self, *names, pause=0.25):
        for name in names:
            self.outer.run("send-keys", "-t", "t", name)
            time.sleep(pause)

    def type(self, text):
        self.outer.run("send-keys", "-t", "t", "-l", text)
        time.sleep(0.25)

    def paste(self, text, framed=True):
        """Paste as the outermost terminal does, from its own buffer.

        -S keeps control bytes; tmux 3.8 otherwise rewrites them as ^C."""
        self.outer.run("load-buffer", "-b", "in", "-", data=text.encode())
        self.outer.run("paste-buffer", "-S", "-d", "-b", "in", "-t", "t", *(["-p"] if framed else []))
        time.sleep(0.6)

    def resize(self, cols, rows):
        self.outer.run("resize-window", "-t", "t", "-x", str(cols), "-y", str(rows))
        time.sleep(0.7)

    def launch(self, *args):
        for name in ("requests.jsonl",):
            if os.path.exists(os.path.join(FX, name)):
                os.remove(os.path.join(FX, name))
        shutil.rmtree(os.path.join(FX, "chat-home"), ignore_errors=True)
        command = ("clear; stty -g > %s/before; HOME=%s LLXPRT_CONFIG_HOME=%s/chat-home %s --profile fixture "
                   "--cwd %s --worker %s %s; echo EXIT=$?; stty -g > %s/after"
                   % (FX, FX, FX, BIN, WORK, WORKER_PATH, " ".join(args), FX))
        self.type(command)
        self.keys("Enter")
        # The title is cut at narrow widths; its start is not.
        self.wait("llxprt  ")

    def quit(self):
        self.wait("running", gone=True)
        self.keys("C-c")
        if "EXIT=" not in self.text():
            self.keys("C-c")
        self.wait("EXIT=0")
        time.sleep(0.3)

    def stop(self):
        self.outer.stop()
        self.inner.stop()


def prompts():
    path = os.path.join(FX, "requests.jsonl")
    if not os.path.exists(path):
        return []
    requests = [json.loads(line) for line in open(path)]
    return [r["prompt"] for r in requests if r["op"] == "turn.run"]


def wait_prompts(count):
    end = time.time() + 15
    while len(prompts()) < count and time.time() < end:
        time.sleep(0.05)
    return prompts()


def check(layers, name, passed, detail=""):
    RESULTS.append({"layers": layers, "check": name, "pass": bool(passed),
                    "detail": "" if passed else str(detail)[-1500:]})


# --- rendering -------------------------------------------------------------

BASE = [(0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16),
        (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229)]
BRIGHT = [(102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67),
          (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255)]


def palette(n):
    if n < 8:
        return BASE[n]
    if n < 16:
        return BRIGHT[n - 8]
    if n < 232:
        n -= 16
        steps = [0, 95, 135, 175, 215, 255]
        return (steps[n // 36], steps[n // 6 % 6], steps[n % 6])
    level = 8 + (n - 232) * 10
    return (level, level, level)


def sgr(state, params):
    numbers = [int(p) if p else 0 for p in re.split("[;:]", params)]
    while numbers:
        n = numbers.pop(0)
        if n == 0:
            state.update(fg=None, bg=None, bold=False, dim=False, underline=False, inverse=False)
        elif n in (1, 2, 4, 7):
            state[{1: "bold", 2: "dim", 4: "underline", 7: "inverse"}[n]] = True
        elif 30 <= n <= 37 or 90 <= n <= 97:
            state["fg"] = BASE[n - 30] if n < 90 else BRIGHT[n - 90]
        elif 40 <= n <= 47 or 100 <= n <= 107:
            state["bg"] = BASE[n - 40] if n < 100 else BRIGHT[n - 100]
        elif n in (38, 48) and numbers:
            kind = numbers.pop(0)
            if kind == 5:
                color = palette(numbers.pop(0))
            else:
                color, numbers = tuple(numbers[:3]), numbers[3:]
            state["fg" if n == 38 else "bg"] = color
        elif n in (39, 49):
            state["fg" if n == 39 else "bg"] = None


def image(ansi, cols, rows, cursor, path):
    cw, ch = 9, 18
    out = ['<svg xmlns="http://www.w3.org/2000/svg" width="%d" height="%d" font-family="Menlo" '
           'font-size="14">' % (cols * cw, rows * ch),
           '<rect width="100%" height="100%" fill="#000"/>']
    state = {}
    sgr(state, "0")
    link = False
    token = re.compile("\x1b\\[([0-9;:?]*)([@-~])|\x1b\\]8;[^;]*;([^\x07\x1b]*)(?:\x07|\x1b\\\\)|[\x0e\x0f]|(.)", re.S)
    for y, line in enumerate(ansi.split("\n")[:rows]):
        x = 0
        for m in token.finditer(line):
            if m.group(2) == "m":
                sgr(state, m.group(1))
            elif m.group(3) is not None:
                link = bool(m.group(3))
            elif m.group(4) is not None:
                c = m.group(4)
                if unicodedata.combining(c):
                    if out[-1].endswith("</text>"):
                        out[-1] = out[-1][:-7] + c + "</text>"
                    continue
                wide = 2 if unicodedata.east_asian_width(c) in "WF" else 1
                fg, bg = state["fg"] or (204, 204, 204), state["bg"] or (0, 0, 0)
                if state["inverse"]:
                    fg, bg = bg, fg
                if state["dim"]:
                    fg = tuple(v * 3 // 5 for v in fg)
                if bg != (0, 0, 0):
                    out.append('<rect x="%d" y="%d" width="%d" height="%d" fill="rgb%s"/>'
                               % (x * cw, y * ch, wide * cw, ch, bg))
                if c != " ":
                    out.append('<text x="%d" y="%d" fill="rgb%s"%s>%s</text>'
                               % (x * cw, y * ch + 13, fg,
                                  ' font-weight="bold"' if state["bold"] else "", html.escape(c)))
                if state["underline"] or link:
                    out.append('<rect x="%d" y="%d" width="%d" height="1" fill="rgb%s"/>'
                               % (x * cw, y * ch + 16, wide * cw, fg))
                x += wide
    if cursor:
        out.append('<rect x="%d" y="%d" width="%d" height="%d" fill="none" stroke="#f0f" '
                   'stroke-width="2"/>' % (cursor[0] * cw, cursor[1] * ch, cw, ch))
    out.append("</svg>")
    open(path + ".svg", "w", encoding="utf-8").write("\n".join(out))
    subprocess.run(["rsvg-convert", path + ".svg", "-o", path + ".png"], check=True)
    os.remove(path + ".svg")


def sanitize(text):
    text = re.sub(r"disk [\d.]+ GiB free", "disk N GiB free", text)
    text = re.sub(r"RAM [\d.]+/[\d.]+ GiB", "RAM N/N GiB", text)
    return text.replace(FX, "$FIXTURE")


def snapshot(term, name):
    facts = term.outer.run("display-message", "-p", "-t", "t",
                           "#{pane_width} #{pane_height} #{cursor_x} #{cursor_y} #{cursor_flag}")
    cols, rows, cx, cy, shown = (int(v) for v in facts.split())
    plain = sanitize(term.text()).split("\n")[:rows]
    ansi = sanitize(term.capture("-e"))
    path = os.path.join(OUT, "%s-%s-%dx%d" % (term.layers, name, cols, rows))
    cursor = (cx, cy) if shown else None
    header = "# %s %s %dx%d cursor=%s\n" % (term.layers, name, cols, rows, cursor)
    open(path + ".txt", "w", encoding="utf-8").write(
        header + "".join("%02d|%s\n" % (i, row) for i, row in enumerate(plain)))
    open(path + ".ansi", "w", encoding="utf-8").write(ansi)
    image(ansi, cols, rows, cursor, path)


# --- checks ----------------------------------------------------------------

def probe(term):
    """What the application's terminal delivers for one paste."""
    for framed, mode in ((True, "bracketed"), (True, "unrequested"), (False, "unframed")):
        out = os.path.join(FX, "probe.bin")
        term.type("clear; python3 %s %s %s" % (PROBE_PATH, out,
                                               "bracketed" if mode == "bracketed" else "plain"))
        term.keys("Enter")
        term.wait("PROBE READY")
        time.sleep(0.3)
        term.paste(PASTE, framed=framed)
        term.wait("PROBE DONE")
        data = open(out, "rb").read()
        NOTES["%s probe %s" % (term.layers, mode)] = data.decode("utf-8", "backslashreplace")


def chat(term):
    layers = term.layers
    before = None
    for cols, rows in ((120, 40), (80, 24), (40, 12)):
        term.resize(cols, rows)
        term.launch("--copy", "select" if layers == "ssh" else "tmux")
        snapshot(term, "1-before")
        term.paste(PASTE)
        term.wait("lines pasted #1]")
        sent = len(prompts())
        check(layers, "%dx%d framed paste is one block and sends nothing" % (cols, rows),
              sent == 0 and "Find an action" not in term.text(), term.text())
        snapshot(term, "2-pasted")
        term.keys("Enter")
        got = wait_prompts(1)
        check(layers, "%dx%d Enter sends the pasted bytes" % (cols, rows), got == [PASTE], got)
        term.wait("running", gone=True)
        term.keys("C-k")
        term.wait("Find an action")
        snapshot(term, "3-palette")
        term.keys("Escape")
        term.wait("Find an action", gone=True)
        term.keys("C-v")
        term.wait("Safe paste")
        term.paste("one\ntwo\nthree\nfour\n", framed=False)
        check(layers, "%dx%d safe paste holds unframed lines" % (cols, rows),
              len(prompts()) == 1, prompts())
        snapshot(term, "4-safe-paste")
        term.keys("C-d", "C-d")
        term.wait("lines pasted #")
        check(layers, "%dx%d finishing safe paste sends nothing" % (cols, rows),
              len(prompts()) == 1, prompts())
        snapshot(term, "5-recovered")
        # A start marker with no end, as a broken link leaves it.
        term.outer.run("send-keys", "-t", "t", "-H", *("%02x" % b for b in b"\x1b[200~lost\rtail"))
        time.sleep(1.5)
        stuck = "if stuck" in term.text()
        NOTES["%s %dx%d lost end marker is shown as receiving" % (layers, cols, rows)] = stuck
        snapshot(term, "6a-lost-end-marker")
        term.keys("C-d", "C-d")
        if stuck:
            term.wait("if stuck", gone=True)
        check(layers, "%dx%d a paste with no end sends nothing" % (cols, rows),
              len(prompts()) == 1, prompts())
        snapshot(term, "6b-after-lost-end-marker")
        term.quit()
        before, after = (open(os.path.join(FX, n)).read() for n in ("before", "after"))
        check(layers, "%dx%d termios restored after quit" % (cols, rows), before == after,
              (before, after))

    term.resize(80, 24)
    # Unframed multi-line text outside safe paste cannot be told from typing.
    term.launch()
    term.paste("first\nsecond\n", framed=False)
    got = wait_prompts(1)
    NOTES["%s unframed paste without safe paste sends" % layers] = got
    term.quit()

    term.launch()
    term.type("old words")
    term.keys("C-k")
    term.type("select whole")
    term.keys("Enter")
    snapshot(term, "6-selected")
    term.paste("new words")
    term.keys("Enter")
    got = wait_prompts(1)
    check(layers, "paste replaces the selected draft", got == ["new words"], got)
    term.wait("Synthetic heading")
    term.quit()


def chords(term):
    """What each chord does when it arrives through these layers."""
    term.launch()
    seen = {}
    for key, needle in (("C-k", "Find an action"), ("C-Up", "Last prompt"),
                        ("M-Up", "Last prompt"), ("C-r", "Last prompt")):
        term.keys(key, pause=0.5)
        seen[key] = "works" if needle in term.text() else "no effect"
        if needle in term.text():
            term.keys("Escape")
            term.wait(needle, gone=True)
    # A paused queue is the visible form of the drawer with nothing queued.
    term.keys("C-M-q", pause=0.5)
    seen["C-M-q"] = "works" if "paused" in term.text() else "no effect"
    closed = term.text()
    term.keys("C-q", pause=0.5)
    seen["C-q"] = "works" if term.text() != closed else "no effect"
    term.keys("C-q")
    term.keys("C-M-q")
    term.type("a")
    for key in ("C-j", "M-Enter", "S-Enter", "C-Enter"):
        count = len(prompts())
        term.keys(key, pause=0.5)
        if len(prompts()) > count:
            seen[key] = "sends (arrives as plain Enter)"
            term.wait("running", gone=True)
            term.type("a")
        else:
            term.type("b")
            seen[key] = "new line" if re.search(r"^  b", term.text(), re.M) else "no effect"
    NOTES["%s chords" % term.layers] = seen
    for key in ("C-k", "C-j", "M-Enter", "C-q", "C-M-q", "C-r", "M-Up"):
        check(term.layers, "%s reaches the application" % key,
              seen[key] in ("works", "new line"), seen)
    term.keys("C-c")
    term.quit()


def copying(term):
    layers = term.layers
    source = REPLY
    term.resize(80, 24)
    term.launch("--copy", "select" if layers == "ssh" else "tmux")
    term.type("question")
    term.keys("Enter")
    term.wait("end.")
    term.wait("running", gone=True)
    snapshot(term, "7-reply")
    ansi = term.capture("-e", server=term.inner)
    check(layers, "validated link is a terminal hyperlink",
          "]8;" in ansi and "https://example.test/guide" in ansi, ansi[-600:])
    if layers != "ssh":
        for server in (term.inner, term.outer):
            server.clear_buffers()
        term.keys("F3", pause=0.8)
        got = term.inner.buffer()
        check(layers, "F3 loads the reply source into the application's tmux buffer", got == source, got)
        if layers == "nested":
            check(layers, "the outer buffer is untouched", not term.outer.buffers(),
                  term.outer.buffer())
        snapshot(term, "8-copied")
    else:
        NOTES["ssh clipboard"] = "not exercised; --copy select avoids the real desktop clipboard"

    term.keys("C-k")
    term.type("plain text view")
    term.keys("Enter", pause=0.8)
    term.wait("Esc closes")
    snapshot(term, "9-plain-view")
    # Select with each layer's copy mode, from the first cell to the
    # end of the wrapped long line.
    for label, server in (("inner", term.inner), ("outer", term.outer)):
        if layers == "direct" and label == "outer":
            continue
        rows = server.run("capture-pane", "-p", "-t", "t").split("\n")
        # The long line ends on the row above the one that follows it.
        last = next(i for i, row in enumerate(rows) if row.startswith("wide ")) - 1
        server.clear_buffers()
        server.run("copy-mode", "-t", "t")
        server.run("send-keys", "-t", "t", "-X", "top-line")
        server.run("send-keys", "-t", "t", "-X", "start-of-line")
        server.run("send-keys", "-t", "t", "-X", "begin-selection")
        server.run("send-keys", "-t", "t", "-N", str(last), "-X", "cursor-down")
        server.run("send-keys", "-t", "t", "-X", "end-of-line")
        server.run("send-keys", "-t", "t", "-X", "copy-selection-and-cancel")
        time.sleep(0.3)
        got = server.buffer().rstrip("\n")
        NOTES["%s %s copy-mode selection keeps the long line whole" % (layers, label)] = LONG in got
        NOTES["%s %s copy-mode selection" % (layers, label)] = got
        if label == "inner":
            check(layers, "copy mode over the plain view gives the wrapped line unbroken",
                  LONG in got, got)
    term.keys("Escape", pause=0.5)
    term.wait("Esc closes", gone=True)
    term.quit()


def clipboard(term):
    """OSC 52 under each combination of the servers' clipboard policy."""
    combos = ((("on", "on"),) if term.layers == "direct" else
              (("on", "on"), ("on", "off"), ("off", "on")))
    if term.layers == "direct":
        combos = (("on", "on"), ("off", "off"), ("external", "external"))
    for inner, outer in combos:
        term.outer.run("set", "-s", "set-clipboard", outer)
        term.inner.run("set", "-s", "set-clipboard", inner)
        term.launch("--copy", "osc52")
        term.type("question")
        term.keys("Enter")
        term.wait("end.")
        term.wait("running", gone=True)
        for server in (term.inner, term.outer):
            server.clear_buffers()
        term.keys("F3", pause=1.0)
        seen = {"application server": term.inner.buffer() == REPLY}
        if term.layers == "nested":
            seen["outer server"] = term.outer.buffer() == REPLY
        NOTES["%s osc52 inner=%s outer=%s delivered" % (term.layers, inner, outer)] = seen
        if inner == "on":
            check(term.layers, "osc52 reaches the permitting server (outer=%s)" % outer,
                  seen["application server"], seen)
        else:
            check(term.layers, "osc52 refused by inner=%s writes no buffer" % inner,
                  not term.inner.buffers() and not (term.layers == "nested" and term.outer.buffers()),
                  seen)
        term.quit()


def restoration(term):
    layers = term.layers
    term.launch()
    term.keys("C-z", pause=1.0)
    term.wait("Stopped")
    term.type("clear; stty -g > %s/stopped; stty -a | tr ' ' '\\n' | grep -E '^-?(icanon|echo|isig|ixon)$'" % FX)
    term.keys("Enter", pause=0.8)
    stopped, before = (open(os.path.join(FX, n)).read() for n in ("stopped", "before"))
    NOTES["%s termios while suspended" % layers] = [
        line for line in term.text().split("\n") if re.match(r"^-?(icanon|echo|isig|ixon)$", line)]
    check(layers, "suspend leaves the shell's own terminal settings",
          "icanon" in NOTES["%s termios while suspended" % layers], (stopped, before))
    term.type("fg")
    term.keys("Enter", pause=1.0)
    term.wait("Ctrl+C quit")
    term.type("after resume")
    check(layers, "resume redraws and takes input", "> after resume" in term.text(), term.text())
    snapshot(term, "10-resumed")
    term.keys("C-c", "C-c")
    term.wait("llxprt  ", gone=True)
    term.type("echo RESUMED_EXIT=$?")
    term.keys("Enter")
    term.wait("RESUMED_EXIT=0")
    term.launch()
    term.paste("x")
    pid = subprocess.run(["pgrep", "-f", "%s --profile fixture --cwd %s" % (BIN, WORK)],
                         capture_output=True, text=True).stdout.split()
    if len(pid) == 1:
        os.kill(int(pid[0]), 15)
        term.wait("EXIT=143")
        time.sleep(0.3)
        before, after = (open(os.path.join(FX, n)).read() for n in ("before", "after"))
        check(layers, "SIGTERM restores termios", before == after, (before, after))
        snapshot(term, "11-after-sigterm")
    else:
        check(layers, "SIGTERM restores termios", False, "no single process: %s" % pid)


RECOVERY = ("stty sane; printf '\\033[?1000l\\033[?1006l\\033[?2004l\\033[?25h\\033[?1049l'")


def killed(term):
    """SIGKILL cannot be handled; the documented commands must recover."""
    term.launch("--mouse")
    pid = subprocess.run(["pgrep", "-f", "%s --profile fixture --cwd %s" % (BIN, WORK)],
                         capture_output=True, text=True).stdout.split()
    if len(pid) != 1:
        check(term.layers, "recovery after SIGKILL", False, "no single process: %s" % pid)
        return
    os.kill(int(pid[0]), 9)
    time.sleep(1.0)
    term.type(RECOVERY)
    term.outer.run("send-keys", "-t", "t", "C-j")
    time.sleep(0.8)
    term.type("clear; stty -a | tr ' ' '\\n' | grep -E '^-?(icanon|echo|isig|ixon)$'")
    term.keys("Enter", pause=0.8)
    flags = [l for l in term.text().split("\n") if re.match(r"^-?(icanon|echo|isig|ixon)$", l)]
    modes = term.inner.run("display-message", "-p", "-t", "t",
                           "#{alternate_on} #{mouse_standard_flag} #{cursor_flag}").strip()
    NOTES["%s after SIGKILL and recovery" % term.layers] = {"stty": flags, "alt mouse cursor": modes}
    check(term.layers, "recovery after SIGKILL",
          sorted(flags) == ["echo", "icanon", "isig", "ixon"] and modes == "0 0 1", (flags, modes))


def main():
    global SSH
    if len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] != "--ssh"):
        raise SystemExit(__doc__ + "\nAppend --ssh to run only the private loopback SSH checks.")
    NOTES["tmux"] = subprocess.run(["tmux", "-V"], capture_output=True, text=True).stdout.strip()
    layers_to_test = ("ssh",) if len(sys.argv) == 4 else ("direct", "nested")
    steps = (probe, chat, copying) if layers_to_test == ("ssh",) else (
        probe, chat, chords, copying, clipboard, restoration, killed)
    try:
        if layers_to_test == ("ssh",):
            SSH = ExistingLocalSsh()
            NOTES["ssh"] = {"server": "existing localhost SSH service", "address family": "IPv4 loopback",
                            "auth": "BatchMode=yes using existing client configuration",
                            "host verification": "StrictHostKeyChecking=yes using existing known_hosts",
                            "forwarding": "ClearAllForwardings=yes"}
        for layers in layers_to_test:
            for step in steps:
                term = None
                try:
                    term = Terminal(layers)
                    step(term)
                except Exception as error:  # record it and go on to the next step
                    check(layers, step.__name__ + " completed", False, error)
                finally:
                    if term:
                        term.stop()
    finally:
        if SSH:
            SSH.close()
    if len(sys.argv) == 4:
        os.makedirs(OUT, exist_ok=True)
        with open(os.path.join(OUT, "ssh-runtime.json"), "w") as file:
            json.dump(NOTES.get("ssh", {}), file, indent=2)
    open(os.path.join(OUT, "results.json"), "w").write(json.dumps(RESULTS, indent=1))
    open(os.path.join(OUT, "observations.json"), "w").write(
        json.dumps(NOTES, indent=1, ensure_ascii=False))
    shutil.rmtree(FX, ignore_errors=True)
    failed = [r for r in RESULTS if not r["pass"]]
    for r in failed:
        print("FAIL", r["layers"], r["check"], "\n", r["detail"])
    print("%d checks, %d failed" % (len(RESULTS), len(failed)))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
