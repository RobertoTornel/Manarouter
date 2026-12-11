# GPU lanes: Kaggle fine-tunes and Colab runtimes

> **What this page is for.** [25-gpu-rentals.md](25-gpu-rentals.md) explains *what* a rented GPU is
> for and how Manarouter sizes one. This page documents the *lane* surface — the HTTP routes behind
> the conductor routes themselves, what each wired platform can and cannot do, and which answer
> means what. These are HTTP routes on the conductor: the panel renders the rental accounts and
> deployments, not one card per lane, so drive a lane with `curl` (or whatever calls the API).

A **lane** is one external platform that can run a job. Two lanes are wired today, with different
jobs: **Kaggle** runs *fine-tunes* (a training script submitted as a notebook, collected as files,
never a live endpoint), and **Colab** exposes the operator's own Colab runtimes for *fine-tune and
custom jobs* — its serving surface is refused by design because the documented API grants no public
ingress to an API-created runtime (§3b). Modal does not need a lane in this sense — it is the target
of the `modal-vllm` dialect and the rental deployment path, documented in
[25-gpu-rentals.md](25-gpu-rentals.md) §4. Saturn Cloud, molab and Cerebrium were wired as lanes
earlier; all three, with their modules and routes, have been removed (§9).

There is no shared abstraction over platforms. They disagree about almost everything that matters
(batch versus interactive, REST versus JSON-RPC/MCP, one token versus two credentials, hours quota versus
per-second billing), and a lowest-common-denominator interface would have to lie about at least one
of them. What *is* shared is a small vocabulary in `mr-core/src/lane/mod.rs` — `LaneKind`,
`LaneFacts`, `LaneShape`, `Inbound`, `Submission`, `Credential`, `plan_lane` — and the shape of the
answers: every route returns bare JSON on success and an
`{"error": {"code", "message", "details"}}` envelope on failure, produced by the single `error_body`
helper the rest of the API uses.

Everything below is on the **conductor** (`:20901`), not the relay. None of these routes touch a
request path.

---

## 1. The rule every lane follows

**A lane that cannot work says so, with a reason.** `ready: false` plus the reason is an answer; a
`501 Not Implemented` or a bare `404` is indistinguishable from a broken deployment, so neither is
used for "this platform is not configured". The same rule runs through the whole page:

| situation | what the route says |
|---|---|
| no credential attached | `ready: false`, the missing piece named |
| credential attached but the platform rejects it | `ready: false` and the platform's own text |
| platform unreachable | a `502`/`504` envelope naming the host, never a silent empty success |
| lane is usable | `ready: true` and the per-account detail |
| a route exists but this platform cannot do that thing | **there is no route** — see §2 |

The last row is the one worth stating twice: a lane reports what it learned, not what would be
convenient.

**Authentication.** These routes are guarded exactly like the rest of the admin API: the conductor's
own source/origin/authentication middleware, in the order `source → origin → authentication`
(`api.rs`). They are not separately authenticated and they are not exempt. The conductor binds to
loopback for local use; exposing the panel publicly is a decision about the whole admin API, not
about these routes.

**Secrets.** No lane writes a credential to `config.json`, and no route returns one. Kaggle reads the
operator's `KGAT_…` API token from the encrypted vault at submit time, through the kaggle rental
account's `secret_ref` (default `rental:<account id>`, §7); the token is only ever placed in the
`Authorization` header of the MCP call and is never logged, returned or stored in a run record. Colab
reads its OAuth grant the same way, from the vault id `colab:oauth` — written by the panel's Add
account window (platform `colab`) through `POST /api/gpu/apply`, §3b. The removed lanes' own `lane:`
vault namespace went with them (§9).

---

## 2. What Kaggle can actually do

Kaggle is batch-only: the platform cannot hold an inbound endpoint open for a router to call, so the
work has to be submitted and collected.

