# Configuration

One file: `~/.config/manarouter/config.json`. It is the single source of truth for providers,
accounts, combos, aliases, client keys and tuning. The panel edits it, the `mr` CLI edits it, and an
operator can hand-edit it — all three write the same shape.

---

## 1. Why JSON, and why the file is the source of truth

An earlier revision used TOML, which is friendlier to hand-editing. It was rejected for one concrete
reason: **unknown-key preservation.**

Two instances of Manarouter may run different versions — that is the entire premise of the planned
cross-instance sync in `docs/22-sync-design.md`. A newer instance may add fields an older one has
never heard of, and when the older one saves the file it must not destroy them. With `serde_json` and
`preserve_order`, every struct here is `#[serde(default)]`, denies nothing, and captures unrecognised
members into an `extra` map that is written back out unchanged.

That is the difference between "downgrade is safe" and "downgrade silently corrupts the operator's
configuration". A compatibility property this important is worth more than TOML's comment support.

There is a test that asserts exactly this: it loads a file containing a fabricated
`future_top_level` key, a `future_provider_field` inside a provider and a `future_tuning_knob` inside
`latency`, saves the file again, and asserts all three survive.

**Unknown keys are data, not noise.** If you add a field to any struct in `mr-core/src/config.rs` or
`mr-core/src/model.rs`, the `extra` flatten map must remain — removing it turns every future
downgrade into data loss.

---

## 2. Locations

| Purpose | Path | Override |
|---|---|---|
| Configuration | `~/.config/manarouter/config.json` | `MANAROUTER_CONFIG_DIR` |
| Secret vault | `~/.config/manarouter/vault.{key,enc}` | `MANAROUTER_CONFIG_DIR` |
| Compiled snapshot | `~/.local/state/manarouter/routes.snapshot` | `MANAROUTER_STATE_DIR` |
| State database | `~/.local/state/manarouter/state.sqlite` | `MANAROUTER_STATE_DIR` |

The two directories are split on purpose. Configuration is small, human-edited, and worth backing up.
The state directory is machine-written and the snapshot is safe to delete, but the database is **not
all disposable**: besides usage history and cached health, `state.sqlite` holds the `oauth_credential`
records that point at credentials in the vault and the `key_usage` ledger the rolling quota windows
are computed from. Delete it and OAuth-backed accounts need re-authorising, and quota spend resets
to zero — which can hand back budget already used. Back it up before deleting; "just delete the
state and restart" is only safe when neither of those matters to you.

`XDG_CONFIG_HOME` and `XDG_STATE_HOME` are honoured when set.

### Environment

| Variable | Effect |
|---|---|
| `MANAROUTER_CONFIG_DIR` | Configuration and vault directory. Wins over `XDG_CONFIG_HOME`. `mr --config-dir` and `manarouter-relay --config-dir` set the same variable, so a second instance can be pointed elsewhere without touching your real configuration. Neither flag moves the state directory; set `MANAROUTER_STATE_DIR` for that. |
| `MANAROUTER_STATE_DIR` | Snapshot and database directory. Wins over `XDG_STATE_HOME`. |
| `XDG_CONFIG_HOME`, `XDG_STATE_HOME` | Standard XDG bases; `manarouter` is appended to each. |
| `MANAROUTER_CONTROL_PORT` | One-run override of `control.port`. The conductor parses no command-line arguments, so this is the only way to move the panel for a single run; `mr serve --control-port` sets it for the child. An unparseable value is a startup error, never a silent fallback. |
| `RUST_LOG` | Tracing filter for both services and `mr` (for example `RUST_LOG=manarouter_relay=debug`). On the relay it wins over `--log`; the conductor has no `--log` flag. |
| `MANAROUTER_FORCE_REFRESH` | Test-only. `=1` makes the opt-in live credential test force a real OAuth rotation instead of accepting a stored token that is not yet due to refresh. Never needed to run the router. |
| `MANAROUTER_RELAY_URL` | Base URL `mr doctor --live` sends its probe request to. Defaults to `http://127.0.0.1:20900`; set it when the relay is listening somewhere else. Read by no other command. |
| `NO_COLOR` | Disables ANSI colour in `mr` output. Colour is also off whenever stdout is not a terminal. |

---

## 3. Top-level schema

