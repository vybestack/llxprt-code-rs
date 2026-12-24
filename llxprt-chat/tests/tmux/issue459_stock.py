#!/usr/bin/env python3
"""Repeatable stock chat/worker acceptance journey for issue 459.

Usage: python3 issue459_stock.py /absolute/chat /absolute/worker /absolute/evidence-dir
Runs the release binaries in a private tmux server and a delayed loopback OpenAI
compatible provider. Evidence is retained; temporary configuration is isolated.
"""
import json, os, pathlib, queue, shutil, socket, subprocess, sys, tempfile, threading, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT, WORKER, EVIDENCE = map(os.path.abspath, sys.argv[1:4])
OUT = pathlib.Path(EVIDENCE)
OUT.mkdir(parents=True, exist_ok=True)
FX = pathlib.Path(tempfile.mkdtemp(prefix="issue459-"))
CONFIG, HOME, CWD = FX / "config", FX / "home", FX / "cwd"
for p in (CONFIG, HOME, CWD): p.mkdir()
PROFILES = CONFIG / "profiles"
PROFILES.mkdir()
SOCK = str(FX / "tmux.sock")
requests = queue.Queue()
release_first = threading.Event()
seen = []
seen_lock = threading.Lock()

def retain(raw):
    with seen_lock:
        seen.append(raw)
        with (OUT / "http-requests.jsonl").open("a") as f:
            f.write(json.dumps(raw) + "\n")

def request_body(handler):
    if handler.headers.get("Transfer-Encoding", "").lower() != "chunked":
        return handler.rfile.read(int(handler.headers.get("Content-Length", "0")))
    chunks = []
    while True:
        size = int(handler.rfile.readline().split(b";", 1)[0].strip(), 16)
        if size == 0:
            while handler.rfile.readline().strip():
                pass
            return b"".join(chunks)
        chunk = handler.rfile.read(size)
        if len(chunk) != size:
            raise RuntimeError("truncated chunked request")
        chunks.append(chunk)
        if handler.rfile.readline().strip():
            raise RuntimeError("malformed chunked request")

