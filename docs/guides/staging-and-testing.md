# Staging and testing

> **Simplify, then add lightness** — Lotus motto

A staging process is isolated by its directories, not merely by its ports. Set both `MANAROUTER_CONFIG_DIR` and `MANAROUTER_STATE_DIR` before starting any Manarouter process. Keep them distinct from production for every CLI and service command. Staging defaults here are relay `20903` and panel `20904`.

## Disposable local setup

Run from a repository checkout. Build the binaries and the mock upstream before setting the CPU limit.

```bash
cargo build --release --locked
cargo build --locked --manifest-path tools/mock-upstream/Cargo.toml \
  --target-dir target/mock-upstream --bin mock-upstream
```

Open a fresh shell and keep its disposable config and state paths for the whole test:

```bash
staging_root="$(mktemp -d)"
export MANAROUTER_CONFIG_DIR="$staging_root/config"
export MANAROUTER_STATE_DIR="$staging_root/state"
mkdir -m 700 "$MANAROUTER_CONFIG_DIR" "$MANAROUTER_STATE_DIR"
cat > "$MANAROUTER_CONFIG_DIR/config.json" <<'JSON'
{
  "relay": {"host": "127.0.0.1", "port": 20903},
  "control": {"host": "127.0.0.1", "port": 20904},
  "providers": [{
    "id": "staging",
    "dialect": "open-ai",
    "base_url": "http://127.0.0.1:20905",
    "auth": {"type": "bearer"},
    "models": [{"id": "mock-model"}]
  }]
}
JSON
printf '%s\n' 'synthetic-local-value' |
  target/release/mr account add staging --label staging --secret-stdin
target/mock-upstream/debug/mock-upstream --bind 127.0.0.1 --port 20905 &
mock_pid=$!
trap 'kill "$mock_pid" 2>/dev/null || true' EXIT
```

Run the gateway in a single cgroup if systemd is available. The quota applies to both
children together. `taskset` by itself only restricts CPU placement.

```bash
systemd-run --user --scope -p CPUQuota=1% -p MemoryMax=2G -p MemorySwapMax=0 \
  target/release/mr serve --relay-port 20903 --control-port 20904
```

For an uncapped run, execute the `target/release/mr serve` command directly. From another
terminal, open the panel at `http://127.0.0.1:20904` and check inference at the relay:

```bash
curl -fsS http://127.0.0.1:20903/v1/models
curl -fsS http://127.0.0.1:20903/v1/chat/completions \
  -H 'Content-Type: application/json' \
  -d '{"model":"staging/mock-model","messages":[{"role":"user","content":"Hello"}]}'
```

These requests use a keyless loopback fixture. The only configured upstream is the local mock.
Press Ctrl-C in the staging shell to stop both services, then exit it to stop the mock and
discard its environment overrides.

## Recovery during a test

First identify which listener failed. If the panel/control API is unhealthy but relay health is good, restart only the conductor/control-plane process. If the relay reports a startup error, fix the staged input or config using the panel where possible. Startup recovery retries automatically. Restart the relay to apply changes such as a new listener on an otherwise healthy instance. Avoid restarting both services by default because it obscures which failure was fixed and interrupts healthy relay traffic.

Keep staging loopback only. If testing panel access remotely, require panel authentication, TLS, and firewall/reverse-proxy controls. A staging panel can still make real upstream calls if configured with real credentials; use a local fake upstream for protocol tests that need no provider interaction.

## Useful checks

Run focused Rust checks for changed crates, for example:

```bash
cargo test -p mr-core
cargo test -p mr-cli
cargo test -p manarouter-conductor
cargo test -p manarouter-relay
```

Panel tests use Node's built-in test runner:

```bash
node --test panel/test/*.test.mjs
```

Run `python3 tests/smoke_e2e.py` for a disposable mock-backed check of inference, process isolation, and recovery. The repository also includes `tests/local_latency_bench.py`, `scripts/test-relay.sh`, and `scripts/test-installer-systemd.sh`. Read each script before running it: some test harnesses may copy credentials or start real services. Do not run live provider tests, model syncs, or generation requests without explicit cost/quota approval. `GET /healthz` and local fake-upstream responses are useful local checks; `mr doctor --live MODEL` is a real upstream completion and may be billed.