| property | Kaggle |
|---|---|
| wire | hosted MCP API (`https://www.kaggle.com/mcp`), one JSON-RPC call per message [27-kaggle-mcp.md](27-kaggle-mcp.md) |
| workload | **fine-tune only** — a job is a training script plus dataset sources, submitted as a notebook |
| interactive endpoint | **no** (batch only) |
| lifetime cap | 12 h session cap, lane-enforced at 43 200 s (§3); TPU sessions ≈9 h — *published only* |
| quota | read live from `get_accelerator_quota` through `GET …/kaggle/quota`; never hardcoded (§3) |
| credential | a `KGAT_…` API token in the vault, under the kaggle rental account's `secret_ref` (§7) |
| routes | 6 |
| on-demand creation | no |

Kaggle's numbers are the ones this page has had to sort into *verified* and *published*; §3 records
which is which and why.

One consequence that shapes the code: **Kaggle cannot be an upstream.** There is no socket to send
`/v1/chat/completions` to, so the lane submits kernels and reports their state; it never appears in a
combo. The module says "batch only" in its own doc comment for this reason, and `plan_lane` refuses
synchronous traffic against it rather than queueing a request nobody can answer.

---

## 3. Kaggle — fine-tune lane over the hosted MCP API

`kaggle` is a fine-tune lane. It speaks the hosted MCP API at `https://www.kaggle.com/mcp` directly
(JSON-RPC over HTTPS, replies as SSE), so there is no CLI and no host-side binary to keep healthy.
The lane submits a fine-tune job as a Kaggle notebook (`save_notebook`, run-all) and reports its
state through the session-status tools.

| method | path | what it does |
|---|---|---|
| `GET` | `/api/gpu/lanes/kaggle/status` | lane readiness from the vault and attached accounts — no network |
| `POST` | `/api/gpu/lanes/kaggle/run` | submit one fine-tune job and record it |
| `GET` | `/api/gpu/lanes/kaggle/run/{run_id}` | one run's state (polls Kaggle) |
| `POST` | `/api/gpu/lanes/kaggle/run/{run_id}/cancel` | cancel the session; `409 session_id_unknown` before the first poll |
| `GET` | `/api/gpu/lanes/kaggle/runs` | every run this process knows about |
| `GET` | `/api/gpu/lanes/kaggle/quota?account=` | live `get_accelerator_quota` for one account — the only network probe, free |
| `POST` | `/api/gpu/lanes/kaggle/kernels/delete` | delete one notebook by `owner/kernel-slug` — the only route that leaves MCP, and the only one that frees a stuck GPU slot |

**Delete a kernel** (`POST /api/gpu/lanes/kaggle/kernels/delete`, body `{"account", "ref"}`) is
the one route here that does not speak MCP, and it exists because nothing in MCP can do this job.

A queued accelerator kernel occupies one of the account's **two** concurrent batch GPU sessions, and
Kaggle offers no way to release it through the MCP surface: the server exposes no delete tool at all,
and `cancel_notebook_session` — the one tool that stops a session — answers
`Permission 'kernelSessions.cancel' was denied` for this credential. Two kernels stuck in the queue
therefore refuse every later accelerator submission with `Maximum batch GPU session count of 2
reached`, and the lane cannot recover on its own: it can fill the cap but never drain it. The
`kaggle` CLI can (`kernels delete <ref> -y`, which calls `kernels.KernelsApiService/DeleteKernel`),
so the route shells out to it.

Three properties make it safe to expose:

- **The token decides the identity, not the ref.** The delete runs under the *account's* vault token,
  passed as `KAGGLE_API_TOKEN` and never as an argument, so it cannot act as whoever happens to be
  logged in on the host. Measured: `maitwo/cli-free-probe3` is refused with a 403 under
  `fornite200009` and deleted when the account is `gmail-colab` — the account is the credential, and
  the ref's owner is only the notebook's name.
- **The child environment is built, not inherited.** `env_clear` plus exactly
  `KAGGLE_CONFIG_DIR`/`KAGGLE_API_TOKEN`/`HOME`; `HOME` points at a scratch directory under the
  config dir, because the CLI prefers an on-disk `~/.kaggle/access_token` over the environment and
  on a host with two accounts that file belongs to the wrong one.
- **The row is scrubbed.** The CLI's own output is the row's `output_tail`/`error_tail`, and it goes
  through the same `scrub_secret` the Hugging Face probe uses before it reaches a response, because
  `--debug` dumps the child's environment and a token that reaches a response reaches a log.

