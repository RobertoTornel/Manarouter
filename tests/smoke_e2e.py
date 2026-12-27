#!/usr/bin/env python3
"""Exercise the shipped binaries, using only fixture state and loopback HTTP."""
import contextlib
from collections import deque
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

    def do_CONNECT(self):
        self.server.tunnels.append(self.path)
        self.send_error(502, "Fixture proxy refused the tunnel")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.calls.append((self.path, body["model"], self.headers.get("Authorization")))
        prompt = body["messages"][0]["content"]
        self.server.prompts.append(prompt)
        if self.server.hold is not None:
            target, started, release = self.server.hold
            if prompt == target:
                self.server.hold = None
                started.set()
                if not release.wait(25):
                    self.send_error(504, "Fixture release timed out")
                    return
        pending = self.server.replies.get(body["model"])
        headers = {}
        if pending:
            status, response, headers = pending.popleft()
            kind, output = "application/json", json.dumps(response).encode()
        elif body["model"] == "unavailable":
            status, kind, output = 503, "application/json", b'{"error":{"message":"try another route"}}'
        elif body.get("stream"):
            status, kind, output = 200, "text/event-stream", b'data: {"choices":[{"delta":{"content":"local reply"}}]}\n\ndata: [DONE]\n\n'
        else:
            status, kind, output = 200, "application/json", json.dumps(COMPLETION).encode()
        self.send_response(status)
        self.send_header("Content-Type", kind)
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        try:
            self.wfile.write(output)
        except (BrokenPipeError, ConnectionResetError):
            pass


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
        upstream.tunnels = []
        upstream.replies = {}
        upstream.prompts = []
        upstream.hold = None
        self.upstream = upstream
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

    def call(self, port, path, data=None, method=None, key=None, timeout=5, content_type="application/json", session=None):
        headers = {"Content-Type": content_type}
        if session is not None:
            headers["x-manarouter-session"] = session
        if key is not None:
            headers["Authorization"] = "Bearer " + key
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=timeout)
        try:
            body = json.dumps(data) if data is not None and not isinstance(data, bytes) else data
            conn.request(method or ("GET" if data is None else "POST"), path, body, headers)
            with conn.getresponse() as response:
                body = response.read()
                result = json.loads(body) if response.getheader("Content-Type", "").split(";")[0] == "application/json" else body
                return response.status, result
        finally:
            conn.close()

    def wait(self, port, path, status=200, *, process=None, key=None, ready=None):
        until = time.monotonic() + 30
        observed = "no reply"
        while time.monotonic() < until:
            if process is not None and process.poll() is not None:
                self.fail(f"process exited with {process.returncode} while waiting for {path}")
            try:
                code, observed = self.call(port, path, key=key)
                if code == status and (ready is None or ready(observed)):
                    return observed
            except OSError as error:
                observed = str(error)
            time.sleep(0.05)
        self.fail(f"{path} never returned {status}: {observed}")

    def chat(self, model="work", *, key=None, stream=False, timeout=5, session=None):
        return self.call(self.relay_port, "/v1/chat/completions", {
            "model": model, "messages": [{"role": "user", "content": "fixture prompt"}], "stream": stream,
        }, key=key, timeout=timeout, session=session)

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

    def test_spent_plan_advances_to_the_backup_without_retrying_the_account(self):
        primary = self.config["providers"][0]
        primary["models"].append({"id": "lite"})
        self.config["combos"].append({
            "id": "lite-route", "name": "lite-route", "steps": [
                {"provider": "primary", "model": "lite"},
                {"provider": "backup", "model": "healthy"},
            ],
        })
        self.config_path.write_text(json.dumps(self.config))
        lite_key = self.cli("key", "create", "--label", "Fixture lite key", "--allow-combos", "lite-route", "--print").strip()
        self.upstream.replies["unavailable"] = deque([
            (429, {
                "type": "pro_tier_token_limit",
                "message": "You've used this month's Pro model allowance on the free plan. Upgrade for more Pro requests.",
            }, {"Retry-After": "1"}),
            (200, {"choices": [{"message": {"content": "unexpected retry"}}]}, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        status, reply = self.chat(key=self.key)
        self.assertEqual(status, 200, reply)
        self.assertEqual(reply["choices"][0]["message"]["content"], "local reply")
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy"])
        self.assertEqual(self.chat("lite-route", key=lite_key)[0], 200)
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy", "lite"])

    def test_unrelated_throttle_does_not_retry_spent_route(self):
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][:1]
        self.config["rateLimitRetry"] = {"enabled": False}
        self.config_path.write_text(json.dumps(self.config))
        key = self.cli("key", "create", "--label", "Fixture direct key", "--print").strip()
        spent = (402, {"error": {
            "code": "credits_exhausted",
            "message": "Your API key has been disabled due to insufficient credits.",
        }}, {})
        self.upstream.replies["unavailable"] = deque([spent, spent])
        self.upstream.replies["healthy"] = deque([
            (429, {"error": {"message": "Too many requests"}}, {"Retry-After": "60"}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.chat(key=self.key)[0], 402)
        self.assertEqual(self.chat("backup/healthy", key=key)[0], 429)
        status, reply = self.chat(key=self.key)
        self.assertEqual(status, 429)
        self.assertIn("1 account quota-exhausted", reply["error"]["message"])
        self.assertNotIn("rate-limited", reply["error"]["message"])
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy"])

    def test_disabled_credit_key_falls_through_to_healthy_backup(self):
        self.upstream.replies["unavailable"] = deque([
            (402, {"error": {
                "code": "credits_exhausted",
                "message": "Your API key has been disabled due to insufficient credits.",
            }}, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        status, reply = self.chat(key=self.key)
        self.assertEqual(status, 200, reply)
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy"])

    def test_desktop_client_refusal_skips_sibling_credentials(self):
        self.cli("account", "add", "primary", "--label", "Fixture sibling",
                 "--secret-stdin", stdin="fixture-sibling-credential\n")
        self.upstream.replies["unavailable"] = deque([
            (403, {
                "type": "error",
                "error": {"type": "api_error", "message": "Open the latest Freecode Desktop app and sign in to continue."},
                "code": "desktop_client_required",
            }, {}),
            (200, COMPLETION, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.chat(key=self.key)[0], 200)
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "healthy"])

    def test_desktop_client_refusal_preserves_direct_error_and_account(self):
        key = self.cli("key", "create", "--label", "Fixture direct key", "--print").strip()
        refusal = {"error": {"code": "desktop_client_required", "message": "Use Desktop."}}
        self.upstream.replies["unavailable"] = deque([(403, refusal, {}), (200, COMPLETION, {})])
        self.launch("relay", self.relay_port, "/healthz")
        model = "primary/unavailable"

        self.assertEqual(self.chat(model, key=key), (403, refusal))
        status, reply = self.chat(model, key=key)
        self.assertEqual(status, 200, reply)
        self.assertEqual([called for _, called, _ in self.calls], ["unavailable", "unavailable"])

    def test_transient_throttle_retries_the_only_step(self):
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][:1]
        self.config_path.write_text(json.dumps(self.config))
        self.upstream.replies["unavailable"] = deque([
            (429, {"error": {"message": "Temporarily rate limited"}}, {"Retry-After": "1"}),
            (200, COMPLETION, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        status, reply = self.chat(key=self.key)
        self.assertEqual(status, 200, reply)
        self.assertEqual(reply["choices"][0]["message"]["content"], "local reply")
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable", "unavailable"])

    def test_stated_holdoff_longer_than_fifteen_seconds_is_waited_out_and_served(self):
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][:1]
        self.config_path.write_text(json.dumps(self.config))
        self.upstream.replies["unavailable"] = deque([
            (429, {"error": {"message": "Rate limit exceeded", "type": "rate_limited"}}, {"Retry-After": "16"}),
            (429, {"error": {"message": "Rate limit exceeded", "type": "rate_limited"}}, {"Retry-After": "1"}),
            (200, COMPLETION, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        started = time.monotonic()
        status, reply = self.chat(key=self.key, timeout=25)
        elapsed = time.monotonic() - started
        self.assertEqual(status, 200, reply)
        self.assertEqual(reply["choices"][0]["message"]["content"], "local reply")
        self.assertGreaterEqual(elapsed, 15.5)
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable"] * 3)

    def test_body_stated_holdoff_is_waited_out_before_retrying(self):
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][:1]
        self.config_path.write_text(json.dumps(self.config))
        self.upstream.replies["unavailable"] = deque([
            (429, {"error": {
                "message": "Rate limit exceeded. Retry after 3s.",
                "type": "rate_limited",
            }}, {}),
            (200, COMPLETION, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        started = time.monotonic()
        status, reply = self.chat(key=self.key, timeout=15)
        elapsed = time.monotonic() - started
        self.assertEqual(status, 200, reply)
        self.assertGreaterEqual(elapsed, 2.7)
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable"] * 2)

    def test_direct_account_affinity_and_throttle_failover(self):
        self.cli("account", "add", "backup", "--label", "Second fixture operator",
                 "--secret-stdin", stdin="fixture-second-credential\n")
        key = self.cli("key", "create", "--label", "Direct fixture key", "--print").strip()
        self.config = json.loads(self.config_path.read_text())
        self.config["providers"][1]["key_strategy"] = "round-robin"
        self.config_path.write_text(json.dumps(self.config))
        self.launch("relay", self.relay_port, "/healthz")
        for session in ["thread-a", "thread-b", "thread-a"]:
            status, reply = self.chat("backup/healthy", key=key, session=session)
            self.assertEqual(status, 200, reply)
        first, second, again = [auth for _, _, auth in self.calls]
        self.assertNotEqual(first, second)
        self.assertEqual(first, again)
        self.upstream.replies["healthy"] = deque([
            (429, {"error": {"type": "api_error", "message": "You are sending requests faster than Free Code allows. Try again in 49 seconds."}, "code": "model_rate_limited"}, {}),
            (200, COMPLETION, {}),
        ])
        status, reply = self.chat("backup/healthy", key=key, session="thread-a")
        self.assertEqual(status, 200, reply)
        self.assertEqual([auth for _, _, auth in self.calls[-2:]], [first, second])
        status, reply = self.chat("backup/healthy", key=key, session="thread-a")
        self.assertEqual(status, 200, reply)
        self.assertEqual(self.calls[-1][2], second)

    def test_throttled_account_is_not_hidden_by_a_spent_sibling(self):
        self.cli("account", "add", "primary", "--label", "Second fixture operator",
                 "--secret-stdin", stdin=SECRET + "\n")
        self.config = json.loads(self.config_path.read_text())
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][:1]
        self.config_path.write_text(json.dumps(self.config))
        self.upstream.replies["unavailable"] = deque([
            (429, {"error": {"message": "Rate limit exceeded", "type": "rate_limited"}}, {"Retry-After": "1"}),
            (402, {"error": {"message": "Your organization needs a plan to use the API."}}, {}),
            (200, COMPLETION, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        status, reply = self.chat(key=self.key)
        self.assertEqual(status, 200, reply)
        self.assertEqual(reply["choices"][0]["message"]["content"], "local reply")
        self.assertEqual([model for _, model, _ in self.calls], ["unavailable"] * 3)

    def test_assigned_proxy_failures_never_bypass_the_proxy(self):
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][1:]
        self.config["providers"][1]["accounts"][0]["proxy"] = "fixture"
        for enabled in (False, True):
            with self.subTest(enabled=enabled):
                self.config["proxies"] = [{
                    "id": "fixture",
                    "url": f"http://127.0.0.1:{self.upstream.server_port}",
                    "enabled": enabled,
                }]
                self.config_path.write_text(json.dumps(self.config))
                relay = self.launch("relay", self.relay_port, "/healthz")
                try:
                    status, reply = self.chat(key=self.key)
                    self.assertEqual(status, 502, reply)
                    self.assertEqual(self.calls, [])
                    self.assertEqual(len(self.upstream.tunnels), int(enabled))
                finally:
                    self.stop(relay)

    def test_account_plan_excludes_a_published_model_before_the_first_dial(self):
        primary = self.config["providers"][0]
        primary["models"].append({"id": "allowed"})
        primary["model_plans"] = [{"id": "fixture-plan", "models": ["allowed"]}]
        primary["accounts"][0]["model_plan"] = "fixture-plan"
        self.config_path.write_text(json.dumps(self.config))
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.chat(key=self.key)[0], 200)
        self.assertEqual([model for _, model, _ in self.calls], ["healthy"])

    def test_account_plan_refusal_does_not_report_unrelated_cooldowns(self):
        primary = self.config["providers"][0]
        primary["models"].extend([{"id": "mistral/mistral-5-flash"}, {"id": "mistral/mistral-5-nano"}])
        primary["model_plans"] = [{"id": "free", "models": ["mistral/mistral-5-nano"]}]
        primary["accounts"][0]["model_plan"] = "free"
        self.config_path.write_text(json.dumps(self.config))
        key = self.cli("key", "create", "--label", "Fixture direct key", "--print").strip()
        self.upstream.replies["healthy"] = deque([
            (402, {"error": {"code": "credits_exhausted", "message": "Insufficient credits"}}, {}),
        ])
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.chat("backup/healthy", key=key)[0], 402)
        status, reply = self.chat("primary/mistral/mistral-5-flash", key=key)
        self.assertEqual(status, 403, reply)
        self.assertEqual(reply["error"]["code"], "model_not_allowed")
        message = reply["error"]["message"]
        self.assertIn("mistral/mistral-5-flash", message)
        self.assertIn("account model plans", message)
        self.assertNotIn("quota-exhausted", message)
        self.assertEqual([model for _, model, _ in self.calls], ["healthy"])

    def test_keyless_relay_rejects_a_present_but_invalid_client_key(self):
        self.config["no_key_required"] = True
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][1:]
        self.config_path.write_text(json.dumps(self.config))
        self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.chat(key="invalid fixture key")[0], 401)
        self.assertEqual(self.calls, [])
        self.assertEqual(self.chat()[0], 200)
        self.assertEqual([model for _, model, _ in self.calls], ["healthy"])

    def test_rotated_client_key_replaces_the_old_key_in_the_running_relay(self):
        relay = self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.call(self.relay_port, "/v1/models", key=self.key)[0], 200)
        key_id = self.config["client_keys"][0]["id"]
        status, rotated = self.call(self.panel_port, f"/api/keys/{key_id}/rotate", {})
        self.assertEqual(status, 200, rotated)
        self.assertNotEqual(rotated["key"], self.key)
        self.wait(self.relay_port, "/v1/models", process=relay, key=rotated["key"])
        self.assertEqual(self.chat(key=self.key)[0], 401)
        self.assertEqual(self.calls, [])

    def test_batch_restart_retries_only_the_unsettled_item(self):
        self.env["MANAROUTER_BATCH_WORKERS"] = "1"
        self.config["combos"][0]["steps"] = self.config["combos"][0]["steps"][1:]
        self.config_path.write_text(json.dumps(self.config))
        batch_key = self.cli("key", "create", "--label", "Fixture batch key", "--print").strip()
        started = threading.Event()
        release = threading.Event()
        self.addCleanup(release.set)
        self.upstream.hold = ("in-flight", started, release)

        relay = self.launch("relay", self.relay_port, "/healthz")
        route = "/v1/chat/completions"
        items = [{
            "custom_id": marker, "method": "POST", "url": route,
            "body": {"model": "work", "messages": [{"role": "user", "content": marker}]},
        } for marker in ("settled", "in-flight")]
        data = "\n".join(map(json.dumps, items)).encode() + b"\n"
        status, uploaded = self.call(
            self.relay_port, "/v1/files?filename=batch.jsonl&purpose=batch", data, key=batch_key,
        )
        self.assertEqual(status, 200, uploaded)
        request = {
            "input_file_id": uploaded["id"], "endpoint": route, "completion_window": "24h",
        }
        self.assertEqual(self.call(self.relay_port, "/v1/batches", request, key=self.key)[0], 403)
        status, batch = self.call(self.relay_port, "/v1/batches", request, key=batch_key)
        self.assertEqual(status, 200, batch)
        batch_path = "/v1/batches/" + batch["id"]
        self.assertTrue(started.wait(15), "the second item was never dispatched")
        self.wait(self.relay_port, batch_path, process=relay, key=batch_key,
                  ready=lambda batch: batch["request_counts"]["completed"] == 1)

        relay.kill()
        relay.wait(timeout=5)
        release.set()
        relay = self.launch("relay", self.relay_port, "/healthz")
        batch = self.wait(self.relay_port, batch_path, process=relay, key=batch_key,
                          ready=lambda batch: batch["status"] in ("failed", "completed"))
        self.assertEqual(batch["status"], "completed", batch)
        self.assertEqual(batch["request_counts"], {"total": 2, "completed": 2, "failed": 0})
        self.assertEqual(self.upstream.prompts, ["settled", "in-flight", "in-flight"])
        status, output = self.call(
            self.relay_port, f'/v1/files/{batch["output_file_id"]}/content', key=batch_key,
        )
        self.assertEqual(status, 200, output)
        self.assertEqual([json.loads(line)["custom_id"] for line in output.splitlines()],
                         ["settled", "in-flight"])

    @unittest.skipUnless(os.environ.get("MANAROUTER_TEST_BROWSER"), "set MANAROUTER_TEST_BROWSER=1 to run Chromium")
    def test_browser_workflows(self):
        self.launch("relay", self.relay_port, "/healthz")
        subprocess.run(["node", ROOT / "panel/test/browser.e2e.mjs",
                        f"http://127.0.0.1:{self.panel_port}", f"http://127.0.0.1:{self.relay_port}"],
                       cwd=ROOT, timeout=60, check=True)

    def test_services_recover_independently(self):
        relay = self.launch("relay", self.relay_port, "/healthz")
        self.assertEqual(self.call(self.panel_port, "/api/activity")[0], 200)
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
        self.assertEqual(self.call(self.panel_port, "/api/activity")[0], 200)

    def test_conductor_version_does_not_open_state(self):
        config = self.root / "version-config"
        state = self.root / "version-state"
        completed = subprocess.run(
            [BIN / "manarouter-conductor", "--version"],
            env=self.env | {"MANAROUTER_CONFIG_DIR": str(config), "MANAROUTER_STATE_DIR": str(state)},
            cwd=ROOT, timeout=10, text=True, capture_output=True,
        )
        self.assertEqual(completed.returncode, 0, completed.stderr)
        self.assertRegex(completed.stdout, r"^manarouter-conductor \d+\.\d+\.\d+")
        self.assertFalse(config.exists())
        self.assertFalse(state.exists())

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

    def test_multipart_files_can_exceed_the_default_extractor_limit(self):
        key = self.cli("key", "create", "--label", "Fixture file key", "--print").strip()
        self.launch("relay", self.relay_port, "/healthz")
        data = b"x" * (2 * 1024 * 1024 + 1)
        body = (
            b'--fixture\r\nContent-Disposition: form-data; name="purpose"\r\n\r\nbatch\r\n'
            b'--fixture\r\nContent-Disposition: form-data; name="file"; filename="fixture.jsonl"'
            b'\r\nContent-Type: application/octet-stream\r\n\r\n' + data + b'\r\n--fixture--\r\n'
        )
        status, created = self.call(
            self.relay_port, "/v1/files", body, key=key,
            content_type="multipart/form-data; boundary=fixture",
        )
        self.assertEqual(status, 200, created)
        self.assertEqual(created["bytes"], len(data))

    def test_json_key_changes_require_explicit_disclosure_before_saving(self):
        config_before = self.config_path.read_bytes()
        key_id = self.config["client_keys"][0]["id"]
        for args in (("create", "--label", "Fixture"), ("rotate", key_id)):
            with self.subTest(command=args[0]):
                completed = subprocess.run(
                    [BIN / "mr", "--json", "key", *args], env=self.env, cwd=ROOT, timeout=30,
                    text=True, capture_output=True,
                )
                self.assertNotEqual(completed.returncode, 0)
                self.assertIn("--print", completed.stdout + completed.stderr)
                self.assertEqual(self.config_path.read_bytes(), config_before)


if __name__ == "__main__":
    unittest.main(verbosity=2)