```jsonc
{
  "format_version": 1,

  "relay": {
    "host": "127.0.0.1",     // loopback by default: this process holds credentials
    "port": 20900,
    "reuse_port": true,       // carried in the schema but read by nothing: one socket is bound,
                              // with SO_REUSEPORT set unconditionally (see below)
    "backlog": 1024,          // also carried but not applied to the socket today
    "tls": null               // optional: { "cert": "/path/cert.pem", "key": "/path/key.pem" }
                              // turns this listener into HTTPS (see "TLS over a tailnet" below)
  },

  "control": {
    "host": "127.0.0.1",
    "port": 20901,
    "allow_remote_without_password": false,
    "password_hash": null,    // Argon2id, never a plaintext password
    "tls": null               // same optional cert/key pair as the relay: HTTPS for panel + API
  },

  "providers": [ /* §4 */ ],
  "combos":    [ /* §5 */ ],
  "aliases":   [ /* §6 */ ],
  "client_keys": [ /* §7 */ ],

  "proxies": [ /* §4, "Egress" */ ],
  "people":  [ /* §4, "Egress" */ ],

  "quota": {
    "enabled": true,
    "live_signals_win": true,
    "default_cooldown_secs": 60,
    "auth_failure_cooldown_secs": 900,
    "failures_before_dead": 3
  },

  "quotaProbe": {                     // where to look for an allowance, on a provider with no reader
    "enabled": true,
    "paths": ["/v1/balance", "/v1/quota"],
    "chat_completion_probe": true      // last-resort one-token POST, read for headers only
  },

  "latency": {
    "prewarm": true,
    "pool_idle_secs": 90,
    "pool_max_idle_per_host": 4,
    "tcp_nodelay": true,
    "hedge_width": 3,                   // an option the relay ignores for now: see the note below
    "hedge_window_ms": 400,             // ditto
    "hedge_max_requests": 4,            // ditto
    "snapshot_swap_budget_ms": 50,
    "upstream_http2": true                // an option the relay ignores for now: see the note below
  },

  "sync": {
    "instance_id": null,      // generated on first run
    "record_oplog": true,
    "enabled": false,         // no transport exists yet; see docs/22-sync-design.md
    "peers": [],
    "label": null
  },

  "auto_start_rentals": false, // see §3.1 — start rented GPU apps on first request?
  "rental_accounts":    [ /* §3.1 */ ],
  "huggingface_tokens": [ /* §3.1 */ ]
}
```

### 3.1 Rented GPUs: `rental_accounts`, `huggingface_tokens`, `auto_start_rentals`

These three keys are what a rented GPU runs on, and they are the ones a hand-written config most
often misses. They are **optional** — everything defaults to empty/false, so a config with no
rentals is unaffected — but a rental cannot be wired without them, and the config file itself is the
only place they live. `docs/25-gpu-rentals.md` is the operator's guide; this section is the
reference for the keys.

```jsonc
{
  "rental_accounts": [
    {
      "id": "oze",                  // the account id the provider's accounts[] entry names
      "platform": "modal",          // "modal" | "vast" (kaggle/colab refuse at apply time)
      "workspace": "ozeanaa",       // the Modal workspace, as `modal token info` prints it
      "credential_id": "rental:oze",      // vault entry holding the proxy token pair
      "api_credential_id": "rental:oze:api" // vault entry holding the `wk-…`/`ws-…` pair, if split
    }
  ],

  "huggingface_tokens": [
    {
      "id": "hf-1",                 // named by a provider's `hf_token_id`
      "secret_id": "hf:hf-1"        // vault entry; the token value is never written here
    }
  ],

  "auto_start_rentals": false       // §3.1.3
}
```

**3.1.1 `rental_accounts`.** One entry per **Modal workspace** (or per Vast account), not per
provider: several providers can bill through one workspace. `workspace` is the value the provider's
account rows are filled from, and it is what makes the endpoint URL derivable —
`https://<workspace>--<app>-serve.modal.run`. Get it from `modal token info` under the profile you
intend to use, **not** from the account's display name: the two differ in practice (the live config
records `oze-1` for an account whose token says `ozeanaa`, which is exactly the kind of mismatch
that makes a derived URL point nowhere).

The token pair itself never appears here. `credential_id` names a **vault** entry
(`manarouter vault`, `docs/21-security.md`); `mr` and the conductor read it at apply time. A
`credential_id` that is set but whose vault entry is missing fails the apply with
`rental account '<id>' has no stored credential`, which is deliberate: silently generating a bundle
that cannot authenticate wastes an operator's deploy.

**3.1.2 `huggingface_tokens`.** Deliberately **not** nested inside `rental_accounts`: one token
serves many rentals, and a gated repository needs the token inside the container. The bundle
references the token by `secret_id` and mounts a Modal secret; the file on disk never contains the
token.

**3.1.3 `auto_start_rentals`.** When `false` (the default) a rented provider that has scaled to zero
stays at zero until something asks for it, and the request pays the cold start. When `true` the
conductor starts the app when a deployment is recorded, so the first request is warm — at the cost
of GPU-seconds billed while idle. Leave it `false` unless you have a reason: the per-second price in
the provider row is the number that decides whether idling is worth it.

### 3.2 Endpoint URLs: derived, printed, or recorded

A rented provider's `base_url` has three possible origins, and knowing which one you are looking at
is the difference between a working rental and a 404 that looks like an outage.

1. **Derived.** With one account, a workspace and a GPU recorded, the URL is computed as
   `https://<workspace>--manarouter-rental-<slug>-serve.modal.run`. This is a **prediction**, and
   it is only valid while the whole hostname label fits DNS's **63-octet** limit.
2. **Recorded from `modal deploy`.** The authoritative value. Modal prints the real URL when it
   deploys, and it wins over any derivation.
3. **A template, for several accounts.** A provider billing through more than one workspace records
   `https://{workspace}--{app}-serve.modal.run` and fills `{workspace}`/`{app}` per account at
   request time. This is the only correct shape for a multi-workspace rental: one concrete URL
   would send every account's traffic to one workspace.