The binary is looked for on `PATH` first and then at `$HOME/.local/bin/kaggle`, because the supported
install puts it there while the systemd unit's `PATH` need not include it; with neither present the
route answers `400 kaggle_cli_unavailable` naming both locations and what to install, rather than
failing obscurely at spawn time.

**Status** answers `{lane, kind, ready, credential_configured, accounts, transport, job_contract,
tools, sources, notes}`. `kind` is `"fine-tune"` — the lane has no prompt/completion surface, and the
field is what stops a client from rendering it as one. `ready` means a credential is configured
**and** at least one kaggle rental account is attached; the route never contacts Kaggle, so
`ready:true` says nothing about the token being accepted. `job_contract` names what a job requires
(username, script, dataset_sources, model); `sources` carries the documentation URLs the lane's
facts came from; `notes` is the headline fact (batch-only, session caps).

**Run** takes a fine-tune spec:

```json
{ "account": "kaggle-main", "username": "your-kaggle-name", "model": "org/model",
  "script": "...training script...", "dataset_sources": ["owner/dataset"],
  "accelerator": "NvidiaTeslaT4", "deadline_secs": 3600 }
```

- `username` is required: Kaggle's MCP cannot discover the caller's own username, and the notebook
  slug must be the full `{username}/{kernel-slug}`. A bare slug is refused before any network call.
- `dataset_sources` must carry at least one entry — a fine-tune without data is refused before send.

- `deadline_secs` is optional and capped at **43 200** — the lane's own 12 h bound, safe whatever
  Kaggle's session figure turns out to be (§3). Over the cap is a `400`
  `deadline_exceeds_cap` with `details: [{"max_allowed": 43200}]` — the caller is told the limit
  rather than having it silently clamped.
- The lane translates the spec into a `save_notebook` MCP call (arguments nested under `request`,
  per the live probed schemas) and returns `{run_id, slug, state: "submitted", …}`. The token
  never appears in any logged string; a transport failure is a `502 kaggle_transport` naming the
  host, and an HTTP-200 `isError` reply whose text is `Unauthenticated` is a
  `401 kaggle_unauthenticated` — never a stored run.

- **Live test (2026-12-02)**: a CPU smoke job (`maitwo/ft-mr-smoke-b`, no accelerator, dataset
  `uciml/iris`, a script that writes one marker file) was submitted through the lane and
  **accepted** by Kaggle — `save_notebook` returned success and the run was recorded. Two wire
  facts had to be fixed first: the live `tools/list` schema spells every value
  `<name>Nullable` beside a `has<Name>` flag (the flat `{"slug": ...}` form is what Kaggle
  answered with the generic `An error occurred invoking 'save_notebook'.`), and the
  execution-type enum member is `SaveAndRunAll` (`batch` is not a member). The job's
  `dataset_sources` are sent as `datasetDataSourcesSetter`; the pre-fix request built
  `modelDataSourcesSetter: []` and never mounted the data at all.
- **Live limitation (same test)**: polling the run is refused by Kaggle with
  `Permission 'kernels.get' was denied` — for this credential and, observed directly, for an
  anonymous call to `get_notebook_info` as well. Submission works; the read-back tools
  (`get_notebook_session_status`, `get_notebook_info`) are denied upstream. That is a
  credential-scope or account-class fact on Kaggle's side (the token demonstrably passes auth —
  `get_accelerator_quota` answers live with the same bearer), not a shape the lane can fix; it
  is recorded here because a run that cannot be polled is a run the panel cannot report past
  `submitted`. Cancelling before the first successful poll is refused by design
  (`session_id_unknown`).

**Run status** checks the deadline *before* asking Kaggle: a run that has outlived its window is
marked expired and answers `504 kaggle_deadline_exceeded`, because the kernel's own state can lag by
minutes and "still running" would be wrong in the direction that costs quota.

**Errors**: `400 deadline_exceeds_cap`, `400 kaggle_credential_missing`, `401 kaggle_unauthenticated`,
`502 kaggle_transport`, `502 kaggle_api_error`,
`504 kaggle_deadline_exceeded`, `404 run_not_found`, `500 internal_error`.

`run_not_found` matters. A run id this process never registered is the caller's mistake, and
answering `502` for it told the operator Kaggle was broken. The registry is per-process: a conductor
restart forgets run ids, which is the correct behaviour for a run whose temporary directory is gone.

