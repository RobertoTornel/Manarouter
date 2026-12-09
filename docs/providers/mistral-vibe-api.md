## Mistral Vibe API (`mistral-vibe-api`)

**OAuth (recommended).** The panel signs a Mistral account in through a login the Vibe CLI itself
performs, and the default is the **screen** flow: the conductor opens the console sign-in the CLI
uses (`console.mistral.ai/api/vibe/sign-in`, PKCE S256), the operator approves on Mistral's own
page, and the conductor polls the sign-in until it can exchange it for a long-lived platform **API
key**. The alternative loopback flow performs the CLI's OIDC sign-in and stores the **ID token**
plus the workspace tenant; Mistral's chat surface answered `401 "Invalid API Key"` to that token in
every live probe (Dec 2026), so it stays offered but is not the default.

Which allowance a request spends is decided by the request **body's `metadata` block**, not by the
credential (see "The request body's metadata decides the bucket" below) — the relay adds that block
itself, so either credential draws `vibe_budget` once a request completes at all. An account can
still be added with an API key via `mr account add mistral-vibe-api --secret-stdin` (the key
itself goes in through your terminal, never in this chat) — an account with no OAuth grant
falls back to its vault secret.

No provider migration is needed either way — bearer accounts are not affected.

The two surfaces use different credentials, so do not paste a platform API key into a consumer-surface
prompt or vice versa. The relay forwards chat-completions requests on the **OpenAI wire**: `model`,
`messages`, `stream` pass through and the response is streamed back as OpenAI SSE, preserving usage
(and converting any Mistral streaming deltas into the same shape). `developer` messages are rewritten
to `system` for this upstream.

The dialect id is `mistral-vibe-api`, so a configured model is selected as
`mistral-vibe-api/<model>`.

### A spent plan allowance is not a spent account

The quota refresher reads Mistral's own billing endpoints (`/v1/billing/subscription` and
`/v1/billing/budget`, the two the official CLI reads in `vibe/app_server/_billing.py`). The budget
reply carries **two independent allowances**, and which one is the headline matters:

* `vibe_budget` — the monthly **Vibe Code allowance** the subscription pays for. This is the only
  bucket the CLI itself displays (`BudgetResult.vibe_budget`), and the one a Vibe sign-in spends.
* `api_budget` — a separate org-level API credit pool. A plain **API key** on the same org bills
  here; an exhausted `api_budget` answers `402 billing_api_budget_exhausted` (code 2303) even when
  the Vibe allowance is untouched. Verified live (Dec 2026, `rtornel` EDU): `api_budget` 100% of
  12.75 EUR, `vibe_budget` 0% of 127.5 EUR.

The window the panel shows is `vibe_budget` — the subscription's own allowance, the number the CLI
shows, and the one that refills at `reset_at`. `api_budget` rides along as a detail row, so an
operator can still tell "my subscription is spent" from "the org's API credits are spent". An
older/tenant reply that carries only `api_budget` still answers: the Vibe row is preferred, not
required.

That shape used to be read as "the account's whole pool is empty", which parked **every** model on
the account — including the `-vibe-free` models, which draw on a separate bucket the budget row does
not describe. The result was a `402` about a subscription the account actually has, on the one
account that still had quota. A named window with no detail rows is now treated as a *plan line*,
not as evidence about the account's other models; an anonymous single window keeps the shared-pool
reading (that is the antigravity shape, where named windows do carry per-model details).

The CLI itself never gates a request on this number: a failed budget read only costs a footer line.

### The request body's metadata decides the bucket

The billing bucket for a completions call is picked off the request body's `metadata` block, not
off the credential and not off the model. Measured live on 2026-12-08 with one and the same EDU
vibe API key against `api.mistral.ai/v1/chat/completions`:

| request body | answer |
| --- | --- |
| the CLI's captured body (full `metadata` block) | `200`, `vibe_budget` moved, `api_budget` untouched |
| no `metadata` at all | `402 billing_api_budget_exhausted` (code 2303) |
| `"metadata": {}` | `402` |
| `{"client_name": "vibe_programmatic"}` | `402` |
| `{"client_name", "client_version"}` | `402` |
| `{"call_source": "api"}` | `402` |
| `{"call_source": "vibe_code"}` alone | `200`, `vibe_budget` moved |
| `{"call_type": "main_call"}` alone | `200` |

