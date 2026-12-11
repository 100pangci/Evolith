# SPDX-License-Identifier: MPL-2.0
"""Exercise the actual terminal renderer, input loop, runtime and control plane."""
from contextlib import contextmanager
import http.server
import json
import os
from pathlib import Path
import select
import signal
import sqlite3
import struct
import subprocess
import tempfile
import threading
import time
import unittest

from test_end_to_end import BIN, server

if os.name != "nt":
    import fcntl
    import pty
    import termios


class PosixTerminal:
    def __init__(self, flags, env, cwd):
        self.master, slave = pty.openpty()
        self.frame_size = (36, 124)
        self.resize(*self.frame_size)
        self.output = bytearray()
        try:
            self.child = subprocess.Popen([BIN, *flags], stdin=slave, stdout=slave, stderr=slave,
                                          cwd=cwd, env={**env, "TERM": "xterm-256color"})
        finally:
            os.close(slave)

    def resize(self, height, width):
        fcntl.ioctl(self.master, termios.TIOCSWINSZ, struct.pack("HHHH", height, width, 0, 0))
        if hasattr(self, "child") and self.child.poll() is None:
            self.child.send_signal(signal.SIGWINCH)

    def read(self, timeout=0.1):
        if select.select([self.master], [], [], timeout)[0]:
            try:
                self.output.extend(os.read(self.master, 65536))
            except OSError:
                pass

    def send(self, value):
        os.write(self.master, value.encode() if isinstance(value, str) else value)

    def wait(self, predicate, timeout=12):
        start = time.monotonic()
        while time.monotonic() - start < timeout:
            self.read()
            if predicate():
                return
            if self.child.poll() is not None:
                break
        raise AssertionError(f"condition not met; exit={self.child.poll()}\n{self.output[-3500:]!r}")

    def close(self):
        if self.child.poll() is None:
            self.send(b"\x11")  # Ctrl+Q.
            try:
                self.child.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.child.kill()
                self.child.wait()
        self.read(0)
        os.close(self.master)


if os.name == "nt":
    from conpty import ConPTY as Terminal
else:
    Terminal = PosixTerminal


class AgentHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append(request)
        call = {"index": 0, "id": "edit-1", "function": {"name": "edit",
                "arguments": json.dumps({"path": "demo.txt", "old": "old\n", "new": "new\n"})}}
        is_edit = request["messages"][-1]["role"] == "user" and "Edit" in request["messages"][-1]["content"]
        if is_edit:
            deltas, finish = [{"tool_calls": [call]}], "tool_calls"
        else:
            deltas = [{"content": "Verified "}, {"content": "中文\x1b]52;c;forbidden\x07 /unlock"}]
            finish = "stop"
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta in deltas:
            self.event({"choices": [{"index": 0, "delta": delta}]})
            time.sleep(0.10)
        self.event({"choices":[{"index":0,"delta":{},"finish_reason":finish}],
                    "usage":{"prompt_tokens":33,"completion_tokens":9}})
        self.wfile.write(b"data: [DONE]\n\n")
        self.wfile.flush()

    def event(self, data):
        self.wfile.write(("data: " + json.dumps(data) + "\n\n").encode())
        self.wfile.flush()


@contextmanager
def agent_server():
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), AgentHandler) as listener:
        listener.requests = []
        thread = threading.Thread(target=listener.serve_forever)
        thread.start()
        try:
            yield listener, f"http://127.0.0.1:{listener.server_port}/v1"
        finally:
            listener.shutdown()
            thread.join()