### What we verified, what we could not

The lane's numbers are easy to state as fact, and not all of them were verified. So the split is
written down here rather than left to be re-derived from the code comments.

**Verified first-hand.**

- The `43 200` cap is the **lane's own** refusal, not a measurement of Kaggle: `MAX_DEADLINE_SECS =
  43_200` in `lane_kaggle.rs`, with a test that a 50 000 s deadline is refused before anything is
  spawned. It stays a safe bound whatever Kaggle's session length is today, because it is never
  larger than the published 12 h session.
- The account budget, read on 2026-11-12 through Kaggle's own MCP tool `get_accelerator_quota`
  ([27-kaggle-mcp.md](27-kaggle-mcp.md) §4) with a `KGAT_...` API token, returned
  `"total_time_allowed":"108000s"` — 30 h — for `gpu_quota` **and** for `tpu_quota`, with
  `"time_used":"0s"`, `"time_reserved":"0s"` and `"quota_refresh_time":"2026-11-14T00:00:00Z"`. That
  is one recorded call, not re-read for this note. It is an account-level "total allowed" figure that
  refreshes on a stated date; the reply does not say the period is a week.

**Published or secondary — not verified here.**

- 12 h CPU/GPU sessions, ~30 GPU h/week, ~9 h TPU sessions, ~20 TPU h/week. These are the figures the
  lane's own `FACTS` records against `https://www.kaggle.com/docs/efficient-gpu-usage`,
  `https://www.kaggle.com/docs/notebooks#technical-specifications` and
  `https://www.kaggle.com/docs/tpu` (`mr-core/src/lane/kaggle.rs`), and the ones the community
  notebook `ARahim3/kaggle-tpu-lab` restates (secondary, reviewed in
  [27-kaggle-mcp.md](27-kaggle-mcp.md) §9).
- `https://www.kaggle.com/docs/tpu` could not be quoted first-hand: it is client-rendered, and a
  fetch of it measured earlier returned an HTTP 200 shell of about 5.5 KB whose text contains no
  occurrence of "hour".
- So the API's 30 h for TPU and the published ~20 TPU h/week **disagree**, and this page does not
  resolve which is current.

**The rule that follows: never hardcode a ceiling.** Any route that reports a budget reads
`total_time_allowed` and `time_used` from `get_accelerator_quota` at submission time and reports the
refresh instant beside them — the plan, the accelerator family and the week's state all move the
budget, and a hardcoded number is wrong in the direction that burns the operator's quota. The lane
does not read it today (its status route reports no quota, §3); this is the rule a session-based route
would have to follow. The 12 h figure survives only where it is a *refusal bound* (`deadline_secs`),
not where it is a claim about what the platform allows.

---

## 3b. Colab — the operator's own runtimes

`colab` is a lane over the **consumer** Colab API (`colaboratory.googleapis.com`,
`v1beta` runtimes / `v1` operations — not Colab Enterprise). It does not rent anything and never
creates a runtime on its own: creation and deletion are operator-explicit calls that spend Colab
compute units, and every such route is a pass-through of one explicit operator request.

| method | path | what it does |
|---|---|---|
| `GET` | `/api/gpu/lanes/colab` | lane status: OAuth state, billing model, capabilities, workloads — no network |
| `GET` | `/api/gpu/lanes/colab/specs` | `GET /v1beta/runtimespecs` — the availability endpoint, discovered never hardcoded |
| `GET` | `/api/gpu/lanes/colab/runtimes` | list runtimes (connectionInfo reduced to `connected`) |
| `POST` | `/api/gpu/lanes/colab/runtimes` | create a runtime — **operator-explicit, spends compute units** |
| `GET`/`DELETE` | `/api/gpu/lanes/colab/runtimes/{id}` | one runtime / delete it (**spends nothing, frees capacity**) |
| `GET` | `/api/gpu/lanes/colab/subscription` | the plan verbatim (FREE / PRO / PRO_PLUS) |
| `GET` | `/api/gpu/lanes/colab/operations/{name}[/wait]` | LRO polling; wait timeout bounded 1–30 s |
| `POST`/`GET` | `/api/gpu/lanes/colab/sessions` | submit and list *jobs* (finetune / custom) against a connected runtime |
| `GET`/`DELETE` | `/api/gpu/lanes/colab/sessions/{id}` | one job / forget it (best-effort kernel interrupt) |
| `GET` | `/api/gpu/lanes/colab/sessions/{id}/wait` | terminal-state report |
| `POST`/`DELETE` | `/api/gpu/lanes/colab/login` | start / abandon a browser sign-in (body may carry `quota_project`) |
| `GET` | `/api/gpu/lanes/colab/login/status?session_id=…` | poll a sign-in without blocking: `pending` / `done` / `error` / `unknown` |
| `POST` | `/api/gpu/lanes/colab/login/complete` | finish a sign-in, store the grant at `colab:oauth` (blocks until the browser returns) |
| `GET`/`POST` | `/api/gpu/lanes/colab/serving` | **refused: `501 serving_unavailable`** |