**The 63-octet rule.** The label is `<workspace>--<app>-serve`, not just the app name. Modal's own
app-name limit is 63 characters, and the label is longer than the name, so a name Modal accepts can
still produce a label DNS rejects. Past the limit Modal truncates the label and appends a hash of its
own, which nobody can predict — so Manarouter **refuses to derive** and asks for the printed URL
rather than inventing a host. This is not hypothetical: a live 2026-11-27 deployment of
`orcarouter/Qwen3.8-27B-Uncensored-FP8` on `RTX-PRO-6000` in workspace `ozeanaa` derives a
78-character label, and the URL recorded for it could never resolve. The endpoint itself was healthy
(HTTP 401 `missing credentials for proxy authorization`, i.e. up and correctly requiring the
`Modal-Key`/`Modal-Secret` pair) — only the URL was wrong.

**The printed URL is authoritative, and the conductor records it.** Because only `modal deploy`
knows the final host, the conductor reads the endpoint out of that command's own output and
writes it back onto the provider's `base_url` after a successful deploy. This is what keeps a
rental's URL dynamic rather than a literal frozen at create time: swapping an account, changing
the card, or requantising moves the app name, and the next deploy records wherever it actually
landed. Modal wraps its output to the terminal width, so a long endpoint arrives split across two
lines (`...-e7107f.` / `us-east.modal.run`); the parser reassembles it, and ignoring that wrap is
how a deploy can succeed while `base_url` comes back empty.

A `303 See Other` immediately after a deploy is not a broken URL. A rolling redeploy leaves the
app's route table briefly pointing at a version that is going away, and Modal answers the first
request with that redirect and an empty body; the relay logs it as a refused step and fails over.
The very same request succeeds once the redeploy settles. Distinguish it from `404
modal-http: invalid function call`, which is the URL naming an app nobody deployed, and from `401
modal-http: missing credentials for proxy authorization`, which is a correct URL with an absent
`Modal-Key`/`Modal-Secret` pair.

