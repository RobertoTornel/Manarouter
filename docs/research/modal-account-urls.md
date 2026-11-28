# Per-account base URLs for a `modal-vllm` rental

Investigated 2026-11-28, read-only, against working tree `5ade528` (uncommitted relay changes
present). Subject: provider `rental-ytm-qwen3-8-27b-uncens-streaming-rtx-pro-6000` — 4 accounts,
one `base_url`, Modal workspace disabled upstream.

Question: **can a `modal-vllm` provider give each of its accounts its own base URL / Modal app
URL?** Short answer: **not through any supported code path today.** The type for it (an account
URL template) exists in `mr-core` but nothing produces or consumes it; the operator-facing way to
get one URL per deployment is **one provider per deployment**, which is fully supported.

---

## 1. What the code supports today

### 1.1 `Account` has no URL field

`crates/mr-core/src/model.rs:334` – `pub struct Account`, fields:

| line | field |
|---|---|
| 335–336 | `id: AccountId` — "Stable identifier. Never regenerated" |
| 337–339 | `label: Option<String>` |
| 340–342 | `identity: Option<String>` |
| 343–345 | `secret_ref: Option<String>` |
| 346–348 | `oauth_ref` |
| 349–366 | `priority`, `weight`, `enabled`, `max_concurrent`, `models_allow`, `models_deny` |
| 367–381 | `billing_plan`, `model_billing` |
| 382–388 | `quota` |
| 389–401 | `tags` |
| 402–409 | `proxy` |
| **410–421** | **`placeholders: BTreeMap<String, String>`** — "Values for the named placeholders in the provider's base URL … Substitution happens in the relay, at request time, once the account is chosen" |
| 422–431 | `credit_usd` |
| 432–437 | `extra: BTreeMap<String, Value>` — flattened, "provider-specific fields" (nothing in the rental path reads it) |

**There is no `url` and no `base_url` on `Account`.** The only per-account URL mechanism is the
`placeholders` map, which fills `{name}` tokens in the *provider's* `base_url`
(`crates/mr-core/src/placeholders.rs:131` `substitute`, applied at request time in
`crates/manarouter-relay/src/server.rs:4980`).

### 1.2 `RentalDeployment` / `RentalAccount` have no URL field either

`crates/mr-core/src/rental.rs:813` – `pub struct RentalDeployment`, fields (all `#[serde]`-mapped
onto `Provider.extra["rental"]`): `account` (815), `accounts` (817–823), `hf_token` (824–830),
`hf_secret_name` (831–839), `repo` (840), `revision` (843), `gpu` (845), `gpu_count` (848),
`weight_quant` (851), `kv_cache_dtype` (853), `max_model_len` (855), `max_num_seqs` (858),
`shutdown_cooldown_secs` (866), `mode` (869), `batch` (876), `bundle_id` (879),
`requantize` (882), `architecture` (890), `sizing` (893), `startup_flags` (897),
`extra` (899–901). **No URL field.**

`crates/mr-core/src/rental.rs:443` – `pub struct RentalAccount` carries `workspace`
(460–467) but no URL:

> "The Modal workspace the account's apps are deployed into, for example `mana`. Not a secret, and
> not a credential: it is the half of the app URL that Manarouter can know in advance. Optional
> because … a deployment built on such an account then needs an explicit `base_url`."

### 1.3 The URL is *derived*, never per account

`crates/mr-core/src/rental.rs:168` – `modal_base_url(workspace, shape)` builds
`https://<workspace>--<app-slug>-serve.modal.run` (186–189) from **one** workspace and the
deployment shape (`account_id`, repo, mode, gpu, gpu_count — `DeploymentShape`, 86–98). Its own
doc flags the shape as reverse-engineered:

> `// UNCERTAIN: the URL shape and the \`serve\` function half are reverse-engineered from Modal's`
> `// documented app naming; \`modal deploy\` prints the real URL, which is authoritative if it differs.`
> (rental.rs:176–177)

Module docs state the design limit outright:

> "A provider requires a `base_url`. A Modal account has none: each app gets its own
> `https://<workspace>--<app>-<fn>.modal.run` URL, and there is no workspace-level base URL to put
> in the field." (rental.rs:33–35)

And the inverse, which is the constraint in play:

> "A deployment — one model, reachable at a URL … is exactly what `Provider` already is … a
> deployment is **stored in `Provider.extra["rental"]`**" (rental.rs:39–45).

### 1.4 The per-account template exists, but is unwired

`crates/mr-core/src/rental.rs:205–219` defines the intended mechanism:

> "One provider with N enabled accounts cannot carry one concrete hostname: each account's app
> lives under its own workspace, so a single URL would point at one of them and serve the others'
> traffic from the wrong place. The provider therefore records the URL as a *template* naming two
> per-account placeholders — `workspace` … and `app` … and each account of the provider carries
> the two values."