**The serving refusal is a physical impossibility, not an unimplemented feature.** The documented
consumer API exposes no public ingress for a runtime the API created — `connectionInfo` carries a
short-lived proxy token for the operator's own session, not a routable endpoint. The refusal names
the reason (`no_documented_ingress`) and what would change it, and stays refused until a documented
ingress exists. This is the same “a lane reports what it learned, not what would be convenient”
rule that keeps Kaggle out of combos (§2).

**Jobs** run on a runtime the operator created and connected: the lane requires `connectionInfo`,
uploads the script through the documented Jupyter REST surface, executes it in a kernel and collects
the named output files. A `finetune` job carries a fine-tune recipe id; a `custom` job carries the
script and output paths directly. The proxy token is refreshed from a fresh runtime read when it
expires and is never rendered outside the upstream call.

**Credential.** One vault document at `colab:oauth`: `{client_id?, client_secret?, refresh_token?,
access_token, expires_at?, scopes}`. `access_token` is required; `expires_at` is epoch
milliseconds; `scopes`, when non-empty, is a list of scope URLs. Write calls (runtime create/delete)
require the full `https://www.googleapis.com/auth/colaboratory` scope when scopes are asserted — a
read-only grant is refused for them before any network call. There is no CU-balance endpoint; the
lane reports `compute_units_remaining: "unknown"` rather than inventing a number.

**Writing the grant: the panel, not a hand-edited vault.** `colab` is a rental platform
(`mr_core::rental::RentalPlatform::Colab`), so the grant is recorded the same way every other
platform credential is: the **Add account** window on `#/gpu-rentals`, choosing platform
`Colab` and filling in the OAuth grant fields. That posts `POST /api/gpu/apply` with action
`create-account` and an `account.oauth_grant` object; the conductor validates it and writes it to
`colab:oauth` in the same vault transaction as the account record, so a refused request leaves no
orphaned secret. The response carries only the lane's verdict — `state`, `scopes`,
`can_refresh`, the credential id and its fingerprint — and **never the token**, and the window
shows that verdict, so "recorded" cannot read as "ready" when it is not.

By hand, the same write is one action:

```json
{"action": "create-account", "account": {"id": "colab-main", "platform": "colab",
  "plan": "free", "oauth_grant": {"access_token": "…", "refresh_token": "…",
  "scopes": ["https://www.googleapis.com/auth/colaboratory",
             "https://www.googleapis.com/auth/colaboratory.readonly"]}}}
```

**Signing in with the browser instead of pasting a grant.** The same credential can be minted
rather than pasted: `POST /api/gpu/lanes/colab/login` opens the Google consent page and returns a
`session_id`; `GET /api/gpu/lanes/colab/login/status?session_id=…` polls it (`pending` /
`done` / `error` / `unknown`), and `POST /api/gpu/lanes/colab/login/complete` blocks until the
browser comes back and stores the grant at `colab:oauth` — the same document the paste path
writes. The completion answer carries the account (id, label, email), a `suggested_account_id`
for the panel's Add-account form (the email local-part, sanitized), and `quota_project`: the
Cloud project the grant bills against. When none was supplied, the grant records Google's
published colab-cli project — which a third-party client is **not allowed to bill against**, so
the first lane call may be refused with `403 colab_quota_project_denied`. Pass a project you own
as `quota_project` in the `login` body (or the `complete` body) to record it in the stored grant
and avoid that refusal.
The grant is refused at the door without an `access_token`; every other field is optional. Because
a grant expires, an account may be re-created with the same id and a fresh grant, which overwrites
`colab:oauth` — that is how the credential is rotated.

