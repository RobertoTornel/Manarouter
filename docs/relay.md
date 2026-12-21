# Relay manual

## Part I — start, recover, and stay ready

> **Simplify, then add lightness.**

Manarouter has two services. The relay is the data plane: it accepts client API calls and routes them. The conductor is the control plane: it owns the panel and changes configuration. `mr serve` runs both as supervised child processes in the foreground; the relay and conductor still have separate runtimes and can also be run separately as documented by the deployment files. The default local ports are relay `20900` and conductor/panel `20901`.

`mr serve [--relay-port PORT] [--control-port PORT]` uses the configured ports when flags are absent. It finds each service binary beside `mr` first, then on `PATH`; a service that exits is restarted with a delay that grows from 1 second to a 30 second ceiling, and a process that ran for at least 15 seconds resets that delay. Ctrl-C or SIGTERM stops both child process groups. See [`mr serve` supervision](../crates/mr-cli/src/serve.rs#L1) and the [CLI entry](../crates/mr-cli/src/main.rs).

The relay's own `manarouter-relay` flags are `--host`, `--port`, `--config-dir`, and `--log`. Host and port override `config.json`; otherwise the configured relay bind address is used. `--config-dir` sets `MANAROUTER_CONFIG_DIR`. Logging precedence is `RUST_LOG`, then `--log`, then `manarouter_relay=info`. `mr serve` passes a relay port override as `--port`; its control port override is passed to both child processes as `MANAROUTER_CONTROL_PORT`. See [relay arguments](../crates/manarouter-relay/src/main.rs#L18) and [address resolution](../crates/manarouter-relay/src/startup.rs#L38).

### Startup sequence

The relay validates configuration, resolves its address, compiles the on-disk routing snapshot, checks keyless bind policy, opens the credential vault and metadata database, builds the quota and GPU lanes, recovers persisted batches, starts batch workers, and starts a two-second config reloader. TLS is configured from the relay config before serving. A bad configuration or unavailable state store is a startup error, not a partially initialized inference service. The route snapshot is immutable per request and swapped atomically when a valid config change arrives. An invalid edit is logged and the previous snapshot stays active. See [`startup::build_state`](../crates/manarouter-relay/src/startup.rs#L102), [startup preparation and recovery](../crates/manarouter-relay/src/startup.rs#L277), and [config reload](../crates/manarouter-relay/src/startup.rs#L374).

### Startup recovery

If preparation fails, the relay tries to bind a **loopback-only** recovery listener on the selected relay port (explicit `--port`, readable configured port, or the default). `/healthz` and `/api/hello` remain liveness responses. Other paths return a `503 configuration_error` explaining the latest startup failure when no client credential was presented; a presented credential is rejected as invalid. Every two seconds the relay reruns the full preparation path. A successful retry has to build the complete healthy state, including vault, stores, and workers, before the service switches to normal inference. Shutdown ends recovery cleanly. If the recovery listener itself cannot bind, the process continues retrying preparation, but that listener is unavailable. See [`startup::recover`](../crates/manarouter-relay/src/startup.rs#L298) and [`recovery_response`](../crates/manarouter-relay/src/server.rs#L7618).

### Binding and access boundary

The default relay bind is `127.0.0.1:20900`; panel/control defaults to port `20901`. With configured client keys, a remote relay bind is permitted. If no client key exists, startup permits keyless use on loopback; a remote keyless bind requires **both** `no_key_required` and `allow_remote_without_key`. The panel's network exposure is a separate control-plane concern: do not expose it on an untrusted network without deliberate authentication, TLS/reverse-proxy, and firewall setup. See [`keyless_bind_is_allowed`](../crates/manarouter-relay/src/startup.rs#L82) and [config validation](../crates/mr-core/src/config.rs#L1850).

### Optional rental wake paths

`auto_start_rentals` is a startup setting. For staged Modal vLLM bundles it can ask the Modal waker to deploy on a down endpoint. For Kaggle it can ask the conductor's optional `POST /api/gpu/lanes/kaggle/serve/wake` RPC to start a serve. Kaggle wake is not part of relay startup and is not required for ordinary routing; it only works when a conductor is reachable and has the Kaggle lane configured. A successful wake means the conductor accepted the start request, not that the kernel is already serving. The relay holds the request and retries under its cold-start handling. See [`KaggleWaker`](../crates/manarouter-relay/src/kaggle_wake.rs#L1), [state wiring](../crates/manarouter-relay/src/startup.rs#L207), and the [request dial path](../crates/manarouter-relay/src/server.rs#L6210).

### Operational visibility

`/healthz` answers without contacting providers, so it reports relay liveness rather than upstream health. The control endpoints include a model probe, recent route activity, and a rental-death notification. They require a loopback connection and an internal token. Run the relay and conductor under the same user with the same state directory so they can share the token. Activity logs and cooldowns are process-local. `GET /v1/models` reads the routing snapshot. Debug payload logging is off by default; enabling `debugLogMessages` writes admitted request payloads to the journal, truncated to 4 KiB, so treat that log as user content. See [route table and health endpoint](../crates/manarouter-relay/src/server.rs#L194), [control authentication](../crates/mr-core/src/control_auth.rs), and [debug logging](../crates/manarouter-relay/src/server.rs#L3238).

## Part II — runtime boundaries

The interactive request path buffers up to 32 MiB before it resolves a model. Authentication and key quota checks happen before the request is sent upstream. The API's stateful local surfaces use files under the configured state directory, with per-surface limits and durability rules; they are local implementations rather than a blanket promise of complete OpenAI platform compatibility. Routing and API contracts are covered in [Routing](routing.md) and [API](api.md).

The relay adapts request and response dialects through `mr-dialects`. It forwards original multipart bytes, bounds stream recovery behavior, enforces route capabilities, and observes usage for authenticated keys. It does not expose a generic reverse proxy, nor does the existence of a registered API route mean every configured provider can serve it: the snapshot's declared route capability must allow the attempt. See [request dispatch](../crates/manarouter-relay/src/server.rs#L2820) and [dialect translation](../crates/mr-dialects/src/lib.rs).