```rust
pub const MULTI_ACCOUNT_RENTAL_URL_TEMPLATE: &str = "https://{workspace}--{app}-serve.modal.run"; // :219
pub const RENTAL_URL_PLACEHOLDERS: [&str; 2] = ["workspace", "app"];                              // :222
pub fn rental_account_placeholders(workspace, shape) -> Option<BTreeMap<String, String>>         // :234
```

**These three items are referenced only by unit tests** (`rental.rs:1777`, `1790`, `1795`,
`1806`, `1810`). Repo-wide grep finds no use in `mr-core` non-test code, the conductor, the relay
or the CLI. Correspondingly, the conductor builds the derived provider's accounts with **no**
placeholders:

```rust
// crates/manarouter-conductor/src/gpu_api.rs:3660-3665
for (rental, credential_id) in accounts.iter().zip(credential_ids.iter()) {
    let mut account_row = mr_core::Account::new(rental.label.clone());
    account_row.secret_ref = Some(credential_id.clone());
    account_row.max_concurrent = 1;
    provider.accounts.push(account_row);
}
```

So: **the design contemplates per-account URLs; the product does not implement them.**

### 1.5 Consequence in the relay (asymmetric with the template)

The uncommitted change surfaces a disabled workspace on the first refusal
(`crates/manarouter-relay/src/server.rs:5695–5701`), justified by the premise that the URL is
shared:

> "A disabled Modal workspace is not account-local: every account of the rental points at the SAME
> workspace URL, because the workspace is the deployment and the credential only names it.
> Retrying the siblings therefore spends a round trip each to learn the same fact."

`crates/manarouter-relay/src/server.rs:5543–5551` classifies the 404 body
(`modal_workspace_disabled`, 6679–6683) as `QuotaExhausted` with
`MODAL_WORKSPACE_DISABLED_PARK_MS = 600_000` (6659). Under the template of §1.4 this premise would
be false — a per-account URL makes a disabled workspace account-local again — so a future
implementation of the template must revisit `retry_accounts: !workspace_disabled` (5701).

## 2. How a deployment gets its own URL today

`Provider.base_url` is a required, concrete field (`model.rs:718–719`), validated only for scheme
(`model.rs:1135–1140`: must start `http://`/`https://` — braces are not rejected).

`create-deployment` (`crates/manarouter-conductor/src/gpu_api.rs:3211`, `:3454`) accepts an
explicit URL and otherwise derives one:

```rust
// gpu_api.rs:3454-3486
let base_url = match base_url_override {
    Some(url) => url,
    None => { /* account.workspace → rental::modal_base_url(...) */ }
};
```

The provider id is `DeploymentShape`-derived (`gpu_api.rs:4203–4207` →
`rental::app_slug`, `rental.rs:152–166`): `rental-<account>-<repo>-<mode>-<card>`. Two deployments
that differ in account get different provider ids, app names and URLs; the same account+repo+mode+
card is refused as a duplicate (`gpu_api.rs:3489–3498`). This is the documented model — "the same
repository on the same card can be deployed under a second account when the operator needs more
containers than one workspace will give" (`docs/25-gpu-rentals.md:127–132`).

**One provider per deployment is therefore the supported shape.** `deploy-deployment` already
publishes each account's bundle under that account's own workspace and credential
(`gpu_api.rs:2617–2695`), which is the only reason a per-account app can exist at all.

## 3. The live configuration (as found)

`/home/mana/.config/manarouter/config.json` (1.45 MB, 53 583 lines). Secret **values** were not
read or printed; only `secret_ref` *presence* is reported.

* `modal-vllm` providers: **1** (of 60 providers total).
* Provider block `config.json:48411–48511`:
  * `id` (48411): `rental-ytm-qwen3-8-27b-uncens-streaming-rtx-pro-6000`
  * `base_url` (48414): `https://trolleytor-74502--manarouter-rental-ytm-qwen3-8-27b-unce-b76d15.us-east.modal.run`
  * `note` (48480): `rental account \`ytm\` on modal`
  * `cooldown_scope` (48461): `account`; `key_strategy` (48460): `priority`; `enabled`: true
  * accounts (48422–48459), **all four sharing the one `base_url`**:

    | line | account id | label | `secret_ref` | `placeholders` |
    |---|---|---|---|---|
    | 48424 | `01a21d13-f6c5-761d-b035-34940e9fa9fa` | `outlook` | present (`rental:outlook`) | absent (empty) |
    | 48433 | `01a21d13-f6c5-761d-b035-3495fc3ba3b2` | `gmail` | present (`rental:gmail`) | absent |
    | 48442 | `01a21d13-f6c5-761d-b035-3496db7daf39` | `oze` | present (`rental:oze`) | absent |
    | 48451 | `01a21d13-f6c5-761d-b035-349787ea0e28` | `ytm` | present (`rental:ytm`) | absent |

  * `extra["rental"]` (48481–48511): `account: "ytm"`, `accounts: [outlook, gmail, oze, ytm]` all
    `enabled: true`, `repo`, `gpu`, `gpu_count: 1`, `weight_quant: "fp8"`, `kv_cache_dtype: "auto"`,
    `max_model_len: 262144`, `max_num_seqs: 6`, `mode: "streaming"`, `hf_secret_name`,
    `bundle_id`. **No URL key inside the rental object.**
