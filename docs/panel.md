# Panel

> **Simplify, then add lightness** — Lotus motto

The panel is the conductor's browser interface for managing Manarouter. It serves the static application and `/api` endpoints from the control listener. The relay is a separate data plane; the panel's configured relay URL tells the UI where requests and health checks go.

## Address and access

The defaults are `127.0.0.1:20901` for the panel and `127.0.0.1:20900` for the relay. `control.host`, `control.port`, `relay.host`, and `relay.port` in `config.json` control their listeners. `mr serve --control-port PORT --relay-port PORT` overrides ports for that run; the conductor receives the relay override so its panel points to the right relay.

The control listener defaults to loopback and has no password until one is set. A non-loopback control bind without a password is refused unless the explicit `allow_remote_without_password` option is enabled. Set a panel password through the panel's Settings/Diagnostics interface where available; the config stores only an Argon2id `password_hash`, never plaintext. Keep the listener loopback unless remote access is deliberate. For remote use, provide TLS through `control.tls` certificate and PKCS#8 key paths, or put it behind a trusted TLS reverse proxy and firewall. TLS settings are listener termination, not a substitute for authentication.

The relay has a separate exposure decision: it requires client keys by default. Do not treat panel login as relay authentication. See [Configuration](configuration.md#listeners-and-security).

## Login and behavior

When a password is configured, the panel presents a password login and uses a session for API access. Login and session checks are enforced by the conductor API; origin checks also protect state-changing requests. After an expired session, log in again. The panel does not expose upstream credentials in clear text.

The interface reads conductor health and snapshot metadata. The overview checks whether the relay listener answers. Configuration changes are written by the control plane and update its snapshot; the relay observes changes through its own snapshot/recovery path. A panel reload refreshes browser state, not the relay process. Restarting the control plane is not the same operation as restarting the relay.

## Account ownership and egress

Use **Accounts** to define profiles, add matching identities, and set each profile's default proxy. In **Providers**, open a credential's account profile picker to check its match or assign a profile manually. Client key ownership is set in **Keys**.

Use **Proxies** to save proxy endpoints, then open a credential under **Account egress** to see its active proxy or set an override. The override takes precedence over the account profile and provider defaults. Choose **Inherit profile or provider** to clear the override.

## Troubleshooting

- If the page will not connect, verify the control listener address and port and inspect conductor logs.
- If the panel loads but reports the relay unavailable, check the relay listener and its health endpoint independently.
- If login is rejected, verify that a password is configured and that the browser is reaching the intended control instance.
- Never expose the panel on an untrusted network without authentication, TLS, and network controls.

See [CLI](cli.md) for foreground supervision and [Staging and testing](guides/staging-and-testing.md) for an isolated panel instance.
