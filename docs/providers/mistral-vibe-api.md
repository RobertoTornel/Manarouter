## Mistral Vibe API (`mistral-vibe-api`)

**OAuth (recommended).** The panel signs a Mistral account in through the same browser sign-in the
Mistral CLI performs: the conductor creates a sign-in process on Mistral's own console
(`https://console.mistral.ai/api/vibe/sign-in`), opens that page, polls it, and exchanges the
completed sign-in for the platform's real API key. Add an account and choose **Sign in**; approve on
Mistral's page, and the extracted API key lands in the encrypted vault. There is no Ory token and no
refresh grant: if the key is revoked, sign in again. The provider needs no contact with Mistral's
consumer website — the wire is the OpenAI-compatible platform API, forwarded byte-for-byte from an
OpenAI client.

**API key (still supported).** Existing bearer accounts keep working after the flip: an account with
no OAuth grant falls back to its vault secret (the relay and conductor both fall through to
`secret_ref` when `oauth_ref` is absent). A new account can still be added with an API key via
`mr account add mistral-vibe-api --secret-stdin` (the key itself goes in through your terminal, never
in this chat).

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

### The credential decides the bucket, not the model

Reverse engineering CLI 3.2.0 (`vibe/setup/auth/_auth_mechanism.py`, `_cli_oidc_platform_credentials.py`)
shows two completion paths over the same `POST /v1/chat/completions`:

* **OIDC mode** (default for a fresh sign-in): the app server authenticates with the OIDC **ID token**
  plus `x-external-organization-id` / `x-external-workspace-id` tenant headers and draws the
  **`vibe_budget`** allowance.
* **API-key mode**: a platform API key — including the one the sign-in exchange returns and the CLI
  itself stores when a persisted mechanism or rollout flag selects API-key mode — bills the
  **`api_budget`** pool instead. Verified live (Dec 2026): a stored exchange key calling
  `mistral-vibe-cli-latest` gets `402 billing_api_budget_exhausted` while `vibe_budget` sits at 0%.

So a stored API key cannot spend the subscription's Vibe allowance no matter which model it names;
the quota panel and the completion path only agree when the credential itself is the OIDC session.

### Requests must look like Vibe's own

The upstream gates on the client identity, so the relay pins the `user-agent` every
`mistral-vibe-api` request carries to the value the official CLI sends
(`mistral-client-python/Mistral-Vibe/3.2.0`, capture from the
[official source](https://github.com/mistralai/mistral-vibe), function
`get_user_agent("mistral")` in `vibe/utils/http.py`). The header is applied after provider
headers, so an operator template cannot re-brand the traffic to some other client's
User-Agent — a request that looks like an unknown agent risks a refusal. When the CLI ships a
new version, update `mr_core::published::mistral::USER_AGENT` plus the catalogue row together
(the golden-header test pins the pair).