* `rental_accounts` (53537–53574) — one workspace per account, four distinct workspaces:

  | line | id | workspace |
  |---|---|---|
  | 53539–53545 | `gmail` | `mana-2` (53543) |
  | 53548–53554 | `oze` | `oze-1` (53552) |
  | 53557–53563 | `ytm` | `ytm` (53561) |
  | 53566–53572 | `outlook` | `trolleytor-74502` (53570) |

**Findings.**

1. The four accounts share exactly one `base_url`, and that URL's host half is `trolleytor-74502`
   — i.e. **outlook's** workspace, not `ytm`'s, although the provider id and the rental record name
   `ytm` as the primary account. Every request from any of the four accounts is therefore dialled at
   one workspace.
2. Nothing in `rental::app_slug`/`modal_base_url` produces the recorded app half
   (`…-qwen3-8-27b-unce-b76d15`) or the `.us-east.` label: `app_slug` truncates to a 63-char app
   name with **no hash**, and `modal_base_url` emits no region subdomain (verified by recomputing
   the derivation for this exact shape). The recorded value was therefore almost certainly supplied
   as an explicit `base_url` override at `create-deployment` (or hand-edited). **How that URL was
   produced is unverified** — no `b76d15` hash appears anywhere in the repository or its history.
3. The provider's `base_url` cannot be fixed by re-recording `ytm`'s workspace: the value is
   already concrete, and `update-deployment` changes `base_url` only when the patch names one
   (`gpu_api.rs:2455–2463`).

## 4. The state database (read-only)

`/home/mana/.local/state/manarouter/state.sqlite` (85 MB, WAL mode; opened `mode=ro`):

* `account_health` — **0 rows**. The table exists (`crates/mr-core/src/store.rs:120`) and has
  read/write helpers (`store.rs:1959–2436`), but nothing in `crates/manarouter-relay/src` calls
  them: the relay holds cooldowns **in memory only**. **The DB records no park for this provider,
  or for anything else.**
* `provider_quota_state` — 72 rows, **none** for `rental-ytm-…` (only antigravity, openai-codex,
  mistral-*, vercel, cursor, …).
* `gpu_usage` — 2 rows for this provider, the newest `2026-11-28` (86.7 GPU-s, $0.073).

Live in-memory cooldowns were therefore read from the relay's own loopback endpoint
`GET http://127.0.0.1:20900/control/activity` (`crates/manarouter-relay/src/server.rs:529–565`,
`Control: activity`), sampled **2026-11-28T20:17:44+01:00** and again **20:21:27+01:00**:

| account | reason | failures | `until_ms` decoded | remaining at 20:21:27 |
|---|---|---|---|---|
| outlook | `quota_exhausted` | 1 | 2026-11-28T20:13:52+01:00 | −455 s (expired) |
| gmail | `quota_exhausted` | 1 | 2026-11-28T20:13:58+01:00 | −450 s (expired) |
| oze | `quota_exhausted` | 1 | 2026-11-28T20:14:06+01:00 | −441 s (expired) |
| ytm | — | — | no entry | — |

Reading: each of three accounts took exactly **one** refusal ≈600 s before its expiry
(20:03:52 / 20:03:58 / 20:04:06), consistent with `MODAL_WORKSPACE_DISABLED_PARK_MS`; `ytm` — the
account named first in `priority` order and in the rental record — has no entry at all, i.e. it was
never the one to be refused, or its entry was cleared. **No park is live for any of the four
accounts at 20:21:27**, so a request now will dial the disabled workspace again and re-park.
(The relay process serving this is PID 183915; the `relay.pid` file points at 895189, which is not
running.)

## 5. Two concrete ways to give each Modal app its own URL

### Way A — one provider per account (supported today, no code change)

Call `create-deployment` once per account, each time with a single-entry `accounts` list, and
optionally with `deployment.base_url` set to the URL `modal deploy` printed for that app:

```json
{"action": "create-deployment",
 "provider_id": "ignored-by-create",
 "accounts": [{"id": "outlook", "enabled": true}],
 "deployment": {"repo": "orcarouter/Qwen3.8-27B-Uncensored-FP8", "gpu": "RTX-PRO-6000",
                "gpu_count": 1, "mode": "streaming",
                "base_url": "https://trolleytor-74502--<app>-serve.modal.run"}}
```