---

## 4. The panel surface

The rental page (`#/gpu-rentals`) is two tables: the deployments and the accounts. It reads
`GET /api/gpu/rentals` and nothing else — no per-lane card, and no lane status route. The lane
routes below are conductor API surface: drive them with `curl`, the `mr` CLI, or a script.

The lane workbench that drew one card per platform (the Kaggle submit form and runs table, the
Colab oauth/billing/runtimes/sessions card, the launch-plan preview) was removed from the panel,
because a card that cannot run the job it describes is a page of prose. `#/gpu-jobs` was retired
into `#/gpu-rentals` at the same time and now redirects there.

What the page does keep is the part an operator acts on: the deployment rows carry `Deploy now`,
`Stop`, `Restart`, `Edit` and `Delete`, and the account rows carry `Edit`, `Delete` and a
`Deploy` shortcut that opens the window with that account preselected. Both windows report the
conductor's own words — a refusal is quoted, never paraphrased into a verdict. The conductor's
`deployment-logs` action has **no** button here, so reading an app's logs is a `curl` against
`POST /api/gpu/apply` with `{"action": "deployment-logs", "provider_id": …}`, optionally `tail`.

Where a lane reports `warnings`, `GET /api/gpu/lanes/...` returns them and blocks nothing; a lane
driven from a script sees the same list. Kaggle carries its one-account constraint in `notes`
rather than as an objection to the configuration (§5).

---

## 5. Policy is a warning, never a block

One platform states terms that a multi-account deployment strains: Kaggle's terms allow one active
account per person, and its own-use clause forbids serving third parties.

The operator's ruling is that Manarouter is a gateway deployed for several people, one account each,
and that these findings must be **visible and non-blocking**. A finding travels as a `Warning`
(`code`, `message`, and — where the platform states a clause — that `clause` with its `source` URL
next to it), so the person who owns the account decides. `Warning` and `Refusal` are separate lists
in `mr-core/src/lane/mod.rs`: a warning never becomes the reason a request is refused.

Nothing in the lane code turns a policy finding into a refusal. The refusals that exist are
mechanical: no account attached (`no_account`), synchronous traffic aimed at a batch-only lane
(`lane_is_batch_only`), and — in the shared vocabulary — traffic aimed at an owner-only lane
(`lane_is_owner_only`).

That split — `Warning` with a citation versus `Refusal` for an impossibility — is settled policy
across the project, documented in [25-gpu-rentals.md](25-gpu-rentals.md) and in the lane module's
own doc comments.

---

## 6. Testing a lane without a platform account

- The lane is tested at two layers: `mr-core/src/lane/kaggle.rs` carries 25 wire tests (SSE and
  bare-JSON parsing, `Unauthenticated` classification, argument nesting, every request builder,
  slug/owner refusal, status mapping, fine-tune validation) and
  `crates/manarouter-conductor/src/lane_kaggle.rs` carries 21 route tests (deadline cap and 504,
  404 unknown run, credential errors, cancel-before-poll 409, token-never-in-messages). The route
  tests build a router from `AppState::for_test` and drive it with `tower::ServiceExt::oneshot`;
  none of them needs a network. The Colab lane adds 25 offline tests of its own
  (`colab_api.rs`).
- A real fine-tune submission is the only proof that Kaggle accepts one, and it costs quota and posts a
  notebook to the operator's account — which is why the sweep stops short of it (§8).
- A real attach is the only way to test a real platform. `scripts/test-relay.sh` exists for the
  *relay*, not for these routes; there is no scripted harness for a lane.

---

## 7. A real run: what the operator supplies

A kaggle rental account in `config.json` (`platform: "kaggle"`) names the vault entry that holds the
credential: `secret_ref`, or the conventional `rental:<account id>` when it is absent. The value is
the `KGAT_…` API token from kaggle.com → Settings → API — a different credential from the legacy
username+key pair, which `mr-core/src/lane/kaggle.rs` records and says not to treat as a spelling of
the same thing.