The same rule is enforced in three places that must not drift: `mr_core::rental::modal_base_url`
(the conductor's derivation), `rental_account_placeholders` (the multi-account template) and
`panel/gpu-setup-model.js` (`modalBaseUrl`, the panel's preview). Each has a test; the panel and the
conductor are also kept in step by a golden value on each side.

### 3.3 Where the rest of the rental surface is documented

The three keys above are the config-file half of renting a GPU. The rest — the six
`/api/gpu/*` routes, the sizing arithmetic, the lane planner and the launch plan — is
`docs/25-gpu-rentals.md`, with the lane model in `docs/26-gpu-lanes.md` and the job lane in
`docs/27-gpu-jobs.md`. This section exists so that someone wiring a rental from the config file
side does not miss `rental_accounts` / `huggingface_tokens` / `auto_start_rentals` entirely, which
was the case until this revision: they were documented only in `docs/research/`.

Every field has a default, so a first run works with an empty file. `providers` is the one you must
populate before anything can route.

### `format_version`

The schema version of *this file*, independent of the snapshot format version. A file whose version
is at most one ahead of what the binary understands is loaded **and** writable. A file further ahead
is loaded on a best-effort basis and never saved, because it may express intent the older binary
cannot honour. `Config::is_writable()` reports this, and `validate()` produces an explanatory
warning.

### `relay.port` and `control.port`

Different ports, and by default different from other routers' so several can run side by side during
a migration. OmniRoute uses 20129; 9router uses 20127/20128. Manarouter defaults to 20900 (data
plane) and 20901 (control plane).

Ports are **next-restart**, not immediate. Changing one in the panel persists it and labels the change
"takes effect on next restart", because rebinding a listener underneath live connections would drop
them. There is a Restart button in the panel for when the operator is ready.

`validate()` reports it if the relay and control plane are configured for the same host and port,
since they cannot both bind.

### `relay.reuse_port` and `relay.backlog`

Both are carried in the schema so an existing file keeps loading, and both are **inert today**.
`reuse_port` does not change the listener count: the relay binds exactly one socket and sets
`SO_REUSEPORT` on it unconditionally. That flag is what lets a second *process* share the port; it does
not fan a single process out across CPUs. `backlog` is never applied to the socket, so you get the
operating system's default. Neither field is wrong to set, and neither does anything yet.

### TLS over a tailnet

Each listener takes an optional `tls` block — `{ "cert": <pem path>, "key": <pem path> }` — and when
it is present the listener serves **HTTPS** instead of HTTP. The simplest source of a publicly trusted
pair on a Tailscale tailnet is Tailscale's own certificate command:

```sh
tailscale cert <machine>.<tailnet>.ts.net
# writes <machine>.<tailnet>.ts.net.crt (chain) and ...key (PKCS#8)
```

Point `relay.tls` / `control.tls` at those two files and restart the service. Both listeners read the
files at startup, so a renewal (Tailscale rotates these by default every 90 days) requires a restart;
Tailscale also runs its own `tailscale serve` proxy, which terminates TLS at the tailnet edge and
forwards to a loopback listener — that path needs no `tls` block at all. The bind host is separate:
`0.0.0.0` makes the listener reachable on every interface (including the tailnet), while the loopback
default keeps it local. Opening the **control** listener beyond loopback is what
`allow_remote_without_password` governs — keep that false unless the panel is deliberately password-
protected or the tailnet is trusted.

### `quotaProbe`

Where to look for an allowance on a provider nobody has written a quota reader for: `paths` is a list
of **paths on that account's own base URL**, tried in order, and `chat_completion_probe` adds a
last-resort one-token `POST /v1/chat/completions` read for its rate-limit, `x-balance-*` and
`x-credit-*` headers. A path with a host in it (`https://…`, `//…`) is a configuration error that
names the offending entry, and the same check runs again before each request: a candidate can only ever
be aimed at the account's own host, because every request carries that account's credential.

The key is spelled `quotaProbe` at the root and on an account (whose own list wins, and may also name
a `model` for the probe); `quota_probe` is accepted as the snake_case spelling, and inner field names
are snake_case. The full rules — `404`/`405` continuing, what counts as an answer, the header fallback,
the bound on the walk, and when an account is fetched at all — are in
[quota tracking](08-quota-tracking.md#candidate-quota-endpoints). Settings → **Quota probing** in the
panel edits the same section, so the file is not the only way in.

---

## 4. A provider

```jsonc
{
  "id": "openai",                      // stable; prefixes qualified model ids
  "label": "OpenAI",
  "dialect": "open-ai",                // see §8
  "base_url": "https://api.openai.com/v1",
  "auth": { "kind": "bearer" },        // see §9
  "capabilities": ["chat", "responses", "embeddings", "models"],
  "key_strategy": "priority",          // priority | round-robin | random | least-used
  "cooldown_scope": "account",         // account | model | provider — what a refusal parks
  "enabled": true,

  "accounts": [ /* one per credential; see "Egress" below for `tags` and `proxy` */ ],

  "models": [ /* discovered from /models, or entered by hand */ ],
  "model_plans": [ /* named catalogue tiers; see "Model plans" below */ ],
  "models_synced_at": null,

  "headers": { "openai-beta": "assistants=v2" },
  "route_overrides": { "messages": "chat/completions" },

  "connect_timeout_ms": 10000,
  "ttfb_timeout_ms": 90000,
  "idle_timeout_ms": 120000,
  "total_timeout_ms": 0,               // 0 disables

  "prewarm": true,                     // opt-in: per-provider default is false, and latency.prewarm must also be true
  "http2": "auto",                     // auto | required | disabled
  "note": null,
  "extra": {}
}
```

### `id` rules

The id must not be empty, must not contain `/`, and must not contain whitespace. The slash
restriction is not cosmetic: model ids are exposed as `provider/model`, so a slash inside a provider
id would make a qualified id ambiguous. `validate()` reports a violation.

Provider ids are also part of a secret reference (`provider/<id>/account/<id>`), so renaming one
orphans its credential. The CLI refuses to rename a provider that has credentials unless
`--force` is given.

### `credit_usd` on an account

An account may carry `credit_usd`, a balance the operator knows and the router does not. It is
optional, must be finite and non-negative, and is used for one decision only: choosing the account
that starts a fine-tuning job, which requires more than $15 of known credit. It is declared through
the panel or `mr account add … --credit-usd`, changed with `mr account set-credit … --usd`, and does
not follow spend — see
[key selection](05-key-selection.md#the-declared-balance-and-the-one-route-ranked-by-it). An account
with no such field and no fresh cached USD balance is unknown and cannot start a job.

### Model plans: `model_plans` and the account's `model_plan`

A provider can name its catalogue tiers: custom ids ("free", "pro", "edu", "ultra" - the names are
yours), each with the model set that tier serves. An account names one with `model_plan`, and from then
on it serves *only* that set. An account naming no plan serves every model the provider lists, which is
every configuration that has never heard of plans - the field is additive.

```jsonc
"model_plans": [
  { "id": "free", "label": "Free tier", "models": ["gpt-5-mini", "o4-*"] },
  { "id": "pro", "models": ["gpt-5", "gpt-5-pro"] }
]

// on the account:
"model_plan": "free"
```

The set accepts what `models_allow` accepts: literal ids, a bare `*` for everything, a single trailing `*`
for a family. An empty `models` list is the plan saying "this tier serves nothing" - a different statement
from an account naming no plan, which serves everything.

Plans are filters, not exclusive assignments. Two plans may share a model; both accounts are then
candidates and the strategy's own order decides - the first account in the order with quota serves. The
gate runs with the account's own lists, in the order `models_deny` first, then the plan, then
`models_allow`: a deny entry still wins, and a model must pass *both* the plan and the allow list.

A plan says nothing about cost. The cost label is the account's `billing_plan` and per-model
`model_billing` - orthogonal, because upstreams treat them that way: a free tier is usually both cheap and
narrow, but a wide free tier is not a contradiction.

Validation reports a duplicate plan id (it would make an account's reference ambiguous) and a dangling
account reference (a typo, not a silent widening). The CLI manages both sides:
`mr provider plan <provider> <name> --allow <models>` defines or replaces one, `mr provider plans <provider>`
lists them with the accounts on each, and `mr account set-plan <provider> <account> <plan>` (or `--clear`)
moves an account on or off a tier.

### `key_strategy`

How an account is chosen from those that are available. See `docs/05-key-selection.md`.

| Value | Behaviour |
|---|---|
| `priority` | Lowest `priority` value first; ties broken by array order. Default. |
| `round-robin` | Advance a counter per request; `least-used`-by-rotation without per-account state. |
| `random` | Uniform choice among available accounts. |
| `least-used` | The account with the fewest recorded requests in the current window. |

All four **skip unusable accounts** — rate-limited, backed off, auth-failed or disabled — and each
one skips only the accounts that are unusable *for the model being requested*, which is what
`cooldown_scope` below decides. Account health is never conflated with provider health; see §11.

### `cooldown_scope`

What a refusal takes out of rotation. It changes only *which keys* a failure is recorded under — the
routing order, the backoff curve and the reset-aware demotion are the same whatever it says.

| Value | A refusal parks |
|---|---|
| `account` | The credential, for every model it can serve. Default, and the behaviour before the field existed. |
| `model` | That credential for **only the model** that was refused; its sibling models stay in rotation. |
| `provider` | That model for **every credential of the provider**, for a quota the whole provider shares. |

Reach for `model` or `provider` only when the upstream meters things that way. OpenAdapter's free
plan counts Pro models apart from Lite ones and Antigravity publishes a quota per model, so with the
default `account` a spent Pro allowance also removes that credential's Lite capacity — capacity the
request never touched. The opposite mistake is the one `provider` fixes: when one bucket is shared by
every key, parking a single account just hands the next request to a credential that will be refused
the same way.

Two facts stay account-shaped whatever the scope says, because they describe the credential rather
than a limit: an authentication failure is always recorded against the account, and a malformed
request records nothing at all — a client error is not the upstream's verdict on your quota.

Changing the scope does not migrate live entries; one recorded under the old shape expires on its own
within a single cooldown window. See `docs/08-quota-tracking.md`.

### `route_overrides`

Where a provider's paths deviate from the dialect's defaults.

The **key** is the route the *client* called, in its kebab-case configuration spelling —
`chat-completions`, `responses`, `embeddings`, `audio-transcription`, `audio-speech`,
`images-generations`, `models`, `messages`, `count-tokens`. It is never the upstream path and never
the raw request path: a key of `"/v1/chat/completions"` never matches, and the relay logs a warning
naming the provider when it finds one, because a provider that spells its overrides that way is
silently ignored otherwise.

The **value** is the path appended to `base_url`. The relay picks the upstream path in this order:

1. the provider's `route_overrides` entry for the route the client called;
2. otherwise a path the **translator** supplied, when the request had to be translated into the
   provider's dialect;
3. otherwise the **dialect default** for that route.

An operator's path is used as written. The relay never adds a version segment to it and never
removes one from it, with one exception: a version segment duplicated at the join is dropped, so a
base URL ending in `/v1` and a value of `v1/responses` give `…/v1/responses`, not `…/v1/v1/responses`.

Whether a version segment appears at all is the base URL's business. A base that already carries one
(`/v1`, `/v4`, `/v1beta`) has it, and a dialect path that starts with a version segment of its own
gives it up, so the URL carries exactly one; a base that carries none gets the dialect's version
added to a translator-supplied path, so `https://api.deepseek.com` plus `chat/completions` becomes
`https://api.deepseek.com/v1/chat/completions`. A provider whose real endpoint is versionless says
so, and the version is left out:

```jsonc
{
  "id": "deepseek",
  "base_url": "https://api.deepseek.com",
  "route_overrides": { "chat-completions": "chat/completions" }
}
```

### Discovery versus hand entry

Models come from two sources, and both are first class. Entries carry a `source` of `synced`,
`manual` or `inferred`.

Hand-entered metadata always wins over discovered metadata, because a discovery response knows
nothing about context length or which routes a model actually serves. A `synced` entry that collides
with a `manual` one updates the discovered fields and leaves the authored ones alone.

`hidden` removes a model from the panel's pickers without deleting it, which matters because a
provider's `/models` frequently lists more than the operator wants to see.

### Egress: `tags`, `proxy`, `proxies` and `people`

An account carries two optional fields that decide where its traffic leaves from, and a top-level
`people` array that ties the two together:

```jsonc
{
  "accounts": [
    {
      "id": "0193f2c1-...",
      "label": "main",
      "tags": ["alice", "work"],       // free-text notes; case-insensitive; not a security boundary
      "proxy": null,                   // this account's own egress, overriding its person's
      "secret_ref": "provider/openai/account/0193f2c1-...",
      "priority": 0,
      "enabled": true
    }
  ],

  "proxies": [
    {
      "id": "alice-laptop",
      "label": "Alice's laptop",
      "url": "socks5h://100.64.0.7:1080",   // http | https | socks4 | socks5 | socks5h
      "username": null,
      "secret_ref": null,                    // vault entry holding the password, if any
      "enabled": true,
      "priority": 0
    }
  ],

  "people": [
    { "tag": "alice", "proxy": "alice-laptop", "label": "Alice" }
  ]
}
```

`effective_proxy` resolves one proxy per account: the account's own `proxy`, else the proxy of the
first tag that names a person, else the provider's `proxy`, else the pool's `proxy_strategy`, else a
direct connection. Tagging an account `alice` therefore both selects it for a combo step and sends it
through Alice's machine. `socks5h` is the spelling to prefer for a Tailscale peer, because the peer
then resolves the provider's hostname rather than the router.

A proxy that is missing, disabled, or whose secret cannot be read is a **direct connection** with a
warning, never a failed request; a tunnel that never opened is retried directly, and one that opened
and then broke is not. The full reasoning, the Tailscale setup and the CLI commands are in
[accounts, tags and egress](32-accounts-tags-and-egress.md).

---

## 5. A combo

A combo is a **named model**: clients call it exactly like a model name.

```jsonc
{
  "id": "0193f2c1-...",                // UUIDv7, generated
  "name": "Brains",                    // what clients send as "model"
  "label": "Brains (best of three)",
  "steps": [
    { "provider": "codex",        "model": "cx/gpt-6-astra", "enabled": true, "weight": 1 },
    { "provider": "command-code", "model": "cmd/gpt-5.5",    "enabled": true,
      "accounts": ["alice", "tag:work"] }   // [] or absent: every account of that provider
  ],
  "strategy": "priority",              // priority | round-robin | reset-aware-priority
  "hedge": {
    "enabled": true,
    "participants": [0, 1],            // [] means "the first `count` enabled steps"
    "count": 2,
    "window_ms": 800,
    "winner_metric": "first-response-byte",
    "on_winner_fail": { "mode": "pick-highest-passed" },
    "cancel_losers": true,
    "loser_grace_ms": 0
  },
  "sticky_success_window_secs": 1800,  // priority + hedge only; 0 disables the preference
  "midstream_policy": "restart",       // restart | terminate
  "max_retries": 1,
  "retry_delay_ms": 2000,
  "affinity": true,
  "compression": { "enabled": false, "mode": "rtk" },
  "context_length": null,
  "hidden": false,
  "enabled": true,
  "sort_order": 0
}
```

**Step order is exactly the operator's order and is never reordered.** It is the tie-breaker of last
resort in the hedged race, which is why nothing in the system sorts it. `validate()` refuses a combo
whose steps name a provider that does not exist, because discovering that at request time is the
worst possible moment.

`combo.signature()` is a `u64` digest of the routing-relevant fields. The conductor uses it to skip
recompiling a snapshot when nothing that affects routing changed.

A step's `accounts` is a list of selectors — an account id, or a tag (bare or `tag:<name>`) — and it
is resolved at compile time into the step's `StepPlan::accounts`. Omitting it means every account of
the step's provider may serve, which is what every combo did before the field existed. A selector
that matches no account is a validation problem, and a selection that matches only disabled accounts
compiles to a step that can serve nobody rather than widening back to all. See
[accounts, tags and egress](32-accounts-tags-and-egress.md) §1.

The full semantics — including the eligibility gate and the four `on_winner_fail` modes — are in
`docs/07-hedged-race.md`. Note that `on_winner_fail` is internally tagged: the mode name goes in
`mode`, and `rerun-excluding` carries `max_rounds` while `stable-fallback` carries `step`, an index
into the combo's own step list. **`pick-highest-passed` is the mode that runs** — it is the default,
and it is what the relay serves when the winner dies. The other three are accepted configuration that
the relay ignores for now, with a warning in the log. `sticky_success_window_secs` is the separate, already-implemented
preference for the last successful step; it applies only to `priority` combos with `hedge.enabled`,
and `0` disables it.

### The global hedge knobs are options, not switches

`latency.hedge_width`, `latency.hedge_window_ms` and `latency.hedge_max_requests` are **options the
relay ignores for now**. They are part of the configuration schema, they are validated (a zero is
refused) and they are hashed into the snapshot's signature, so a change to one is a change to the
snapshot — but no combo inherits them, and nothing is capped by them.

The options that actually govern a race are the combo's own `hedge` block, and they are per combo:
`participants` (who competes, in priority order), `count` (how many of the first steps compete when
`participants` is empty), `window_ms` (the latency window), `winner_metric`, `on_winner_fail`,
`cancel_losers` and `loser_grace_ms`. Two of the global knobs have a natural home there already —
the width is `count` and the window is `window_ms` — and the third, `hedge_max_requests`, has no
home at all yet, because a race is bounded by how many steps a combo has.

That is a deliberate state rather than an oversight: the options exist, they are accepted, they
change nothing, and the effective behaviour lives in one place.

### upstream_http2 is the same kind of option

`latency.upstream_http2` is accepted, defaulted to `true`, and read by nothing. The upstream
client negotiates the protocol itself -- it is built with `http2_only(false)`, so a provider that
advertises h2 over ALPN gets h2 and one that does not gets HTTP/1.1. The flag was meant to force
the choice and never got wired to it.

Unlike the hedge knobs, this one was not marked in the example above, so a reader could reasonably
have concluded that setting it to `false` disabled HTTP/2. It does not. Either wire it to the
client or leave it marked: a configuration key that silently does nothing is worse than a missing
one, because the operator's intent is recorded and then discarded.

---

## 6. An alias

```jsonc
{ "from": "gpt-4o", "to": "openai/gpt-4o", "generated": false }
```

Aliases let a client keep using a familiar name while the canonical id drifts, and they make the
OmniRoute migration reproducible rather than magic: OmniRoute exposed some models under three names
(prefixed, short-prefix, bare), and the importer generates an alias for each so existing client
configurations keep working.

An alias target must resolve to something real: a combo id, a combo name, a provider id, or a model
id reachable through a provider. `validate()` reports an alias pointing nowhere.

Resolution is a single lookup and is **not** transitive — `resolve_alias` returns the target, and a
chained alias will not be followed. That is deliberate: a chain is a loop waiting to happen, and a
single hop is what the panel can display unambiguously.

---

## 7. A client key

```jsonc
{
  "id": "0193f2c1-...",
  "label": "claude-code",
  "key_hash": "…",                     // SHA-256 of the key; never the key itself
  "prefix": "mr-3f9a",                 // non-secret, for display
  "enabled": true,
  "allow_models": ["Brains", "openai/*"],
  "allow_routes": ["chat.completions"],
  "limit_requests": 0,                 // 0 means unlimited
  "note": null
}
```

The relay compares **hashes**, so a leaked configuration file does not leak a usable credential, and
the panel renders only the non-secret `prefix`. The plaintext is shown exactly once, when the key is
created, and is never recoverable afterwards.

`allow_models` and `allow_routes`, when non-empty, restrict what the key may address. Globs are
supported with a trailing `*`. An empty list means unrestricted.

---

## 8. `dialect` values

Serialised in kebab-case:

| Value | Speaks |
|---|---|
| `open-ai` | OpenAI Chat Completions (also the default for most compatible gateways) |
| `anthropic` | Anthropic Messages (`/v1/messages`) |
| `google` | Gemini `generateContent` |
| `codex` | OpenAI Responses API as served at `chatgpt.com/backend-api/codex` |
| `copilot` | GitHub Copilot's surface: OpenAI chat, OpenAI responses, and native `/v1/messages` |
| `antigravity` | Google Cloud Code `v1internal:*` |
| `command-code` | Command Code CLI's private `alpha/generate` envelope |

`Dialect::is_passthrough_to` decides whether a request can be forwarded verbatim. `open-ai` to
`open-ai` and `anthropic` to `anthropic` are the passthrough pairs; everything else is translated by
`mr-dialects`.

---

## 9. `auth` shapes

```jsonc
{ "kind": "bearer" }
{ "kind": "api-key-header", "header": "x-api-key" }
{ "kind": "header", "name": "authorization", "prefix": "Bearer " }
{ "kind": "query-param", "param": "key" }
{ "kind": "oauth", "platform": "openai-codex" }
```

`AuthKind` is data rather than an enum of provider names, so adding a provider that uses a novel
header arrangement needs no code.

**Cookie and web-session authentication is not supported at all**, by ratified decision. No provider
in the catalogue uses it, and a test enforces that. See `docs/21-security.md` §4 for the reasoning.

---

## 10. Validation

`Config::validate()` returns **every** problem it finds rather than the first, because an operator
fixing a file by hand benefits enormously from seeing the whole list at once. An empty vector means
valid. It checks:

- conflicting listener host and port;
- duplicate provider, combo, alias and client-key ids;
- provider problems, from `Provider::validate()`;
- a combo step naming an unknown provider;
- an alias pointing at nothing resolvable;
- a zero `hedge_width`, `hedge_max_requests` or `pool_max_idle_per_host`;
- a `quotaProbe.paths` entry that is empty, is not a path (no leading `/`), or is an absolute URL —
  reported as `quotaProbe.paths[i]` and quoting the offending entry. An account's own `quotaProbe` is
  not part of this check (it lives in account metadata, not in the typed config) and is instead
  refused where it is read, before any request is sent;
- a `format_version` newer than the binary understands.

Any `mr` command that would save an invalid configuration refuses to write it, prints every problem
and exits non-zero; `mr doctor` reports the same list without saving anything. `mr config validate`
itself is still a stub, so it cannot be the command you reach for. The conductor refuses to compile
a snapshot from an invalid configuration and keeps serving the previous one, so a typo degrades to
stale routing rather than to an outage.

---

## 11. Health is per account, never per provider

The single most important operational rule in this file, and the one both reference projects got
wrong.

A provider is not healthy or dead. **Its accounts are.** `ProviderHealth::from_counts(total, usable)`
rolls the accounts up:

| Total (enabled) | Usable | Reported |
|---|---|---|
| 0 | 0 | `Unconfigured` |
| > 0 | 0 | `Dead` |
| > 0 | < total | `Degraded` |
| > 0 | = total | `Healthy` |

Two consequences worth stating:

- **One account returning 401 does not disable the provider.** The other accounts keep serving.
- **A provider with every account deliberately disabled is `Unconfigured`, not `Dead`.** A
  deliberate operator action is not an outage, and painting the panel red for something working as
  instructed trains the operator to ignore the indicator.

Account state is stored per account id in `state.sqlite`, never in `config.json`, because it is
observed rather than authored.

---

## 12. Atomic writes

`Config::save` writes a sibling temporary file, calls `sync_all`, then renames. A crash mid-save must
never leave a truncated configuration behind, because a truncated configuration means the next start
has no providers. Rename within a directory is atomic on every platform this targets.

The config directory is created `0700` and private files are written `0600` **in the `open` call
itself** — creating and then `chmod`-ing leaves a window in which the file is world-readable, and for
a secret that window is the difference between a defence and a gesture.

---

## 13. What a reload picks up, and when

A polling reloader fingerprints `config.json` every 2 seconds (`mtime` + length, so an edit that
lands inside one timestamp tick is still seen) and, on a change, revalidates, recompiles the
snapshot and installs it atomically. A file that does not compile is logged and **not** applied: the
previous routing table keeps serving, so a typo degrades to stale routing, never to an outage or a
restart loop.

Hot on reload: providers, accounts, combos, aliases, client keys, cooldown and quota policy,
`rateLimitRetry`, and `debugLogMessages`. Next-restart only: the listener addresses (`relay.port`,
`control.port`) and TLS materials — rebinding a socket under live connections would drop them.

---

## See also

- `docs/02-quickstart.md` — a working configuration in five minutes
- `docs/04-routing-snapshot.md` — how the configuration becomes the compiled table
- `docs/05-key-selection.md` — `key_strategy` in detail
- `docs/08-quota-tracking.md` — cooldowns, backoff and `cooldown_scope`
- `docs/06-combos.md` — combos, strategies and worked examples
- `docs/32-accounts-tags-and-egress.md` — account selection, tags, people and proxy fallback
- `docs/21-security.md` — the vault, the panel and the threat model
- `docs/22-sync-design.md` — why unknown keys are preserved
- `docs/25-gpu-rentals.md` — renting a GPU end to end: the six routes, sizing, the launch plan
- `docs/26-gpu-lanes.md` — what a lane is and how work is assigned to one
- `docs/27-gpu-jobs.md` — the custom-job lane (`/v1/jobs`, `mr jobs`)

---

## 13. Rate-limit handling (`rateLimitRetry`)

An upstream `429` is a throttle, not a death: the provider is busy, not broken. By default the relay
**absorbs** it — it waits out the recovery and retries the same provider, so a transient rate limit
neither surfaces to the client nor fails the combo over to the next provider (a rate limit is the
one refusal that never advances a combo; spent quota, bad credentials and transport errors still do).

For a **priority** combo this hold is absolute: a throttled preferred provider is held and retried
all the way to `max_total_hold_ms` — not just the first short budget — before any later step is
tried. **Quota exhaustion is not a throttle, though:** a `402`, a spent balance, an exhausted
window, or a step whose every account is parked as `quota-exhausted` fails over immediately,
because waiting restores neither a balance nor a window. With any other strategy, an available later
step still takes over immediately from a throttled or exhausted one.

**The `RESOURCE_EXHAUSTED` code is not a verdict by itself.** Google and Vertex answer it for a
genuinely spent window and for a short per-minute limit with the same status and the same body, so
the status decides: a `429` is a throttle, held and re-probed like any other 429, while the same
code on a `402` or a `403` is a refusal that fails over. Reading the code alone classified the
common throttle as spend and surfaced it within a few hundred milliseconds, when the next probe
would probably have been answered.

```json
{
  "rateLimitRetry": {
    "enabled": true,
    "max_wait_ms": 10000,
    "poll_interval_ms": 2000
  }
}
```

| Field | Default | Meaning |
|---|---|---|
| `enabled` | `true` | Wait and retry on `429` instead of surfacing it. Set `false` to return the upstream `429` immediately (it still never advances the combo). |
| `max_wait_ms` | `10000` | Budget, in milliseconds, to keep waiting for an **unstated** recovery before the `429` is surfaced. |
| `max_stated_wait_ms` | `120000` | Ceiling, in milliseconds, for a **stated** recovery (`Retry-After`). A provider that says "retry after 35s" is honored up to this cap even when that exceeds `max_wait_ms` — the relay sleeps to the stated recovery instead of surfacing the moment the default budget runs out. |
| `poll_interval_ms` | `2000` | How long to sleep between retries while waiting for an unstated recovery. |
| `max_total_hold_ms` | `120000` | Ceiling, in milliseconds, on how long one request may stay parked on a persistent `429`, including the repeated holds a priority step takes. When it is reached the hold ends and the step is reported failed, so a permanently throttled provider surfaces instead of hanging the request. |

Concurrent requests are spread across a provider's accounts: account selection prefers the
least-busy account (fewest in-flight requests), so a burst of requests across an `N`-account provider
lands roughly one per account instead of piling onto a single key.
