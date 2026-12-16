# Configuration and state

> **Simplify, then add lightness** — Lotus motto

Manarouter separates authored configuration, encrypted credentials, and runtime state. `config.json` describes providers, accounts by vault reference, combos, aliases, client keys, listeners, and routing policy. The encrypted vault holds secrets. The state directory contains the SQLite store and compiled routing snapshot. Keep these paths backed up and protected as separate data.

## Locations

`MANAROUTER_CONFIG_DIR` selects the config directory; `mr --config-dir DIR` takes precedence for CLI calls. Otherwise Manarouter uses `$XDG_CONFIG_HOME/manarouter`, then `~/.config/manarouter`. The config file is `config.json` in that directory. The vault files are kept with configuration.

`MANAROUTER_STATE_DIR` selects runtime state. Otherwise the state path is `$XDG_STATE_HOME/manarouter`, then `~/.local/state/manarouter`. It holds `routes.snapshot` and the database. Set both variables for a second instance; isolating only config or only state is insufficient.

The config is JSON with defaults for omitted fields and preserves unknown fields. Important top-level sections include `relay`, `control`, `providers`, `combos`, `aliases`, `client_keys`, `quota`, `rateLimitRetry`, and `latency`. Each CLI mutation validates the candidate configuration and compiles a routing snapshot before writing. A validation refusal leaves the previous configuration untouched.

## Listeners and security

Default relay: `127.0.0.1:20900`. Default control/panel: `127.0.0.1:20901`. `relay.tls` and `control.tls` may name PEM certificate-chain and PKCS#8 private-key files. Bind to loopback by default. The control panel requires a password for non-loopback access unless `allow_remote_without_password` is explicitly enabled. The relay rejects keyless remote access by default; enabling it requires both `no_key_required` and `allow_remote_without_key`.

`relay.reuse_port` and `relay.backlog` are accepted in the schema but currently do not control socket behavior. Do not rely on them for capacity or process replication.

## Startup and reload scope

`mr serve` launches the relay and conductor as separately supervised child processes. Each reads the selected config/state locations. Configuration writes by the control plane update the routing snapshot, but not every runtime setting is hot-reloaded by every process. Treat listener, process, and service environment changes as requiring the corresponding process restart. A control-plane restart can recover its API and panel while leaving the relay running. If the relay started in recovery mode, it rebuilds its runtime automatically once the inputs are repaired. Diagnose which process is unhealthy before restarting either.

For an isolated staging copy, use distinct config and state directories from process startup. See [Staging and testing](guides/staging-and-testing.md).