class Provider(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        raw = {"method": self.command, "target": self.path, "headers": list(self.headers.items()), "body_hex": ""}
        retain(raw)
        data = json.dumps({"data": [{"id": "discovered-model", "object": "model"}]}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
    def do_POST(self):
        body = request_body(self)
        raw = {"method": self.command, "target": self.path, "headers": list(self.headers.items()),
               "body_hex": body.hex(), "body_utf8": body.decode("utf-8", "replace")}
        retain(raw); requests.put(raw)
        if len([x for x in seen if x["method"] == "POST"]) == 1: release_first.wait(20)
        data = json.dumps({"id":"resp-1","object":"chat.completion","created":1,"model":"served-model",
                           "choices":[{"index":0,"message":{"role":"assistant","content":"loopback reply"},"finish_reason":"stop"}],
                           "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}).encode()
        self.send_response(200); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data))); self.end_headers(); self.wfile.write(data)
    def log_message(self, *_): pass

server = ThreadingHTTPServer(("127.0.0.1", 0), Provider)
threading.Thread(target=server.serve_forever, daemon=True).start()
endpoint = "http://127.0.0.1:%d/v1" % server.server_port

def run_ui(op, data, ident):
    request = {"v":1,"id":ident,"op":op,"data":data}
    proc = subprocess.run([WORKER,"ui","--api-version","1"],input=json.dumps(request).encode(),
        stdout=subprocess.PIPE,stderr=subprocess.PIPE,env=ENV,check=True)
    reply = json.loads(proc.stdout)
    if not reply.get("ok"): raise RuntimeError("worker op failed: %s" % reply)
    return reply["data"]

ENV = dict(os.environ, HOME=str(HOME), LLXPRT_CONFIG_HOME=str(CONFIG), TERM="xterm-256color",
           LANG="en_US.UTF-8", LC_CTYPE="en_US.UTF-8", PATH=os.environ["PATH"])

# Seed a real connection and profile through the stock worker's persisted UI API.
conn = run_ui("providers.save", {"name":"seed","implementation":"openai-compatible","api":"chat",
    "endpoint":endpoint,"auth_source":{"kind":"none"}}, "seed-connection")
profile = run_ui("profiles.save", {"base_revision":0,"patch":{"name":"seed-profile",
    "connection":"seed","model":"seed-model"}}, "seed-profile")
# Also retain an ordinary on-disk profile document as an independent selection path.
(PROFILES / "file-profile.json").write_text(json.dumps({"version":1,"provider":"openai","model":"file-model",
    "modelParams":{},"ephemeralSettings":{"base-url":endpoint}}, indent=2)+"\n")

# Verify isolated stores and preserve their initial bytes as evidence.
(OUT / "initial-state.json").write_text(json.dumps({"connection":conn,"profile":profile,
    "profile_files":sorted(p.name for p in PROFILES.iterdir()),"endpoint":endpoint},indent=2)+"\n")

def tmux(*args, check=True):
    p=subprocess.run(["tmux","-u","-S",SOCK,"-f","/dev/null",*args],env=ENV,
        stdout=subprocess.PIPE,stderr=subprocess.PIPE)
    if check and p.returncode: raise RuntimeError(p.stderr.decode())
    return p.stdout.decode("utf-8","replace")

def screen(): return tmux("capture-pane","-p","-t","journey")
def wait(text, present=True, timeout=15):
    end=time.monotonic()+timeout
    stable = 0
    current = ""
    while time.monotonic()<end:
        current = screen()
        if (text in current) == present:
            stable += 1
            if stable == 2: return current
        else:
            stable = 0
        time.sleep(.05)
    raise RuntimeError("screen readiness timeout %r present=%s\\n%s"%(text,present,current))
def wait_panel(title, timeout=15):
    end=time.monotonic()+timeout
    stable = 0
    current = ""
    while time.monotonic()<end:
        current = screen()
        lines = [line.strip() for line in current.splitlines()]
        if title in lines:
            stable += 1
            if stable == 2: return current
        else:
            stable = 0
        time.sleep(.05)
    raise RuntimeError("interactive panel frame timeout %r\\n%s"%(title,current))
def key(*keys):

    for k in keys: tmux("send-keys","-t","journey",k)
def type_text(s): tmux("send-keys","-t","journey","-l",s)
def clear_field(count):
    for _ in range(count): tmux("send-keys","-t","journey","BSpace")
def palette(action, destination):
    key("C-k")
    wait_panel("Find an action")
    clear_field(80)
    type_text(action)
    wait("\n  > " + action)
    key("Enter")
    wait("Find an action", present=False)
    if destination in {"Connection", "Providers", "Profiles", "Rename chat", "Sessions"}:
        wait_panel(destination)
    else:
        wait(destination)
def capture(name):

    (OUT/(name+".txt")).write_text(screen())

# One private server, no ambient tmux config or clipboard.
tmux("start-server", ";", "set","-g","status","off", ";", "set","-g","default-terminal","tmux-256color", ";",
     "new-session","-d","-s","journey","-x","100","-y","30","env","HOME="+str(HOME),
     "LLXPRT_CONFIG_HOME="+str(CONFIG),CHAT,"--profile","seed-profile","--worker",WORKER,"--cwd",str(CWD),"--session","journey-main")
try:
    wait("llxprt"); capture("01-home")
    # Open and submit the new connection form with all fields entered through the TUI.
    palette("New connection", "Connection")
    for value, existing in (("edited-loopback",0),("openai-compatible",17),("chat",4),(endpoint,0),("none",4),("",0)):
        clear_field(existing); type_text(value); key("Tab")
    key("Enter"); wait("Connection", present=False)
    connections=run_ui("providers.list", {}, "connections-after-form")
    assert any(item["id"]=="edited-loopback" for item in connections["items"]), connections
    capture("02-new-connection-saved")
    run_ui("profiles.save", {"base_revision":0,"patch":{"name":"journey-profile",
        "connection":"edited-loopback","model":"discovered-model"}}, "journey-profile")
    # Discover models through the saved connection and verify actual provider GET.
    palette("List models by provider", "Providers"); wait("edited-loopback")
    key("Enter"); wait("discovered-model",timeout=15); capture("03-model-discovery")
    # Saved profile picker and disk profile discovery.
    key("Enter"); wait("discovered-model",timeout=10); key("Escape")
    wait("Providers",present=False); palette("Profiles", "Profiles"); capture("04-profile-picker")
    key("Down"); wait("journey-profile"); key("Enter"); wait("Profiles",present=False); capture("05-profile-selected")
    # Return to seeded saved profile then send, holding first response while a second is queued.
    type_text("first chosen request"); key("Enter")
    capture("05-prompt-submitted")
    first=requests.get(timeout=15); wait("running",timeout=10)
    type_text("queued follow-up"); key("Enter"); wait("queue (1)",timeout=10); capture("05-held-and-queued")
    # Release the first response and verify the queued request reaches the same provider.
    release_first.set(); second=requests.get(timeout=15)
    assert b"queued follow-up" in bytes.fromhex(second["body_hex"]), second
    wait("queue (1)",present=False,timeout=20); capture("06-queue-drained")
    # Rename the persisted session, leave it, and reopen it from the picker.
    palette("Rename chat", "Rename chat"); wait("Rename chat"); clear_field(80); type_text("second chat"); key("Enter"); wait("Rename chat",present=False)
    prefs=json.loads((HOME/".llxprt-chat"/"prefs.json").read_text())
    assert prefs["data"]["labels"]["journey-main"] == "second chat", prefs
    (OUT/"rename-verified.json").write_text(json.dumps(prefs,indent=2)+"\n")
    capture("07-renamed")
    palette("New chat", "llxprt"); palette("Sessions", "Sessions"); wait("Sessions"); key("Enter"); wait("Switch to journey-main"); key("Enter"); wait("journey-main"); key("Escape"); wait("Sessions",present=False); key("Escape"); wait("loopback reply",timeout=20); capture("08-reopened")
    type_text("reopened profile request"); key("Enter")
    third=requests.get(timeout=15)
    assert b"reopened profile request" in bytes.fromhex(third["body_hex"]), third
    wait("you · turn 3",timeout=20); capture("09-profile-request-completed")
    # Ensure the switched profile reached the provider and retain exact request bytes.
    (OUT/"http-requests.json").write_text(json.dumps(seen,indent=2)+"\n")
    saved=json.loads((CONFIG/"connections.json").read_text())
    (OUT/"connections-final.json").write_text(json.dumps(saved,indent=2)+"\n")
    assert any(x["method"]=="GET" and x["target"].endswith("/models") for x in seen), seen
    posts=[x for x in seen if x["method"]=="POST"]
    assert posts and b"first chosen request" in bytes.fromhex(posts[0]["body_hex"]), posts
    assert json.loads(posts[0]["body_utf8"])["model"] == "discovered-model", posts[0]
    assert b"queued follow-up" in bytes.fromhex(posts[1]["body_hex"]), posts
    assert b"reopened profile request" in bytes.fromhex(posts[2]["body_hex"]), posts
    print(json.dumps({"evidence":str(OUT),"http_requests":len(seen),"posts":len(posts),
                      "profile_files":sorted(p.name for p in PROFILES.iterdir())},indent=2))
finally:
    tmux("kill-server",check=False)
    server.shutdown()
    # Retain the isolated state when requested, for forensic repeatability.
    (OUT/"fixture-path.txt").write_text(str(FX)+"\n")
