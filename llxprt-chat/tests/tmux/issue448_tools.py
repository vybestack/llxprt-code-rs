#!/usr/bin/env python3
"""Exercise tool permissions on real queued chat turns with a loopback provider.

Usage: issue448_tools.py CHAT WORKER EVIDENCE_ROOT
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


class Provider(BaseHTTPRequestHandler):
    def body(self):
        if 'Content-Length' in self.headers:
            return self.rfile.read(int(self.headers['Content-Length']))
        assert self.headers.get('Transfer-Encoding', '').lower() == 'chunked'
        chunks = []
        while True:
            size = int(self.rfile.readline().split(b';', 1)[0].strip(), 16)
            chunks.append(self.rfile.read(size))
            assert self.rfile.read(2) == b'\r\n'
            if not size:
                return b''.join(chunks)

    def do_POST(self):
        request = json.loads(self.body())
        names = sorted(tool['function']['name'] for tool in request.get('tools', []))
        self.server.calls.append(names)
        messages = request['messages']
        self.server.instructions.append([m['content'] for m in messages if m['role'] == 'system'])
        self.server.turns.append([m['content'] for m in messages if m['role'] == 'user'])

        index = len(self.server.calls)
        if index in (1, 5):
            assert self.server.release.wait(30), 'test did not release the queued turn'
        tool_call = None
        content = 'REPLY-%d' % index
        if index in (3, 5):
            name, args = (('read_file', {'path': 'tool-check.txt'}) if index == 3 else
                          ('run_shell_command', {'command': 'printf shell-verified'}))
            assert name in names, names
            tool_call = {'id': 'fixture-%d' % index, 'type': 'function', 'function': {
                'name': name, 'arguments': json.dumps(args)}}
        elif index in (4, 6):
            result = request['messages'][-1]
            assert result['role'] == 'tool', result['role']
            name, expected, content = (
                ('read_file', self.server.fixture_text, 'READ-VERIFIED') if index == 4 else
                ('run_shell_command', 'shell-verified', 'SHELL-VERIFIED'))
            assert expected in result['content'], result['content']
            self.server.results[name] = expected
        message = {'role': 'assistant', 'content': None if tool_call else content}
        if tool_call:
            message['tool_calls'] = [tool_call]
        data = json.dumps({'id': 'fixture', 'object': 'chat.completion', 'created': 1,
                           'model': 'local', 'choices': [{'index': 0, 'message': message,
                           'finish_reason': 'tool_calls' if tool_call else 'stop'}], 'usage': {'prompt_tokens': 1,
                           'completion_tokens': 1, 'total_tokens': 2}}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *_):
        pass


class Terminal:
    def __init__(self, root, out):
        self.out = out
        self.env = dict(HOME=str(root), PATH=os.environ['PATH'], TERM='xterm-256color',
                        LANG='C.UTF-8', LLXPRT_CONFIG_HOME=str(root / 'config'),
                        LLXPRT_CHAT_HOME=str(root / 'prefs'), TMUX_TMPDIR='/tmp')
        self.socket = 'tools448-%d' % os.getpid()

    def tmux(self, *args, check=True):
        return subprocess.run(['tmux', '-L', self.socket, '-f', '/dev/null', *args],
                              env=self.env, check=check, capture_output=True,
                              text=True, timeout=8).stdout

    def wait(self, text, capture=None, present=True):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            screen = self.tmux('capture-pane', '-p', '-t', 'tools')
            if (text in screen) == present:
                if capture:
                    (self.out / (capture + '.txt')).write_text(screen)
                return
            time.sleep(.05)
        raise RuntimeError('waiting for %s:\n%s' % (text, screen))

    def keys(self, *keys):
        self.tmux('send-keys', '-t', 'tools', *keys)

    def tools(self, current):
        self.keys('C-k')
        self.wait('Find an action')
        self.keys('Tools', 'Enter')
        self.wait(current + ' (current)', 'picker-' + current)

    def launch(self, chat, worker, cwd, name, *args):
        self.tmux('start-server', ';', 'set', '-g', 'status', 'off', ';',
                  'set', '-s', 'escape-time', '10', ';', 'new-session', '-d',
                  '-s', 'tools', '-x', '120', '-y', '40', 'env',
                  *[k + '=' + v for k, v in self.env.items()], chat,
                  '--worker', worker, '--profile', 'fixture', '--session', name,
                  '--cwd', str(cwd), *args)
        self.wait('llxprt')

    def quit(self):
        self.wait('Ctrl+C quit')
        self.keys('C-c')
        deadline = time.monotonic() + 5
        while self.tmux('list-sessions', check=False):
            if time.monotonic() > deadline:
                screen = self.tmux('capture-pane', '-p', '-t', 'tools')
                raise RuntimeError('chat did not quit:\n' + screen)
            time.sleep(.05)


def journey(t, server, chat, worker, cwd):
    t.launch(chat, worker, cwd, 'default-off')
    t.keys('first', 'Enter')
    t.wait('running')
    t.keys('second', 'Enter')
    t.wait('queue (1)')
    t.tools('Off')
    t.keys('native', 'Enter')
    t.wait('next tools native', 'queued-off')
    server.release.set()
    t.wait('REPLY-2')
    t.wait('Ctrl+C quit')
    t.keys('read the synthetic tool-check fixture', 'Enter')
    t.wait('READ-VERIFIED', 'read-tool-result')
    t.wait('Ctrl+C quit')
    t.tools('Native')
    t.keys('yolo', 'Enter')
    t.wait('Enable YOLO', 'consent')
    t.keys('Down', 'Enter')
    t.wait('tools YOLO (shell)')
    server.release.clear()
    t.keys('run the harmless shell fixture', 'Enter')
    t.wait('running')
    t.keys('fifth', 'Enter')
    t.wait('queue (1)')
    t.tools('YOLO')
    t.keys('Up', 'Up', 'Enter')
    t.wait('next tools off', 'queued-revoked')
    server.release.set()
    t.wait('SHELL-VERIFIED', 'shell-tool-result')
    t.wait('REPLY-7')
    t.quit()
    t.launch(chat, worker, cwd, 'explicit', '--yolo')
    t.wait('tools YOLO (shell)', 'flag')
    t.keys('sixth', 'Enter')
    t.wait('REPLY-8')
    t.quit()
    t.launch(chat, worker, cwd, 'explicit')
    t.tools('Off')
    t.keys('Escape')
    t.wait('Off (current)', present=False)
    t.keys('seventh', 'Enter')
    t.wait('REPLY-9')
    t.quit()


def main():
    chat, worker, evidence = map(Path, sys.argv[1:])
    evidence.mkdir(parents=True, exist_ok=True)
    out = Path(tempfile.mkdtemp(prefix='tools-', dir=evidence))
    print(out, flush=True)
    with tempfile.TemporaryDirectory() as tmp, ThreadingHTTPServer(('127.0.0.1', 0), Provider) as server:
        root = Path(tmp).resolve()
        cwd = root / 'workspace'
        cwd.mkdir()
        profiles = root / 'config' / 'profiles'
        profiles.mkdir(parents=True)
        url = 'http://127.0.0.1:%d/v1' % server.server_port
        (profiles / 'fixture.json').write_text(json.dumps({'version': 1, 'model': 'local',
            'provider': 'openai', 'modelParams': {}, 'ephemeralSettings': {'base-url': url}}))
        server.calls = []
        server.instructions = []
        server.turns = []
        server.results = {}
        server.release = threading.Event()
        server.fixture_text = 'synthetic-tool-check-' + uuid.uuid4().hex
        (cwd / 'tool-check.txt').write_text(server.fixture_text)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        t = Terminal(root, out)
        try:
            journey(t, server, chat.resolve(), worker.resolve(), cwd)
        finally:
            server.release.set()
            t.tmux('kill-server', check=False)
            server.shutdown()
            (out / 'declarations.json').write_text(json.dumps(server.calls, indent=2))
            (out / 'instructions.json').write_text(json.dumps(server.instructions, indent=2))
            (out / 'tool-results.json').write_text(json.dumps(server.results, indent=2))
        native = sorted(['list_directory', 'read_file', 'replace', 'search_file_content', 'write_file'])
        full = sorted(native + ['run_shell_command'])
        assert server.calls == [[], [], native, native, full, full, [], full, []], server.calls
        assert all(len(row) == 1 for row in server.instructions)
        prompts = [row[0] for row in server.instructions]
        off, files, shell = prompts[0], prompts[2], prompts[7]
        assert 'Tools are disabled' in off and 'at most 0 tool calls' in off
        assert 'Shell execution is disabled' in files, 'Native inherited the wrong system prompt'
        assert 'You may run shells' in shell
        for enabled in (files, shell):
            assert 'Tools are disabled' not in enabled and 'at most 0 tool calls' not in enabled
        assert prompts == [off, off, files, files, shell, shell, off, shell, off], (
            'resumed instructions differ from fresh turns; see instructions.json')
        prior = ['first', 'second', 'read the synthetic tool-check fixture']
        assert server.turns[2:4] == [prior, prior]
        shell_turn = prior + ['run the harmless shell fixture']
        assert server.turns[4:6] == [shell_turn, shell_turn]
        # The queued prompt follows the shell turn but cannot regain tools.
        assert server.turns[6] == shell_turn + ['fifth']
        assert server.turns[7] == ['sixth']
        assert server.turns[8] == ['sixth', 'seventh']

        assert server.results == {'read_file': server.fixture_text,
                                  'run_shell_command': 'shell-verified'}, server.results
        print('PASS: default, frozen queue, native, YOLO, revoked queue, --yolo, restart')


if __name__ == '__main__':
    main()