`GET …/kaggle/status` reports `credential_configured` and the attached accounts without contacting
Kaggle. `ready:true` means a credential and an account, not that the token is accepted — the first
real MCP call decides that, and a rejected token surfaces as `401 kaggle_unauthenticated` on the run
route (§3). A fine-tune job also needs the Kaggle username in the spec, because the API cannot
discover it (§3). Kaggle's one-active-account rule is policy, and the lane does not enforce it
(§5).

Store the token only through the vault (`mr account add` flow or the panel's rental-account form);
never paste it into a shell history, a process argument, or a generated file.

---

## 8. The end-to-end sweep

`scripts/gpu-lanes-e2e.py` asks every lane for its status and reads the GPU catalogue and the
deployment list. It exits non-zero unless every lane is ready, so it can be used as the acceptance
check for "the GPU lane works":

```bash
scripts/gpu-lanes-e2e.py                 # human-readable table
scripts/gpu-lanes-e2e.py --json          # machine-readable summary
scripts/gpu-lanes-e2e.py --base-url http://127.0.0.1:20998   # a test conductor
```

`MANAROUTER_ADMIN` sets the base URL when `--base-url` is absent. The sweep starts nothing and spends
nothing. There is no attach or per-lane probe route left, so it cannot make a lane ready; the ladder
is `GET /api/gpu/catalog` → `POST /api/gpu/probe` → `GET …/{lane}/status` → the real run, and a green
sweep stops after the status rung. It proves the lane's prerequisites are present, not that a GPU is
serving tokens.

**What has to exist before a sweep can be green.**

| lane | what to attach | where it comes from |
|---|---|---|
| Kaggle | a kaggle rental account whose `secret_ref` vault entry holds the `KGAT_…` API token | kaggle.com → Settings → API; one active account only (§3) |

Attach the account, store the token in the vault, then re-run `scripts/gpu-lanes-e2e.py`.

**The last recorded sweep** was run on 2026-11-12 against the production conductor, when four lanes
existed. Every route answered 200 and every lane was red for the one honest reason — no credential on
that host. Three of those rows (molab, saturn, cerebrium) are history now: the lanes were removed, so
a current sweep reports a single Kaggle row. Nothing in the router caused the failures then, and
nothing in the router can clear them without an account.

---

## 9. The lanes that were removed

Saturn Cloud, molab and Cerebrium were wired as lanes, each with its own conductor module, routes,
vault entry (`lane:<platform>:<account>`), panel card and attach form. They have been deleted, along
with the shared lane-vault helper and the Cerebrium GPU artefact module; `GET /api/lanes` and the GPU
catalogue describe Modal, Kaggle and Colab. `LaneKind` keeps `Kaggle = 2` rather than renumbering,
because the discriminants are documented as stable and `1` was Cerebrium's; `Colab = 3` is the next
free number. This page no longer documents those removed platforms; the research notes under
`docs/research/` keep the record of why they were tried, marked as history.

`mr_core::lane::colab::FACTS` is Colab's descriptor, alongside the Modal and Kaggle ones. Colab has
no live quota fetcher — the consumer API exposes no read of the compute-unit balance — so its
`quota` rules are the two things the platform does state (compute units, and that only an explicit
operator action creates a runtime) and the lane reports `compute_units_remaining: "unknown"` rather
than a number. `LaneKind::Colab` is also in the GPU catalogue as a platform row with no cards and no
`plan_limits`: Colab is picked by runtime spec, discovered at `GET /v1beta/runtimespecs`, and bills
CUs, not a monthly dollar plan.

---

## See also

- [25-gpu-rentals.md](25-gpu-rentals.md) — deployments, sizing, the launch plan and the schedule.
- [research/ARCHITECTURE-gpu-rentals.md](research/ARCHITECTURE-gpu-rentals.md) — the frozen interface.
- [research/modal-platform.md](research/modal-platform.md) — verified platform facts, plans, limits.
- [18-api-reference.md](18-api-reference.md) — the rest of the admin API and its envelopes.
- [23-implementation-status.md](23-implementation-status.md) — what is implemented versus intended.