class Interactive(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.work = self.root / "project"
        self.work.mkdir()
        self.state = self.root / "state"
        self.model = self.root / "model.json"
        self.env = {**os.environ, "EVOLITH_STATE_DIR": str(self.state)}

    def model_at(self, endpoint):
        self.model.write_text(json.dumps({"id": "fixture", "provider": "loopback-test", "base_url": endpoint,
                                          "context_limit": 4096}))

    def versions(self):
        return json.loads(next(self.state.glob("models/*/versions.json")).read_text(encoding="utf-8"))

    def sessions(self):
        found = list(self.state.glob("sessions/*.json"))
        return json.loads(found[0].read_text(encoding="utf-8")) if found else {}

    def test_interactive_default_and_nonterminal_help(self):
        result = subprocess.run([BIN], capture_output=True, env=self.env, cwd=self.work, timeout=10)
        self.assertIn(b"Usage:", result.stdout)
        self.assertNotIn(b"\x1b[?1049h", result.stdout)
        terminal = Terminal([], self.env, self.work)
        self.addCleanup(terminal.close)
        terminal.wait(lambda: b"Start a coding session" in terminal.output)
        terminal.resize(17, 61)
        terminal.wait(lambda: b"\x1b[17;1H" in terminal.output) if os.name != "nt" else terminal.read(0.5)
        terminal.send(b"\x10")
        terminal.wait(lambda: b"Command palette" in terminal.output)

    def test_approval_session_pin_stream_and_input_boundary(self):
        with agent_server() as (listener, endpoint):
            self.model_at(endpoint)
            path = self.work / "demo.txt"
            path.write_bytes(b"old\n")
            terminal = Terminal(["tui", "--model", str(self.model), "--workdir", str(self.work),
                                 "--deterministic-test"], self.env, self.work)
            self.addCleanup(terminal.close)
            terminal.wait(lambda: b"Start a coding session" in terminal.output)
            terminal.send("/lock\r")
            terminal.wait(lambda: self.versions()["locked"])
            initial = self.versions()["active"]
            terminal.send("Edit demo.txt\r")
            terminal.wait(lambda: b"Tool approval" in terminal.output)
            terminal.send("\x1b[200~y\x1b[201~")
            for _ in range(3):
                terminal.read()
            self.assertEqual(path.read_text(encoding="utf-8"), "old\n")
            terminal.send(b"\x19" if os.name == "nt" else b"y")
            terminal.wait(lambda: len(self.sessions().get("turns", [])) == 1)
            self.assertEqual(path.read_text(encoding="utf-8"), "new\n")
            self.assertNotIn(b"\x1b]52;", terminal.output)
            self.assertTrue(self.versions()["locked"])
            self.assertEqual(self.sessions()["checkpoint"], initial)
            terminal.send("/checkpoint Another version\r")
            terminal.wait(lambda: len(self.versions()["history"]) == 2)
            self.assertNotEqual(self.versions()["active"], initial)
            terminal.send("Summarize\r")
            terminal.wait(lambda: len(self.sessions()["turns"]) == 2)
            self.assertEqual(self.sessions()["checkpoint"], initial)
            self.assertTrue(any(message.get("content") == "Edit demo.txt" for message in listener.requests[-1]["messages"]))
            reference = self.root / "reference.jsonl"
            headless = subprocess.run([BIN, "run", "--model", str(self.model), "--task", "Compare request",
                                       "--workdir", str(self.work), "--trace", str(reference),
                                       "--deterministic-test"], env=self.env, capture_output=True, timeout=10)
            self.assertEqual(headless.returncode, 0, headless.stderr)
            self.assertEqual(listener.requests[0]["tools"], listener.requests[-1]["tools"])
            self.assertEqual(listener.requests[0]["messages"][0], listener.requests[-1]["messages"][0])

    def test_interrupt_and_reattach_to_saved_terminal_session(self):
        with agent_server() as (_, endpoint):
            self.model_at(endpoint)
            (self.work / "demo.txt").write_bytes(b"old\n")
            terminal = Terminal(["tui", "--model", str(self.model), "--deterministic-test"], self.env, self.work)
            try:
                terminal.wait(lambda: b"Start a coding session" in terminal.output)
                terminal.send("Edit demo.txt\r")
                terminal.wait(lambda: b"Tool approval" in terminal.output)
                terminal.send(b"\x03")
                terminal.wait(lambda: bool(self.sessions().get("turns")))
                saved = self.sessions()
                self.assertEqual(saved["turns"][0]["status"], "cancelled")
                self.assertEqual((self.work / "demo.txt").read_text(encoding="utf-8"), "old\n")
                terminal.send(b"\x11") if os.name == "nt" else terminal.child.send_signal(signal.SIGTERM)
                terminal.wait(lambda: b"\x1b[?1049l" in terminal.output) if os.name != "nt" else terminal.wait(lambda: terminal.poll() is not None)
            finally:
                terminal.close()
            reopened = Terminal(["tui", "--session", saved["id"], "--deterministic-test"], self.env, self.work)
            try:
                reopened.wait(lambda: b"cancelled" in reopened.output)
                reopened.send("Summarize\r")
                reopened.wait(lambda: len(self.sessions().get("turns", [])) == 2)
                self.assertEqual(self.sessions()["checkpoint"], saved["checkpoint"])
            finally:
                reopened.close()

    def test_training_pause_stops_admission_and_resume_finishes(self):
        with server() as endpoint:
            self.model_at(endpoint)
            experiment = self.root / "experiment"
            experiment.mkdir()
            control = experiment / "control.json"

            def write_mode(mode):
                staged = experiment / "control.partial"
                staged.write_text(json.dumps({"desired": mode}))
                staged.replace(control)

            write_mode("pause")
            choices = self.root / "search.json"
            choices.write_text(json.dumps({"temperature": [0.0, 0.3]}))
            flags = [BIN, "train", "--model", str(self.model), "--state", str(experiment),
                     "--interactive-control", "--deterministic-test", "--optimizer", "random", "--candidates", "2",
                     "--search-space", str(choices), "--candidate-policy", "quality",
                     "--tokens-per-run", "16000", "--seconds-per-run", "5", "--budget-tokens", "500000"]
            with subprocess.Popen(flags, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=self.env) as process:
                try:
                    deadline = time.monotonic() + 15
                    while not (experiment / "progress.json").exists() and time.monotonic() < deadline:
                        self.assertIsNone(process.poll())
                        time.sleep(.05)
                    self.assertTrue((experiment / "progress.json").exists())
                    time.sleep(.3)
                    with sqlite3.connect(experiment / "experiment.sqlite3") as db:
                        self.assertEqual(db.execute("SELECT COUNT(*) FROM trial").fetchone()[0], 0)
                    write_mode("run")
                    output, err = process.communicate(timeout=70)
                    self.assertEqual(process.returncode, 0, err)
                    self.assertEqual(json.loads(output)["mode"], "deterministic_test")
                finally:
                    if process.poll() is None:
                        process.terminate()


if __name__ == "__main__":
    unittest.main()
