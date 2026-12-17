#!/usr/bin/env python3
"""Exercise the shipped binaries, using only fixture state and loopback HTTP."""
import contextlib
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
BIN = Path(os.environ.get("MANAROUTER_TEST_BIN_DIR", ROOT / "target/debug")).resolve()
SECRET = "fixture-upstream-credential"
COMPLETION = {"id": "fixture", "choices": [{"index": 0, "message": {"role": "assistant", "content": "local reply"}}]}


class Upstream(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append((self.path, body["model"], self.headers.get("Authorization")))
        if body["model"] == "unavailable":
            status, kind, output = 503, "application/json", b'{"error":{"message":"try another route"}}'
        elif body.get("stream"):
            status, kind, output = 200, "text/event-stream", b'data: {"choices":[{"delta":{"content":"local reply"}}]}\n\ndata: [DONE]\n\n'
        else:
            status, kind, output = 200, "application/json", json.dumps(COMPLETION).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        self.end_headers()
        self.wfile.write(output)


def reserve_service_ports():
    with contextlib.ExitStack() as stack:
        listeners = [stack.enter_context(socket.socket()) for _ in range(2)]
        for listener in listeners:
            listener.bind(("127.0.0.1", 0))
        return [listener.getsockname()[1] for listener in listeners]


class GatewayTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="manarouter-test-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        config = self.root / "config"
        state = self.root / "state"
        config.mkdir()
        state.mkdir()
        self.config_path = config / "config.json"
        self.env = {
            "PATH": os.defpath, "HOME": str(self.root),
            "MANAROUTER_CONFIG_DIR": str(config), "MANAROUTER_STATE_DIR": str(state),
            "XDG_CONFIG_HOME": str(self.root / ".config"),
            "XDG_STATE_HOME": str(self.root / ".local/state"),
            "MANAROUTER_SKIP_VERSION_LOOKUP": "1",
            "RUST_LOG": "warn",
        }
        upstream = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
        upstream.calls = []
        self.calls = upstream.calls
        self.addCleanup(upstream.server_close)
        worker = threading.Thread(target=upstream.serve_forever, daemon=True)
        worker.start()
        self.addCleanup(worker.join, 5)
        self.addCleanup(upstream.shutdown)
        self.relay_port, self.panel_port = reserve_service_ports()
        providers = []
        for provider, model in [("primary", "unavailable"), ("backup", "healthy")]:
            providers.append({
                "id": provider, "dialect": "open-ai",
                "base_url": f"http://127.0.0.1:{upstream.server_port}",
                "auth": {"type": "bearer"}, "models": [{"id": model}],
                "capabilities": ["chat", "models"],
            })
        initial = {
            "relay": {"host": "127.0.0.1", "port": self.relay_port, "reuse_port": False},
            "control": {"host": "127.0.0.1", "port": self.panel_port},
            "quota": {"enabled": False},
            "providers": providers,
            "combos": [{
                "id": "work", "name": "work",
                "steps": [{"provider": "primary", "model": "unavailable"}, {"provider": "backup", "model": "healthy"}],
            }],
        }
        self.config_path.write_text(json.dumps(initial))
        for provider in providers:
            self.cli("account", "add", provider["id"], "--label", "Fixture operator", "--secret-stdin", stdin=SECRET + "\n")
        self.key = self.cli("key", "create", "--label", "Fixture key", "--allow-combos", "work", "--print").strip()
        self.config = json.loads(self.config_path.read_text())
        self.panel = self.launch("conductor", self.panel_port, "/api/health")

    def cli(self, *args, stdin=None):
        completed = subprocess.run(
            [BIN / "mr", *args], input=stdin, env=self.env, cwd=ROOT, timeout=30,
            text=True, capture_output=True,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        return completed.stdout

    def launch(self, name, port, path):
        log = (self.root / (name + ".log")).open("wb")
        self.addCleanup(log.close)
        proc = subprocess.Popen([BIN / ("manarouter-" + name)], cwd=ROOT, env=self.env,
                                stdout=log, stderr=subprocess.STDOUT)
        self.addCleanup(self.stop, proc)
        try:
            self.wait(port, path, process=proc)
        except AssertionError as error:
            log_path = Path(log.name)
            raise AssertionError(f"{error}\n{log_path.read_text(errors='replace')}") from error
        return proc

    @staticmethod
    def stop(process):
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=5)

    def call(self, port, path, data=None, method=None, key=None):
        headers = {"Content-Type": "application/json"}
        if key is not None:
            headers["Authorization"] = "Bearer " + key
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
        try:
            body = json.dumps(data) if data is not None and not isinstance(data, bytes) else data
            conn.request(method or ("GET" if data is None else "POST"), path, body, headers)
            with conn.getresponse() as response:
                body = response.read()
                result = json.loads(body) if response.getheader("Content-Type", "").split(";")[0] == "application/json" else body
                return response.status, result
        finally:
            conn.close()

    def wait(self, port, path, status=200, *, process=None, key=None):
        until = time.monotonic() + 30
        observed = "no reply"
        while time.monotonic() < until:
            if process is not None and process.poll() is not None:
                self.fail(f"process exited with {process.returncode} while waiting for {path}")
            try:
                code, observed = self.call(port, path, key=key)
                if code == status:
                    return observed
            except OSError as error:
                observed = str(error)
            time.sleep(0.05)
        self.fail(f"{path} never returned {status}: {observed}")

    def chat(self, model="work", *, key=None, stream=False):
        return self.call(self.relay_port, "/v1/chat/completions", {
            "model": model, "messages": [{"role": "user", "content": "fixture prompt"}], "stream": stream,
        }, key=key)

    def test_admission_fallback_and_streaming(self):
        self.launch("relay", self.relay_port, "/healthz")
        for model, key, expected in [
            ("work", None, 401), ("work", "unknown", 401), ("backup/healthy", self.key, 403),
        ]:
            with self.subTest(model=model, status=expected):
                self.assertEqual(self.chat(model, key=key)[0], expected)
        self.assertEqual(self.calls, [])
        status, reply = self.chat(key=self.key)
        self.assertEqual((status, reply["choices"][0]["message"]["content"]), (200, "local reply"))
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy"])
        self.assertTrue(all(auth == "Bearer " + SECRET for _, _, auth in self.calls))
        status, stream = self.chat(key=self.key, stream=True)
        self.assertEqual(status, 200)
        frames = [line for line in stream.splitlines() if line.startswith(b"data: ")]
        self.assertIn(b"local reply", frames[0])
        self.assertEqual(frames[-1], b"data: [DONE]")

    @unittest.skipUnless(os.environ.get("MANAROUTER_TEST_BROWSER"), "set MANAROUTER_TEST_BROWSER=1 to run Chromium")
    def test_browser_workflows(self):
        self.launch("relay", self.relay_port, "/healthz")
        subprocess.run(["node", ROOT / "panel/test/browser.e2e.mjs",
                        f"http://127.0.0.1:{self.panel_port}", f"http://127.0.0.1:{self.relay_port}"],
                       cwd=ROOT, timeout=60, check=True)

    def test_services_recover_independently(self):
        relay = self.launch("relay", self.relay_port, "/healthz")
        self.stop(self.panel)
        self.assertEqual(self.chat(key=self.key)[0], 200)

        self.panel = self.launch("conductor", self.panel_port, "/api/health")
        self.stop(relay)
        broken = json.loads(json.dumps(self.config))
        broken["relay"]["tls"] = {"cert": str(self.root / "missing.cert"), "key": str(self.root / "missing.key")}
        self.config_path.write_text(json.dumps(broken))
        relay = self.launch("relay", self.relay_port, "/healthz")
        self.wait(self.relay_port, "/v1/models", 503, process=relay)
        self.assertEqual(self.call(self.panel_port, "/api/health")[0], 200)
        self.assertEqual(self.call(self.panel_port, "/api/config", self.config, "PUT")[0], 200)
        self.wait(self.relay_port, "/v1/models", process=relay, key=self.key)
        self.assertEqual(self.chat(key=self.key)[0], 200)

    def test_local_files_survive_relay_restart_and_can_be_deleted(self):
        relay = self.launch("relay", self.relay_port, "/healthz")
        upload = "/v1/files?filename=fixture.jsonl&purpose=batch"
        data = b'{"custom_id":"fixture"}\n'
        self.assertEqual(self.call(self.relay_port, upload, data)[0], 401)
        status, created = self.call(self.relay_port, upload, data, key=self.key)
        self.assertEqual(status, 200, created)
        file_path = "/v1/files/" + created["id"]
        self.stop(relay)
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.call(self.relay_port, file_path + "/content", key=self.key), (200, data))
        self.assertEqual(self.call(self.relay_port, file_path, method="DELETE", key=self.key)[0], 200)
        self.assertEqual(self.call(self.relay_port, file_path + "/content", key=self.key)[0], 404)
        self.assertEqual(self.calls, [])


if __name__ == "__main__":
    unittest.main(verbosity=2)