So the earlier reading — "the OIDC ID token draws `vibe_budget`, an API key bills `api_budget`" —
was a correct observation with the wrong cause: the Dec 2026 probes that showed a stored exchange
key answering `402` sent bodies without metadata, and the OIDC mechanism was never recorded
answering `200` on the REST surface at all (its ID token answers `401 "Invalid API Key"`; the
tenant headers change nothing). The relay adds the missing metadata itself on every chat
completions body (`inject_vibe_metadata` in the relay, keys the client did not set only), so a
relay request spends the subscription's allowance with either credential.

### When the vibe budget is spent, the relay falls back to the api budget

Because the relay itself stamps `call_source: "vibe_code"` on bodies a plain client sent without
any metadata, a request can be refused with `402 billing_vibe_budget_exhausted` (code 2304) on a
billing choice the relay — not the client — made, while the same credential still holds unused
`api_budget` credits. In that one case the relay re-dials the **identical request on the same
account** once with `metadata.call_source` flipped to `"api"`, and answers from whatever that
second dial returns. The fallback fires only on the typed 2304 refusal, and only when the relay
added the `call_source` itself: a client that sent its own `call_source` made a deliberate
billing choice and is never overridden, and the api bucket's own refusals (`billing_api_budget_exhausted`
2303, `billing_no_api_budget_configured` 2314) already speak for that bucket, so a fallback
dial that is refused with either parks the model exactly as before. The fallback is deliberately
stateless: every fresh request tries the vibe bucket first, so the account returns to its
subscription credits the moment the budget resets or is topped up, at the price of one extra 402
round trip per request while the bucket stays spent. Models named `*-vibe-free` are excluded —
they ride a separate allowance and no measured contract says a 2304 for them may be answered from
the org's paid budget.

### Requests must look like Vibe's own

The relay pins the `user-agent` every `mistral-vibe-api` request carries to the value the official
CLI sends (`mistral-client-python/Mistral-Vibe/3.2.1`, the shape `get_user_agent("mistral")` builds
in `vibe/utils/http.py` of the [official source](https://github.com/mistralai/mistral-vibe)). The
header is applied after provider
headers, so an operator template cannot re-brand the traffic to some other client's
User-Agent. Note the measured billing gate is the body's `metadata` block, not this header: a
python-urllib `User-Agent` with the metadata answered `200`, and the pinned CLI header without it
answered `402`. The pin stays because a request indistinguishable from Vibe's own is the shape the
platform is known to accept. When the CLI ships a
new version, update `mr_core::published::mistral::USER_AGENT` plus the catalogue row together
(the golden-header test pins the pair).

### Verifying a change against a test relay (procedure used 2026-12-08)

The production relay is never the test subject. Run the change on an isolated config directory and
a separate port, then compare billing before touching anything else:

1. Build the changed binaries: `cargo build --release -p manarouter-relay -p mr-cli`.
2. Make a test config: copy the production `config.json` to a scratch directory (the vault stays
   separate: `mr account add` against the test `--config-dir` writes only into that directory's
   vault). Point the test provider's `base_url` at the real upstream and disable accounts whose
   credential you are not testing.
3. Add the credential under test through the terminal:
   `mr account add mistral-vibe-api --config-dir <scratch> --secret-stdin` (paste the key, send
   Ctrl-D; it lands in the scratch vault, never on a command line).
4. Start the test relay on a port the production stack does not use:
   `MANAROUTER_CONFIG_DIR=<scratch> target/release/manarouter-relay --port 21900`.
5. Read the baseline: `GET /v1/billing/budget` with the test credential (`vibe_budget` and
   `api_budget` usage percentages).
6. Fire one completion through the test relay with a **plain** client body — no `metadata` field,
   the shape an ordinary OpenAI client sends — first `"stream": false`, then `"stream": true`.
   Both must answer `200`.
7. Read the budget again: `vibe_budget` must have moved by the call's cost and `api_budget` must
   be unchanged. If `api_budget` moved instead, the metadata injection is not reaching the
   upstream body — check that the request actually took the chat-completions path for this
   dialect (the injection is `inject_vibe_metadata` in `crates/manarouter-relay/src/server.rs`,
   and the strictness strip must spare the field: `normalize_developer_role`'s `keep_metadata`).
8. Stop the test relay; production is untouched throughout.