* Evidence: single-account derivation and override at `gpu_api.rs:3454–3486`; provider creation at
  `gpu_api.rs:3629`; distinct id/app/URL per account at `gpu_api.rs:4203–4207` +
  `rental.rs:152–190`; the model is documented at `docs/25-gpu-rentals.md:127–132`.
* Result: 4 providers, e.g. `rental-outlook-…`, `rental-gmail-…`, `rental-oze-…`, `rental-ytm-…`,
  each with one account and its own `https://<workspace>--<app>-serve.modal.run`; a disabled
  workspace would then park only the account that owns it.
* Cost: the present provider must first be deleted (`delete-deployment`, `gpu_api.rs:2804`), which
  **refuses while any combo still routes through it** (`gpu_api.rs:2834–2849`); the 4 new providers
  are new routes, so combos, aliases and per-provider settings must be re-pointed. Operator action
  with quota/charge implications — not done here.

### Way B — one provider, per-account URL template (design exists, unwired)

Set the provider's `base_url` to the template and give each account its two values:

```json
"base_url": "https://{workspace}--{app}-serve.modal.run",
"accounts": [{"id": "…", "label": "outlook", "placeholders": {"workspace": "trolleytor-74502", "app": "manarouter-rental-outlook-…-serve"}}]
```

* Evidence that the *relay* would honour it: `Account.placeholders` (`model.rs:410–421`), carried
  into the snapshot (`snapshot.rs:541–546`, `1796`, `2621–2622`) and substituted at request time
  (`server.rs:4980`, via `placeholders::substitute`, `placeholders.rs:131`); values must be URL-safe
  (`placeholders.rs:88–93`); a missing value is a reported 502, not a literal brace reaching Modal
  (`server.rs:4982–4996`). Scheme validation is the only constraint on `base_url`
  (`model.rs:1135–1140`), so braces are accepted.
* Evidence that *nothing writes it*: `MULTI_ACCOUNT_RENTAL_URL_TEMPLATE`,
  `RENTAL_URL_PLACEHOLDERS` and `rental_account_placeholders` are referenced only from
  `rental.rs` tests; the conductor builds derived accounts with no placeholders
  (`gpu_api.rs:3660–3665`); no conductor or CLI code mentions `placeholders` except an unrelated
  `Default::default()` (`api.rs:2087`).
* Therefore: today this is a **hand edit of `config.json`**, preserved across later panel edits only
  because `update-provider` overlays a partial body onto the stored provider
  (`api.rs:2252–2267`) and `placeholders` serialises when non-empty (`model.rs:420`).
* Two things must change before this is honest: (a) the conductor should write the template and the
  per-account values when it builds a multi-account provider; (b) the relay's disabled-workspace
  reasoning (`server.rs:5695–5701`) must drop the "every account points at the same URL" premise.
* End-to-end behaviour of this hand-edited shape is **unverified** — it was not applied, since the
  brief forbids modifying anything.

### What is verified vs not

* Verified by reading: the absence of any per-account URL field; the existence and unwired state of
  the template; the single shared `base_url` and four distinct workspaces in the live config; the
  empty `account_health` table and the live cooldown values; the two configuration routes above.
* **Unverified:** how the recorded `…-b76d15.us-east.modal.run` URL was produced; whether the
  disabled workspace (`ac-aI9e7P1kOffwkHuOxuwg10` in the refusal body) is the same workspace as
  `trolleytor-74502`; and whether the hand-edited template of Way B works end-to-end, including
  whether `Modal` itself accepts the `serve` function half of the derived URL shape (already marked
  UNCERTAIN at `rental.rs:176–177`).

## Commands used

```sh
git -C /home/mana/Documents/seek/Router status --porcelain=v1
git -C /home/mana/Documents/seek/Router rev-parse --short HEAD
git -C /home/mana/Documents/seek/Router diff crates/manarouter-relay/src/select.rs
git -C /home/mana/Documents/seek/Router log --oneline -S 'MULTI_ACCOUNT_RENTAL_URL_TEMPLATE' -- crates/mr-core/src/rental.rs
python3 -c '<json load of ~/.config/manarouter/config.json; per-provider base_url, account ids/labels, placeholder presence, rental extra>'
python3 -c '<line-number lookup of provider id / base_url / rental_accounts / workspace lines>'
python3 - <<'PY'  # sqlite3 mode=ro
sqlite3.connect("file:/home/mana/.local/state/manarouter/state.sqlite?mode=ro", uri=True)
PY
curl -s -m 3 http://127.0.0.1:20900/control/activity -o /tmp/act.json -w '%{http_code}\n'
ss -ltnp | grep -E '20900|20901'
pgrep -af 'manarouter|mr serve'
```

No file outside this report was created or modified; no build, service restart or commit was run.
