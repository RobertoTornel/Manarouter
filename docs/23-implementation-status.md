# 23 — Implementation status

This file exists because a specification that reads as finished while the code is not is worse than
no specification. Everything below is checked against the tree, and the command that checks it is
given so you can re-run it.

> **Status note (2026-10-20):** this document retains earlier implementation-history sections below;
> they are not a comprehensive audit of every Round 2 item. The checks for this close-out passed:
> workspace tests (1 172 passed, 1 ignored), the release-profile test run, `cargo fmt --all -- --check`,
> strict workspace Clippy, strict Clippy and tests in `tools/mock-upstream` and `tools/bench`, the
> panel Node tests, the secret scan, the isolated installer test, and the isolated
> relay/conductor/mock-upstream smoke. The store schema is at **v4**: `key_usage` and
> `provider_quota_state` (v2), `usage_tokens` (v3) and `key_usage_bytes` (v4) are present and
> tested. All four are now **written on the request path**, not merely present: the relay records
> the provider's cache-read/cache-write split and the generation window into `usage_tokens` in the
> same transaction as the ledger row, so tokens per second is a stored fact rather than a number
> derived after the fact. The v4 migration is additive — a side table for the byte counts the relay measures — and
> is idempotent, so a crash-and-retry of the migration cannot fail.
> **D2 is now implemented**: the relay admits a request against the key's caps before any upstream
> side effect and settles it afterwards, in `crates/manarouter-relay/src/quota.rs` — a refused request
> is HTTP 429 and writes nothing, and a token cap can be overshot by the request that crosses it
> because the completion size is not knowable in advance.
> **D4 is now implemented**: proxy egress is on the request path (`crates/manarouter-relay/src/egress.rs`),
> each proxy has its own connection pool so a proxied request can never be served on a direct
> connection, and a tunnel that fails ends the request with HTTP 502 `proxy_error` — no direct
> fallback, no reroute to another provider.
> **D3 is implemented**: a request whose modality the selected route cannot carry is retried against
> the configured `routing.defaults` entry, as a complete reroute against the same pinned snapshot,
> with a budget of one fallback (a target that also lacks the modality, or names no known model, fails
> with HTTP 501). Every modality is **on by default**: a model that declares no `input_modalities`
> is tried anyway, and an upstream rejection — not a router guess — is what fails the modality. The
> refusal is **learned** for the life of the relay process: later requests skip or fall back, the
> model listing stops advertising the modality, and a clean error names the model and modality. Only
> an explicit operator declaration turns a modality off.
> **The hedged race runner is implemented**: a combo with `hedge.enabled` dispatches every
> participant at once, `hedge_decide` is called from the request path, and the
> highest-priority participant that answers inside the eligibility window is committed while the
> losers are dropped. **The winner's recovery is implemented too**: the relay wraps the committed
> winner's body (`crates/manarouter-relay/src/recovery.rs`), so a death after the commit is
> recovered from a participant that passed the eligibility gate — silently before any byte reached
> the client, with the `manarouter.retry` boundary after, and never after a tool-call delta. All
> four `WinnerFailMode`s are implemented: `pick-highest-passed` is the default and re-dispatches
> nothing, `pick-highest-passed-different-provider` reuses the same passed participants filtered to
> another provider, and `rerun-excluding` and `stable-fallback` issue new upstream work only when the
> winner actually fails, bounded by `max_rounds` (or one round for `stable-fallback`).
> `tools/bench` measures the relay's own added latency; the hedge's own overhead — one extra
> upstream request per participant — is not measured separately.
> Re-run before release and inspect `git status`.


## 1. What runs

| Component | State | Evidence / limitation |
|---|---|---|
| `mr-core` — config, snapshot compiler, vault, usage store, OAuth | **Substantial, not complete** | Codex, Copilot, Antigravity, and Cursor OAuth authorization/token exchange/refresh/identity code is wired (Cursor is the browser-completion shape: a PKCE-bound poll, no redirect and no code); Antigravity IDE client details remain reverse-engineered and unverified. |
| `mr-dialects` — OpenAI, Anthropic, Responses, Google, Command Code translation | **Reachable, test coverage uneven** | Relay dispatches request and response translation per selected step. The Responses implementation now covers the arms that are only reachable in combination — reasoning replay, a mid-conversation system turn keeping its place, the encrypted-reasoning include, a dropped output cap, and a truncated stream closed with an error — and the relay drives it through a per-stream `responses::Translator`; the other dialects are better covered than it is. `docs/24-provider-dialects.md` documents the twelve dialects, including `google-ai-studio`, whose thinking fragment is level-only because the public API refuses a level and a budget together. `ClaudeCli` is the twelfth and newest member (dialect 11): Anthropic Messages presented as the Claude Code CLI presents it, so an Anthropic client's `system` field is rewritten to open with the CLI identity sentence and the request carries `anthropic-beta: claude-code-20250219,oauth-2025-04-20`, `x-app: cli` and a `claude-cli/<version>` user agent. `Zcode` is dialect 10 (added by the merged PR 15): it is Anthropic Messages on the ZCode app's plan surface, so an Anthropic client passes through and an OpenAI client is translated through the same `anthropic` arms every other Anthropic-shaped upstream uses (`crates/mr-dialects/src/lib.rs:210-211`, `:294-295`, `:348-350`). Its attribution headers are the part that is not Anthropic: the relay mints them per attempt (`zcode_attribution_headers`, `crates/manarouter-relay/src/server.rs:4159`) so that every try carries a fresh request and trace id, keeps the operator's own `anthropic-version` when one was pinned, and reuses the client's conversation marker as `x-session-id` when it sent one rather than minting an unrelated id. |
| `manarouter-relay` — HTTP API, auth, snapshot, account selection, translation | **Runs; the hedged race runs and the winner's recovery works** | Startup, flag/config precedence, listener bind selection and the 2 s `config.json` reload poller live in `crates/manarouter-relay/src/startup.rs` (declared at `crates/manarouter-relay/src/lib.rs:54`; 17 tests). The step loop and the race share one attempt implementation (`attempt_step` in `crates/manarouter-relay/src/server.rs`), so the sequential and concurrent paths cannot drift; `hedge_decide` decides the race and the losers are dropped when a winner is committed; the participants that passed the race are kept for the recovery to use. Winner recovery is implemented in `crates/manarouter-relay/src/recovery.rs` (`pick-highest-passed`, the default): the winner's body is watched, and a failure is recovered from the highest-priority participant that passed — silently before any byte reached the client, with the `manarouter.retry` boundary after, refused after a tool-call delta. All four `WinnerFailMode`s are implemented: `pick-highest-passed` and `pick-highest-passed-different-provider` reuse the participants that passed the race, while `rerun-excluding` and `stable-fallback` issue new upstream work only when the winner actually fails, bounded by `max_rounds` (one round for `stable-fallback`). Priority combos with `hedge.enabled` now remember the successful provider/model for a configurable inactivity window (default 1800s), combo-wide across callers; the preference is process-local and rechecked against current eligibility on each request. Client-key scan exits at first match (a deliberate latency tradeoff that reveals configured match position to a local timing observer). |
| `manarouter-conductor` — auth, API, state, serving, provider quota refresh | **Partial** | `/api/quota` returns cached provider/account quota snapshots and declares refresh routes. Provider-specific OAuth refresh is reported unsupported. `GET /api/usage` serves the per-request usage ledger with the provider's prompt/completion counts, its cache-read and cache-write split, the generation window and a derived tokens-per-second figure (an em dash, never a zero, when the provider reported no timing); where the provider reported no counts the router's estimate is used and the row says so, and that estimate is computed in the panel process, never on the relay's request path. Every authenticated request is recorded, not only those made with a capped key. The older per-account `usage` table is still never written. `mr-core` carries a configurable candidate-endpoint walk for the generic OpenAI-compatible reader (`quotaProbe`, `crates/mr-core/src/quota/probe.rs`), tested against a scripted transport, and this crate now reaches it: `reports_quota` counts a generic account when it declares a `quotaEndpoint` **or** when a walk would really run for it (`probe::walk_configured` — section enabled with a non-empty list), `refresh_all` filters on the same predicate, and `fetch_and_store` places the configured section in the fetch context, so the configured list rather than only the built-in one is what a refresh walks. An account-declared list is still read where it lives, in account metadata, and refused there if it is malformed. The panel edits the section under Settings → Quota probing, and an account card names the candidate that answered. No live/provider refresh was exercised in this audit. |
| `mr-cli` | **Partial** | Account/provider/combo/key/model families dispatch; `mr key rotate` is supported; `mr doctor` performs read-only config, vault metadata, snapshot freshness, and listener exposure checks; it fails if no enabled client key is present while relay bind is not confirmed loopback-only. `mr doctor --live [MODEL]` adds one real request against the running relay, and is the one exception to read-only: it creates a throwaway client key, sends `GET /v1/models`, optionally one 8-token completion, and removes the key on every exit path without ever printing it. `mr migrate omniroute` imports OAuth grants (by one refresh) and API keys (copied to the vault), model lists, effort-variant aliases and reference-defined OpenAI-compatible nodes — dry run by default, `--apply` to write, reading a copy of the reference database. `mr serve` runs both service binaries as child processes for a foreground session (`crates/mr-cli/src/serve.rs`, 6 tests, committed as `65f543d`; one Ctrl-C stops both, either child exiting stops the other, and the failure message names the child and its status — `mr serve` itself exits 1, it does not forward the child's code); `config` and `vault` remain unimplemented (`crates/mr-cli/src/config.rs:46`, `crates/mr-cli/src/vault.rs:24`). `mr raw send <provider> <path>` sends one fully custom HTTP request to a provider base URL (any method, path, `--header` repeatable, body via `--body`/`--body-file`/`--body-stdin`),
  with the credential taken from the vault rather than typed, non-2xx exiting 1 with the body still printed (`crates/mr-cli/src/raw.rs`, 9 tests); it is verified end-to-end against a local echo server, not against a live vendor. |
| `panel/` | **Implemented; critical browser workflow verified** | Firefox E2E covers panel login, client-key creation, and rotation against an isolated mock API; other routes remain unverified. The Combos nav entry also carries a live view fed by `GET /api/activity`, which the control plane proxies to the relay's loopback `GET /control/activity` (a 24-entry in-memory ring, newest first, ending when the client-facing body drops); `panel/combo-live.js` is a pure decision over that payload and is covered by Node tests, not by the browser E2E. |
| OAuth | **Partial; flows wired, paste fallback verified live** | Conductor OAuth routes cover seven platforms: Codex (browser **and** device-code flows), Copilot (device code), Antigravity (loopback authorization code), Cursor (`POST /api/oauth/{platform}/screen` starts the page login, the existing session `poll` route finishes it), Z Code (a login link at `zcode.z.ai`, polled the same way) Mistral Vibe API (the default sign-in is the CLI's console **screen** flow — `console.mistral.ai/api/vibe/sign-in`, S256 PKCE, polled then exchanged for a long-lived platform API key, minted via the Chrome-impersonated transport because the host is Cloudflare-fronted; a live login was performed while building it; the CLI's OIDC loopback flow against `auth.mistral.ai` is still offered, but its JWKS-validated ID token answered `401 "Invalid API Key"` in every live probe of the REST chat surface, so it is not the default). Which billing bucket a completions request spends is decided by the request **body's `metadata` block**, not by the credential: measured live (2026-12-08, `rtornel` EDU), the same API key drew `vibe_budget` with `metadata: {"call_source":"vibe_code"}` in the body and answered `402 billing_api_budget_exhausted` without it, so the relay injects the CLI-shaped metadata into every chat-completions body for this dialect (`inject_vibe_metadata`, keys the client did not set only); existing API-key accounts keep working via the vault-secret fallback regardless), and Claude Code (`POST /api/oauth/{platform}/paste` starts a session that binds no port; the human pastes the `code#state` Anthropic's callback page shows and `POST /api/oauth/sessions/{id}/redirect` hands it to the waiting exchange). Config changes written by the CLI are adopted without a restart by both the conductor (on the next authenticated `GET`) and the relay (2 s poll of `config.json`); tokens are vault-backed, metadata lives in SQLite, and relay resolves/refreshes credentials. Antigravity's interactive loopback OAuth exchange/refresh, v2 userinfo identity, free-tier Cloud Code onboarding with bounded LRO polling, encrypted token context persistence, and account-bound relay project injection are implemented. Paid-tier onboarding remains fail-closed without explicit project input. `mr migrate omniroute` transfers Codex and Antigravity grants by one refresh each, using the client identities in `mr-core/src/published.rs`; this was exercised against a live installation (10 grants imported, all re-refreshed with the reference stopped, and a real completion served through the relay). Copilot tokens issued as `ghu_` GitHub App tokens are refused by GitHub's mint endpoint and are reported as needing a fresh login. T2 client metadata and PKCE remain reverse-engineered/unverified. Cursor's login, poll cadence, expiry derivation, and refresh are reverse-engineered from CLI traffic and tested against a scripted transport; no live Cursor login has been performed. Its chat transport is implemented and now verified live: `crates/mr-dialects/src/cursor.rs` (frames, protobuf, the stream state machine) and `crates/manarouter-relay/src/cursor_transport.rs` (a raw HTTP/2 `RunSSE` stream plus unary `BidiAppend` writes) are pinned on canned bytes, and against a Free-plan account `cursor/auto` returned a real streamed answer while a premium id was refused with the plan's own sentence and parked per model. Continuity across turns is verified (a three-turn history answered in one conversation), reasoning effort is selected by the model id rather than a field (`grok-4.7-medium` answers; `-low`/`-high` are real names the plan refuses), and the operator's model list is now derived from the desktop app's picker and proved id by id (26 answers of `200`/`429`/`404`, with Claude versions written `5-5`). A real system prompt sent as a server-side blob remains unproven, images never reach this dialect because `routing.defaults.image` reroutes them first, and a turn that asks this client to run a tool is refused rather than half-supported. Cline remains unavailable. **Paste fallback (Codex + Antigravity) and paste-only (Claude Code):** the panel reveals a "paste the URL you were redirected to" field the moment the browser tab opens, and `POST /api/oauth/sessions/{id}/redirect` hands that URL (full URL, bare query, or `code#state`) to the sign-in that is already waiting; the exchange still happens in the single waiting `complete` call, so the pasted and automatic paths cannot diverge. The pasted `state` is compared against the session's own, a bare code is accepted where PKCE binds it to the attempt (and refused with an explanation where it does not), and a second paste for one sign-in is refused. Because a waiting `complete` takes its session out of the registry, pasted redirects are parked in a separate slot keyed by session id and raced against the loopback listener — a paste that arrives before the wait starts is still found. Verified end to end against an isolated conductor: wrong state 400, correct state 202, duplicate 400, and a retry now succeeds because a new attempt releases the redirect port the abandoned one held (Antigravity has one registered port and no fallback, so retrying otherwise failed for the whole ten-minute session TTL). Claude Code is the same slot machinery with no listener at all: `Claude::paste_redirect_uri()` returns Anthropic's fixed `https://console.anthropic.com/oauth/code/callback`, so `start_paste` binds nothing, the panel labels the box `Use this code` with `code#state` as its placeholder, and the token exchange is JSON with the same `state` repeated (`crates/mr-core/src/oauth/claude.rs`); its token is a subscription `sk-ant-oat01-…` bearer, never an API key. Covered by unit and panel tests; **no live Claude subscription login was performed for this revision**. |
| `tools/mock-upstream` | **Fault control API wired; behaviors partial** | Detached crate tests pass; `POST /__control` and request-local `x-mock-fault` merge patches are reachable. Not every field in `Fault` is yet applied to response generation. |
| `tools/bench` | **Present; measures the total added overhead** | A detached crate that measures the relay's added latency against the budget in `docs/16-latency-engineering.md` §6, using a local fake upstream and no network or credentials. On an idle machine it measures 14.6 µs at p50 and 110.5 µs at p99 — inside the budget. It is report-or-threshold and deliberately not a CI gate: a microsecond measurement on a shared runner is dominated by the runner's own load. The six per-stage rows of the budget table are still unmeasured. |

Verification run during this session (all local tests used mock/isolated data):

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo test --workspace --release
bash scripts/check-secrets.sh
bash scripts/test-installer-systemd.sh
PATH="$HOME/.cargo/bin:$PATH" python3 tests/smoke_e2e.py
node --test panel/test/*.test.mjs
(cd tools/mock-upstream && cargo fmt --all -- --check && cargo clippy --all-targets -- -D warnings && cargo test)
# Browser workflow (local opt-in): Playwright and the browser binaries are not project dependencies.
BROWSER=firefox PLAYWRIGHT_MODULE=/path/to/playwright FIREFOX_EXECUTABLE=/path/to/firefox node panel/test/browser.e2e.mjs
```
For the revision described here the Rust and panel lines were re-run and passed: **2 147 workspace
tests** (0 failed, 4 ignored — the reference-vault refresh test and three doc-tests), clean strict
Clippy (`cargo clippy --workspace --all-targets --all-features -- -D warnings`), **405/405 panel Node
tests**, and `scripts/check-secrets.sh` (325 files, OK). The release binaries `mr`,
`manarouter-relay` and `manarouter-conductor` 0.3.1 were built from the revision this paragraph was
written against; the workspace version has since moved to 0.3.2 for the work in §6.7, and no release
binary has been rebuilt and re-checked at that version. `tools/mock-upstream`,
the installer simulation and `tests/smoke_e2e.py` were **not** re-run locally for this revision; they
were last green at the revision recorded in §1's history, and nothing in this revision touches
installation or the startup path. The **smoke test, the installer test and the panel Node tests are
wired into CI**; the browser test remains a local opt-in because Playwright and the browser binaries are
not project dependencies.

The count includes the generic per-account quota round: `mr_core::account_quota` (window arithmetic
with no provider name in it), the `account_spend` ledger (schema v7, with the upstream-reported
`cost_cents` column) and snapshot window round-trip (binary `SNAPSHOT_VERSION` 29, carrying
`limit_usd_cents`), the relay's dial recording + token + cost settlement + candidate filtering
(`crates/manarouter-relay/src/account_spend.rs`), the generic cost parser in the usage tap, the
conductor's declared-window quota rows, the idempotent re-run of the v7 column migration, the
cooldown-map pruning, and the last-resort gate that answers at once when every stated reset lies
more than five minutes ahead instead of dialling a parked step.


The OmniRoute migration was verified against a live installation as well, which is a network operation
and so is not part of the list above:

```sh
# Cheap: proves every imported credential is present, readable and usable. Returns the stored
# token without a network call when it is not yet due, so it is safe to re-run.
cargo test -p mr-core --test imported_grants_are_independent -- --ignored --nocapture

# Strong: forces a real rotation from every provider, proving the grants are independently
# refreshable. Spends one single-use refresh token per account. Do not run it in a loop.
MANAROUTER_FORCE_REFRESH=1 \
  cargo test -p mr-core --test imported_grants_are_independent -- --ignored --nocapture
```

Both read this installation's vault and store only — the reference database is never opened — and both
were run with the reference fully stopped. On the live installation the cheap mode reports **10 of 10**
grants usable and the forced mode reports **9 of 10** refreshing: one Codex account was killed by an
earlier, destructive version of this test, which called `refresh_with_context` directly. That method
returns a rotated token set and persists nothing, so on a single-use platform the replacement was
discarded and the account became unusable, in the reference as well as here. The test now goes through
`Refresher::ensure_fresh`, the production path, which persists rotation; the dead account needs an
interactive re-login and nothing in the repository can repair it. See
[the Codex "move, not a copy" warning](17-migrating-from-omniroute.md#warning-for-codex-this-is-a-move-not-a-copy).

### 1.1 The OpenAI-compatible surface — mounted, gated, and tested without a provider

`docs/29-openai-surface.md` classifies every route of the OpenAI-compatible API this project serves:
which family answers locally, which is proxied, and which is refused because there is nothing honest
to answer it with. The short form, with the evidence:

| Family | Routes | What answers | Tests |
|---|---|---|---|
| Text | `/v1/chat/completions`, `/v1/responses` and its four sub-routes, `/v1/messages`, `count_tokens` | proxied through the step loop; Responses and Anthropic are translated per dialect | 197 in `server::tests` |
| Models | list, retrieve, delete | the compiled snapshot; nothing is forwarded | same |
| Audio | speech, transcriptions, translations | proxied, multipart forwarded as multipart | same |
| Realtime | `/v1/realtime` (WebSocket), `client_secrets`, `calls` | proxied; the socket is pumped frame by frame, not buffered | 18 in `realtime::tests` |
| Images, video, embeddings, moderations | the ten generation and inspection paths | proxied | `server::tests` |
| Files and uploads | `/v1/files` (+ content), `/v1/uploads` (+ parts, complete, cancel) | local state under `state_dir()` | 25 in `batch::tests`, 12 in `uploads::tests` |
| Batches | submit, list, retrieve, cancel | the lane, dispatching each item through the ordinary request path | 25 in `batch::tests` |
| Vector stores and search | the seven store routes plus `/v1/search` | local chunks and cosine ranking; the embedding call goes through the relay's own `/v1/embeddings` | 31 in `vector_stores::tests` |
| Stored responses | retrieve, delete, cancel, input items | local, recorded from the proxied answer when the client asked for it | 13 in `responses::tests` |
| Fine-tuning | jobs, pause/resume/cancel, events, checkpoints | proxied; `training_file`/`validation_file` are staged to the provider first | `server::tests` |
| Evals | definitions and runs | local; a run dispatches each item through the relay and grades locally (`string_check`) or with a grader model (`label_model`) | 22 in `evals::tests` |
| Containers | create, list, retrieve, delete | **refused** with `501 unsupported_endpoint`, unless a provider declares `containers` | `server::tests` |

The gate is the part that makes small providers usable. A route that needs a model resolves a step
and asks whether that step's provider declares the capability the route needs — 22 `Capability`
variants against 19 `RouteKind`s — and when none does, the answer is `404 unsupported_endpoint`
naming the route and the capability (`crates/manarouter-relay/src/server.rs:2042-2053`). A provider
that offers only speech, or only embeddings, therefore works for exactly those routes instead of
failing at translation time on a shape it never promised. Two tests hold the two halves: the shipped
catalogue refuses to let `fish-audio`, `elevenlabs`, `deepgram` or `stability-ai` declare anything
but their one family (`crates/mr-core/src/catalog.rs:613`), and a provider declaring only
`audio-speech` serves `/v1/audio/speech` with its own body while `/v1/chat/completions` answers the
capability refusal without being dialled
(`server::tests::a_speech_only_provider_serves_speech_and_refuses_every_other_route`). Families that answer from local state —
files, uploads, batches, evals, stored responses and the vector-store routes themselves — need no
provider and consult no capability. The one outbound call a vector store makes is the embedding
request the store's text requires, and that is resolved to a provider declaring `Embeddings`
(`crates/manarouter-relay/src/vector_stores.rs:1804-1828`).

Two tests hold the registration together. `the_documented_route_list_is_the_one_registered` asks the
**mounted** router for all 51 documented paths and fails on axum's own empty 404, so a path in
`docs/18-api-reference.md` that nothing mounts is a test failure rather than a client's mystery;
`no_path_is_registered_twice` calls `router(state)`, because a duplicate registration panics inside
`Router::merge` and would otherwise be a startup crash discovered in production.

The fine-tuning staging path is the one piece with a seam worth naming: the body shaper's signature
returns `Bytes`, not a `Result`, so it cannot refuse a request. When the upload it makes fails, it
logs the reason and forwards the job still naming the local file id — the provider then refuses the
job on a file it cannot resolve, and that refusal is the truthful one. An id the relay does not hold
is passed through untouched for the same reason: it may be a file the client uploaded straight to the
provider.

Job creation is also the one place account selection is ranked by money. The relay starts a job only
on an account whose known credit is more than $15 — declared `credit_usd`, or a USD balance cached
within 24 hours — and tries the richest first. A refusal for money cools that account and moves the
creation to the next funded sibling; a job that already exists cannot move, because it belongs to the
provider's account.

## 2. What running it found

Reading the code did not find these; starting the binary did.

**The relay could not start on a fresh install.** `RoutingSnapshot::load_from` wrapped every read
failure in one variant, so the "compile me a fresh one" arm in `RelayState::load` was unreachable and
the process exited with `cannot read snapshot ... No such file or directory`. Fixed twice over: a
missing file is now a distinct error, and — more to the point — the snapshot is treated as a *derived
cache*, so any problem reading it recompiles rather than refusing to start. A cache that can be
rebuilt must never be able to stop the program.

**A keyless relay served everyone.** With no client keys configured, `authenticate` answers `Open`.
That is right on loopback, where refusing everything would make a fresh install unusable, and wrong
anywhere else: binding a keyless relay to a reachable interface hands this machine's provider
credentials to anyone who can route to it. The bind is now refused with exit code 2 when no keys are
configured and the address is not loopback.

Verified by running, not reading: boots on loopback, `/healthz` in 0.5 ms, `/v1/models` served from the
snapshot without contacting a provider, `--host 0.0.0.0` refused, `--host ::1` bound.

## 3. The honest gap in the headline feature

**The hedged race runs, and so does the recovery of a dead winner.**

`select::hedge_decide` implements and tests the entire *decision* policy — eligibility window,
priority winner, immediate resolution when the top participant replies in window. The relay calls
it: a combo with `hedge.enabled` dispatches every participant at once, the highest-priority
participant that answers inside the window is committed, and the losers are dropped. The step loop
and the race share one attempt implementation, so the two paths cannot drift.

The *recovery* half runs too. The relay wraps the committed winner's body
(`crates/manarouter-relay/src/recovery.rs`), so a death after the commit is visible to it, and the
participants that passed the race are kept for it to fall back on. The replacement is the
highest-priority participant that passed the eligibility gate; the switch is invisible before any
byte reached the client, and after that it follows the combo's `midstream_policy` — the
`manarouter.retry` boundary for `restart`, an error for `terminate`. A tool-call delta on the wire
stops the splice under both policies.

The *other* splice — two concurrent answers contaminating each other's tool calls — is fixed. It
was never about recovery: every dialect adapter accumulated per-stream state in a `thread_local!`,
and a thread is not a stream. The relay polls a response body on whichever runtime worker is free,
so two answers in flight on one worker shared a cell, and one stream's tool-argument fragments were
appended to the other stream's call. The client received a second tool call with an empty id and an
empty name, which cannot be executed or matched, and that is what failed the client's own format
validation (`requires toolCallId matching its tool source`). Command Code now owns its state per
stream (`mr_dialects::commandcode::Translator`, held by the relay for exactly one response body),
and the regression is pinned at both layers by an interleaved two-stream test plus a replay of a
verbatim capture from the live endpoint. The remaining dialects still use the per-thread cell and
are reset at a stream boundary; that is weaker, and is the next target.

What is still missing is narrower. `winner_metric` does not yet distinguish `first_response_byte` from
`first_complete_token`: both resolve at the response arrival. No `WinnerFailMode` has been exercised
against a real provider outage — the recovery paths are covered by unit tests only.

A loser's cancellation is local. Dropping the loser closes this relay's connection to the provider,
but a provider may keep generating and keep billing, so a hedge can cost a full completion on every
participant it dispatched.

## 4. Verified implementation properties and limits

* **The relay avoids full JSON interpretation for model lookup.** It scans the buffered body for the
  model and forwards original bytes on passthrough paths. This is *not* zero-copy: the request body is
  buffered. Cross-dialect routes do parse and translate bodies, as required.
* **No conductor IPC on the request path.** The relay reads the compiled snapshot and uses ArcSwap;
  account health is read as one immutable view per request.
* **No credential in a URL.** `AuthKind::QueryParam` is recognized and deliberately not applied.
* **`/v1/models` contacts no provider.** It is served from the compiled snapshot.
* **Dialect translation is reachable.** Request translation is selected per step, with response
  translation, translator path overrides, and forced-stream metadata applied in the relay.
* **Quota APIs are distinct.** `/api/quota` returns cached provider/account quota snapshots and
  supports refresh orchestration for supported integrations; OAuth refresh is reported unsupported.
  This is not the request-usage ledger. The relay now enforces the per-key rolling request/token
  caps in dispatch and writes the settled request-usage rows; the conductor's provider-quota view is
  a separate thing and still does not reflect client-request spend.
* **A modality the route cannot carry is rerouted, not misrouted.** When the selected step's model
  has been explicitly restricted away from the request's modality, the relay retries the whole
  request against the `routing.defaults` entry for that modality, resolved against the same pinned
  snapshot, so the target's own provider, account, credential, URL and dialect are used. The budget
  is one fallback: a target that also lacks the modality, or names no known model, fails with HTTP
  501 `modality_fallback_unavailable` rather than looping. An *undeclared* model accepts every
  modality by default and is tried anyway; a failure then comes from the upstream itself. Covered
  by five tests in `crates/manarouter-relay/src/server.rs`.
* **A combo step can be limited to some accounts, and an account can be sent through a proxy.** A
  step's `accounts` selectors (an id, or a tag bare or as `tag:<name>`) are resolved at compile time
  into `StepPlan::accounts` and filtered on the request path before any account is tried, so failover
  stays inside the selection and an excluded healthy account never rescues the step. An account's
  egress is its own `proxy`, else the proxy of the first tag naming a person, else the provider's,
  else the pool's strategy, else direct. A proxy that is missing, disabled or unreadable is a direct
  connection with a warning; a tunnel that never opened is retried directly; a tunnel that opened and
  then broke is not, because the request may already be at the provider. Covered by tests in
  `mr-core` (`config`, `snapshot`), `manarouter-relay` (`select`, `server`, `upstream`) and `mr-cli`
  (`combo`, `account`, `person`). All three are editable in the panel as well: the account table's
  `Tags` column and add form, the Settings view's People card (tag, label, egress proxy, with the
  accounts carrying each tag listed live), and the combo step editor's account checkboxes. That
  panel work adds no endpoint — people ride `PUT /api/config/raw`, and a `tags`/`accounts` array is
  carried by the existing account and combo writes — and is pinned by
  `panel/test/account-tags.test.mjs`, `panel/test/settings-people.test.mjs` and
  `panel/test/combo-step-accounts.test.mjs`, which drive the real views against a stubbed DOM and
  `fetch` and assert the exact request bodies.

### 4.1 GPU rentals (issue #4) — implemented and exercised end to end, with two named limits

The feature is split the way the rest of the project is: **pure logic in `mr-core`**, the HTTP surface
in the conductor, presentation in the panel, and the request path in the relay.

* `crates/mr-core/src/gpu/catalog.rs` — cards, prices, plans, quant support, all with a source and a
  `verified`/`unverified` marker per figure.
* `crates/mr-core/src/gpu/arch.rs` — a HuggingFace `config.json` (plus a gated repo's `base_model`
  fallback) → cache topology and bytes per token.
* `crates/mr-core/src/gpu/sizing.rs` — the KV-pool arithmetic and the `SizingResult` wire type.
* `crates/mr-core/src/gpu/requantize.rs` — the "this quant does not exist, here is how to make it"
  planner.
* `crates/mr-core/src/rental.rs` — the persisted account and deployment shapes.
* `crates/mr-core/src/lane/` — one descriptor per host, with the platform's own words for what the
  host will not let you do; no HTTP, no clock, no verdicts beyond the ones quoted.
* `crates/manarouter-conductor/src/gpu_api.rs` — **six routes**: `GET /api/gpu/catalog`,
  `GET /api/lanes`, `POST /api/gpu/probe`, `GET /api/gpu/rentals`, `POST /api/gpu/apply` and
  `POST /api/gpu/launch-plan`. `apply` dispatches to `create-account`,
  `create-hf-token`, `create-deployment`, `create-serve-deployment`, `update-account` (rotate
  credential or label), `delete-account`, `update-deployment`, `delete-deployment`,
  `deploy-deployment`, `stop-deployment`, `restart-deployment` and `deployment-logs`. `deploy`
  stages the generated bundle and runs `modal deploy` on the host when the CLI is present; `stop`
  runs `modal app stop`, `restart` runs `modal app rollover`, and `deployment-logs` runs
  `modal app logs <app> --tail <n>`, each per enabled account, and reports one row per account with
  the exit code, duration and output tail. Deploy, stop and restart are the explicit, opt-in,
  potentially costly path; without them the panel hands the operator the command and the recorded
  `base_url` to paste back in. `deployment-logs` reads and changes nothing, and answers
  `applies_on: "never"`; a row that read no output is `ok: false` with `empty: true` rather than a
  silent success.
* `crates/manarouter-conductor/src/lane_kaggle.rs` — the **Kaggle fine-tune lane**, rewritten onto
  the hosted MCP API (`https://www.kaggle.com/mcp`; the CLI lane was removed): `status` (no
  network), `run`, `run/{id}`, `run/{id}/cancel`, `runs` and `quota?account=` (the only route that
  contacts Kaggle, free). A run is a fine-tune spec — account, username, model, script,
  dataset_sources, accelerator, deadline — submitted as a notebook via `save_notebook`. The
  credential is the account's `KGAT_…` token from the vault.
* `crates/manarouter-conductor/src/colab_api.rs` — the **Colab lane** over the consumer Colab API:
  runtime list/create/delete (create and delete are operator-explicit and spend compute units),
  runtimespecs, subscription, operations get/wait, and a job layer (`sessions`) that runs
  fine-tune and custom scripts on a connected runtime through the documented Jupyter surface.
  Serving is refused (`501 serving_unavailable`, reason `no_documented_ingress`) because the
  documented API grants no public ingress to an API-created runtime.
* `panel/gpu-setup-model.js` (pure) and `panel/view-gpu-rentals.js` (the two-mode view).
* The panel's lane surface is the conductor API, not a card: `view-gpu-rentals.js` draws the
  deployments and accounts tables and reads `GET /api/gpu/rentals` alone. The Kaggle and Colab
  cards, the launch-plan preview and the GPU catalogue table were removed; their routes remain.
  `grep -c -i cerebrium panel/view-gpu-rentals.js`
  still counts the comment recording that the lane was removed.
* The Add account window on `#/gpu-rentals` is **platform-first**: it reads the platform's
  catalogue row and its lane facts (`GET /api/gpu/catalog`, `GET /api/lanes`) and derives every
  field, hint and billing line from them (`PLATFORM_ACCOUNT_SHAPES` in `view-gpu-rentals.js`).
  Modal: workspace, Free/Paid/Unknown plan, proxy pair, optional API pair. Kaggle: one KGAT token,
  no workspace, and the lane's weekly GPU-hours rules instead of a plan select. Colab: the OAuth
  grant fields and the browser sign-in, billing in compute units. `mr_core::lane::colab::FACTS`
  and the `Colab = 3` lane variant back the Colab arm; the GPU catalogue carries a `kaggle` and a
  `colab` `PlatformSpec` (plans, no cards, no `plan_limits`) so the plan labels come from the
  catalogue rather than the `['unknown']` fallback. Choosing platform `Colab` and submitting posts
  `create-account` with `account.oauth_grant`; the conductor validates the grant and writes it to
  `colab:oauth` in the same vault transaction as the account, answering with the lane's own verdict
  (`colab_lane.state`) so the window can show `ready`, `scope_insufficient` or
  `credential_error` rather than a silent success.
* The **Deploy a model** wizard is platform-first too: the platform step picks the platform, the
  account step then shows only that platform's accounts (`accountsMultiRow` filters by platform,
  `syncAccountToDraft` drops a cross-platform pick), and only Modal's credential is collected by
  the flow — `wizardCreatesAccounts(platform)` gates the create-account form, and Kaggle/Colab get a
  readout naming the Add account window instead of disabled Modal fields.
* `crates/manarouter-relay/src/batch.rs` — the durable batch lane that mode B dispatches through.
* `crates/manarouter-relay/src/jobs.rs` — the **custom-job lane** (`/v1/jobs`): submit an arbitrary
  container image + command to a rental backend (`vast`, unverified against the live API) or the
  free local `demo` simulator; lifecycle, cancel, artifact download, per-job state on disk under
  `state_dir()/jobs/`.submit answers `202`; non-terminal records found at startup are marked failed
  (`reap_orphans`) because the driver task died with the previous process. Agents drive it with
  `mr jobs` (`crates/mr-cli/src/jobs.rs`); the field guide is `docs/34-agent-gpu-jobs.md`, the lane
  record `docs/27-gpu-jobs.md`.

`crates/mr-core/src/gpu/mod.rs` states the split: that tree contains **no HTTP, no filesystem access
and no clock**, so every number is checkable in a unit test with no network and no GPU.

**Accounts, tokens and deployments are three independent lists, not one ladder.** This was wrong in an
earlier revision and is worth recording as a correction rather than a feature: the account and the
deployment were separate structs from the start, but the flow was built as if one account held exactly
one deployment and one Hugging Face token, which is neither what the operator asked for nor how the
platform bills. The builder is now many-to-many in both directions — one account bills several
deployments, the same repository on the same card may be deployed under a second account, and a
deployment names its Hugging Face token by id from a list that is independent of the account list.
Re-recording an existing token id replaces its vault value in place (rotation), which is the one
"update" the surface has.

A deployment's identity is the tuple (account, repository, mode, card, card count), and the provider
id carries it: `manarouter-rental-<account>-<repo>-<mode>-<card>[-x<count>]`. Two consequences are
deliberate. Deployments applied before this identity widened keep their old provider ids — nothing is
renamed under an operator's feet — and the generated Modal app name now ends in the same suffix, so a
streaming endpoint and a batch endpoint of one model are two apps with two URLs rather than one name
claiming both.

`batch` mode records how the batch fills: `batch: {size, fill, timeout_secs}` where `fill` is `full`
(wait until the batch holds `size` items, however long that takes — the operator's explicit choice) or
`timeout` (ship a short batch after `timeout_secs`). The shape is validated on both halves; an
inconsistent batch is refused with the field named.

**What the generated file now carries.** A recorded token id is still not a token value: the
generated `modal_app.py` mounts the Modal secret `manarouter-hf` by name
(`modal.Secret.from_name("manarouter-hf")` → `secrets=[HF_SECRET]`) whenever the deployment names a
token, and never interpolates the value. The operator creates that secret once
(`modal secret create manarouter-hf HF_TOKEN=...`) before the first deploy, and the apply response
warns exactly that when a deployment names a token. A `batch` deployment also carries its assembler:
the generated file holds the queue (`BATCH_SIZE`, `BATCH_TIMEOUT`, vLLM on `127.0.0.1:8001`, the
public port on 8000) that waits for a full batch or for the timeout, sends the whole batch to vLLM at
once, and answers every caller with its own response. `fill: full` therefore waits indefinitely by
construction — the operator's stated choice, not a missing timeout — and the file says so.

**The assembler was executed, not just inspected.** Both generators' output was rendered and run
against a stub upstream: three requests for a batch of three reached the upstream within a
millisecond of each other and each caller got its own response, while a batch of eight with a
one-second timeout shipped the two requests that had arrived after that second. The text also
`ast.parse`s for both a batch and a streaming bundle.

**What has actually been exercised.** The workspace suite is green — 1 906 passed, 0 failed, 4
ignored (`cargo test --workspace`) — the panel suite is green (374 tests, `node --test
panel/test/*.test.mjs`), and — the part that matters most — a second
conductor built from this tree was driven over a socket on `127.0.0.1:20999` with its own config and
state directories, through the real sequence: catalog → probe → create account → create deployment →
read the rental back. Live captures of those responses are committed under
`docs/research/fixtures/` so that the next change is checked against the real wire shape rather than a
remembered one.

**Four defects that only a socket could find.** Each of these was invisible to a green unit suite on
both sides, because each was a disagreement *between* two correct-in-isolation halves:

1. The generated Modal bundle wrote `""fp8""` — a pre-quoted, pre-escaped `py_str(..)` interpolated
   inside another quote pair. The Python was never executed, so nothing caught it; the response is now
   `ast.parse`d during verification, and a Rust test asserts each argument is quoted exactly once.
2. The probe read `{repo}/resolve/main/config.json`, which answers **307** to a cache host. The shared
   quota client does not follow redirects, so the gated-repo `base_model` fallback could never run.
   `/raw/{rev}/config.json` answers 200 directly; the fix made `arch.source: "base_model"` reachable
   for the first time. `curl -L` would have hidden this — it proves the server is fine, not that the
   product's client works.
3. The panel sent a session ladder shaped like a display table (`{context, sessions}`); the conductor
   re-parses `sizing` into `SizingResult`, whose `SessionsAtContext` has non-`Option` `context_len`,
   `blocks_per_session` and `bytes_per_session`. HTTP 400. Rows are now emitted in the server's shape.
4. `GET /api/gpu/rentals` reported `fit: {known: true, kv_pool_tokens: null, sessions_at_max_len:
   null}`: the panel computed the pool but never forwarded the derived fields, and `fit_of` reads them.
   Fixed on **both** halves — the panel now emits `kv_pool_tokens_aligned`, `kv_blocks`,
   `kv_bytes_per_session_at_max_len` and `simultaneous_sessions_at_max_len`, and the conductor falls
   back to dividing the pool when a client forwards only the raw figure. Verified in all three states
   (stale payload, regenerated payload, stored record).

The general lesson, worth stating because it will recur: **a `bool`-returning usability predicate that
reads one field will certify an object missing everything else**, and `known: true` beside nulls is a
degraded summary rather than a healthy one. Both halves of a JSON contract need a test that posts the
client's real payload at the real server.

**Limit 1 — no deployment is created by this code; a human runs `modal deploy`.** The `modal` CLI and
the Python package were absent from this machine when the limit was written, and Modal publishes no
public deployment REST API (`/docs/api`, `/docs/rest`, `/docs/guide/deploying-apps` and
`api.modal.com` all fail; the CLI is the only documented path and has no `--detach`). Manarouter therefore generates the bundle, `ast.parse`s
it, reports its SHA-256, and prints the exact `modal deploy` command plus the proxy-token headers a
curl call needs. A human runs it. The endpoint then becomes an ordinary `modal-vllm` provider whose
`base_url` the operator pastes at the review step. That boundary is deliberate and documented, not a
gap to be closed by pretending.

**What the first live boot found.** A file the panel generated was deployed by hand and served
`Qwen/Qwen3.8-27B` on an RTX PRO 6000, and the card found five things no green suite on either side
could: four that stopped the container from ever binding its port, and one that left a healthy engine
unreachable. The first four are fixed in the generator and the fifth in both templates:

1. A recorded `max_num_seqs` of zero reaches vLLM as `--max-num-seqs 0`, which fails its argument
   validation, so the container pays for a boot that serves nothing. It is now a hard problem on the
   record, and a blank field no longer means zero: it takes the fit's `max_num_seqs_effective` (54 at
   262 144 tokens for this checkpoint), because vLLM's own default of 1024 exceeds what a hybrid model
   can admit — the container said so verbatim: `max_num_seqs (1024) exceeds available Mamba cache
   blocks (681)`, raised from `compilation.py` while resolving CUDA-graph sizes.
2. The image environment must carry `VLLM_USE_FLASHINFER_SAMPLER=0`. The sampler JIT compiles with
   `nvcc`, and a `debian_slim` image has no CUDA toolkit: `Could not find nvcc and default
   cuda_home='/usr/local/cuda' doesn't exist`.
3. `serve()` must spawn the server and return. Modal's proxy does not forward a request into a
   function that has not reported readiness, so a `serve()` blocked on `process.wait()` left every
   authenticated request hanging until the proxy answered **303** with a retry token, then started
   another container — ten RTX PRO 6000s at $3.0312/hour each before the app was stopped.
4. Modal admits **one input per container** by default, so concurrency has to be declared:
   `@modal.concurrent(max_inputs=MAX_INPUTS)`, 32 for a streaming bundle (the conductor previously
   defaulted that ceiling to 1, which is the same container-per-request bill) and the batch size for
   a `batch` deployment, which would otherwise deadlock waiting for a batch no container can hold.
   The panel's bundles also carry `requires_proxy_auth=True`, which is why a call needs the
   `Modal-Key`/`Modal-Secret` pair: without it the printed URL serves a paid card to anyone who
   learns it. The conductor's own template still omits that line — an open item, because adding it
   there without recording the token pair would break a deployment that works today.
5. Modal measures the 64-character app-name limit on the finished name, prefix included, and rejects
   a name of exactly 64; a long account and repository produced 79 characters and `modal deploy`
   refused it. The slug is now sized against the prefix.

A sixth finding is a choice rather than a defect. This checkpoint's text-only prompts trip
`Qwen3VLProcessor` (`Found 1 <||image_pad|> tokens in the text but no images were passed`) during
dummy profiling, and the live file works around it with `--limit-mm-per-prompt.image 0` and
`--limit-mm-per-prompt.video 0`. The generators do not emit that flag, because the relay does forward
image content upstream and silently dropping it would be a lie about the deployment: what belongs in
the wizard is a visible modality choice, text-only by default. Until that exists, a VL checkpoint
deployed from the panel fails at profiling. That limitation is real and unpatched.

The endpoint answered `GET /v1/models` with **200** and the checkpoint's own list, on **one**
container for the request, and `POST /v1/chat/completions` answered "17 × 23 is 391" in 3.3 s on a
warm container. The reply body carried the model's reasoning in `content` (`…</think>` and all),
because no reasoning parser is configured on either side; that is a product observation, not a
deployment failure.

**Limit 2 — requirement 10 cannot be implemented as literally written.** Modal documents no per-GPU
free/paid gating: all eleven cards carry an unconditional per-second price, and "using a GPU requires
having a valid payment method on file" applies to the account as a whole. A `(Paid)` badge on cards
that were never refused would be fabricated. The catalogue records `free_plan: "unknown"` for every
card except H100, which was **observed** refused on the Starter plan, with `free_plan_source` carrying
that provenance separately from the price's (`documented`); `(Paid)` renders only for `"unavailable"`.
The plan limits are quoted with their source (Starter: $30/month plus compute, 10 GPU concurrency;
Team: $250/month plus compute, 50).

**The batch lane, and the question the issue actually asks.** `batch.rs` is a durable queue — an
internal queue rather than a pass-through, per-item isolation, retry only for transience (three
attempts, never on a 4xx), resume from disk, cancellation, token admission through `kv_budget.rs`, and
cost in dollars with the boot fee on its own line. What the issue asks beyond that is the economic
question — *is this batch too small to be worth a cold start* — and the answer is now reported from
measured dollars rather than a predicted token count: the usage block carries `boot_share_pct` and
`cold_start_verdict` (`boot_dominates` above half the bill, `work_dominates` below, `unknown` when
there is no price to divide). It also carries the figure the issue's own table compares cards on,
`usd_per_million_output_tokens` (the whole bill, boot included, over the output tokens the provider
counted) and `serving_usd_per_million_output_tokens` (the same figure with the boot fee removed, which
is what a card-to-card comparison needs). Both are divisions of two measured numbers and both are
`null` when either is missing — a batch that produced no output tokens has no denominator, and a price
of zero matches no measured boot time, so neither figure is invented to fill the gap. A pre-flight hold would need a throughput figure this build does not
have for any card; inventing one is the guess the module refuses to make. What the lane *will* do is
stop: a submission may carry `max_cost_usd`, checked against dollars already settled before each
item is dispatched, and a batch that stops that way ends `cancelled` with
`stopped_reason: "max_cost_usd_exceeded"` rather than a status OpenAI's vocabulary does not have
([25-gpu-rentals.md](25-gpu-rentals.md) §10). It also does not pre-empt: an item in flight is never cancelled to make room for an interactive
request, because the GPU seconds are spent either way. The priority knob is the pool of workers —
`MANAROUTER_BATCH_WORKERS`, default 4 and clamped to 1–64 — which an operator lowers to keep a batch
off a card that interactive traffic needs ([25-gpu-rentals.md](25-gpu-rentals.md) §12).

The lane has now been driven end to end against a live provider, though not against a rented GPU. A
one-item file was uploaded as `multipart/form-data`, submitted with `endpoint:
/v1/chat/completions`, polled from `validating` through `in_progress` to `completed`, and the result
read back from `GET /v1/files/{output}/content`: a real `200` body from a Free-plan Cursor account,
25.75 recorded GPU-seconds later, with `request_counts` `{total: 1, completed: 1, failed: 0}`. It also
exercised the unpriced path, which is the one a lane with no `price_per_second` takes: `cost_usd`,
`boot_share_pct` and both per-million figures came back `null`, `boot_cost_usd` came back `0.0`
because zero cold starts is a fee of exactly zero at any rate, `cold_start_verdict` was `unknown`, and
`provider`/`model`/`card` were `null` because that route never resolved to one priced endpoint. What
remains unobserved is the same thing it was before: nothing in the lane has ever been run against a
rented Modal card, so every *cost* figure in it is still a computation over a recorded measurement
rather than a fresh observation.

**One lane is implemented (issue #11, Kaggle), and it has not been driven against the real
platform from this host.** The catalogue answers two different questions
separately, because they have different answers per host: *what hardware exists*
(`GET /api/gpu/catalog`) and *what may I do with it* (`GET /api/lanes`). The second route reports,
per host, the shape of the lane (serving / batch), whether a request can be answered
while it is open, how a job is submitted, which credential kind is needed, session and idle limits,
the published quota rules, and a `Warning` with the platform's own clause and URL when the platform
restricts the feature that was requested. A warning never blocks: the operator's ruling is one
account per person, so a policy finding travels with its citation and the person who owns the
account decides.

* **#11 Kaggle** — six routes: `status`, `run`, `run/{id}`, `run/{id}/cancel`, `runs`, `quota`. A
  fine-tune lane over the hosted MCP API: the conductor speaks JSON-RPC to
  `https://www.kaggle.com/mcp` with the account's `KGAT_…` token from the vault (the CLI lane and
  its `kaggle_cli_present` status field are gone). `status` reports `ready`,
  `credential_configured` and the attached accounts without contacting Kaggle; `quota` reads
  `get_accelerator_quota` live and is the only network probe. A run submits a notebook via
  `save_notebook` and cannot answer in-line. The Terms §3 one-active-account finding is a
  warning, not an enforcement, per the operator's ruling.

Two honesty constraints carried into the UI: a `(Paid)` per-card badge is only shown where the
platform really does gate card types by plan (none of the remaining platforms does), and the panel
invents no facts — it renders the route's rows,
including the warnings and the lane's own `detail`/`note`/`notes` text.

The lane surface is `#/gpu-jobs`: one card per platform. Kaggle renders the fine-tune submit
form, the runs table, cancel and the live quota readout. Colab renders the OAuth/billing state, the
runtime list with operator-explicit create/delete, and the job (session) form; its serving refusal
is quoted verbatim rather than softened. Modal links to the deployment flow — it has no lane routes
of its own. Buttons exist only where a route exists.

**Nothing survives a restart, and nothing needs to.** Saturn Cloud, molab and Cerebrium used to
write the credential they were given to the encrypted vault under `lane:<platform>:<account>` so the
accounts came back; those lanes and the shared `lane_vault.rs` helper were removed with them. Kaggle
never used it — its credential was the `kaggle` CLI's own login. Kaggle now stores its token the
way the removed lanes did: as a rental-account secret (`rental:<account id>`), and Colab stores its
OAuth grant at `colab:oauth`. That grant is written by the panel: `colab` is a
`RentalPlatform`, so the **Add account** window records one and the conductor validates it and
writes it in the same vault transaction as the account. Nothing has to be placed in the vault by hand
any more, and the lane reaches `ready` (or reports `scope_insufficient` / `credential_error` by
name) instead of reporting `needs_oauth` forever. [26-gpu-lanes.md](26-gpu-lanes.md) §3b carries the
wire shape; §9 records the removal.

Verified live on 2026-12-02 after the release rebuild and service restart: an accounts-only
`update-deployment` (a row's account toggle, no `deployment` map) succeeds instead of answering
"the deployment body must be a JSON object"; a partial edit naming only `max_num_seqs` keeps the stored
account list and every other optional; `{"base_url": null}` clears the field and re-derives it (the
multi-account template when the deployment spans several accounts, the account's own Modal URL when it
spans one), with the original concrete URL restorable in the same way. The Kaggle GPU quota read back
unchanged after the CPU smoke job (0s of 108000s used, refresh 2026-12-05), which is the evidence that the
smoke test spent no accelerator time.

The Colab **browser sign-in** landed on 2026-12-03: `POST /api/gpu/lanes/colab/login` starts the
loopback/PKCE attempt on Google's published colab-cli installed-app client, and
`POST /api/gpu/lanes/colab/login/complete` (naming the `session_id` the start returned) redeems the
code, resolves the account's identity and writes the grant to `colab:oauth` — so the operator no
longer mints a token by hand. The panel exposes it as **Sign in with Google** in the Add account
window for the Colab platform. Two behaviours were fixed by the live run rather than assumed: the
full `colaboratory` scope satisfies a read (it is a superset of `colaboratory.readonly`, which
Google's consent screen does not return separately), and the completion names its session so a
retried or stray call can never consume a live sign-in.

Consumer Colab also refuses a user credential that names no quota project. Google's own colab-cli
pins **its** project id (`1014160490159`) on every call because it talks to
`colab.pa.googleapis.com`, where Google pays; a third-party client cannot borrow it
(`403 Caller does not have required permission to use project 1014160490159`). The grant therefore
carries an optional `quota_project`, sent as `x-goog-user-project`; the operator points it at their
own Cloud project with the Colaboratory API enabled. Absent, the published value is sent and the 403
names the project to fix.

The Antigravity **capacity 503** fix landed on 2026-12-03. Google answers a model it cannot place
at that instant with `503 UNAVAILABLE`, `reason: MODEL_CAPACITY_EXHAUSTED` — a cold pool for one
model, which refills in seconds, and *not* the reset-aware `RESOURCE_EXHAUSTED`. The relay read the
reason as a spent window, classified it `Backoff`, and because `advance_step` is true for everything
that is not `RateLimited`, it failed the request over and surfaced it in 0.7 s while the capacity was
available and the silent-hold budget went unused. The body is now recognised as a per-model throttle
and held. Measured live, 20 sequential requests to `gemini-4-hydrogen-high`: 14 `200` / 6 surfaced
`503` before, **19 `200` / 1** after, with the remaining one holding the full 15 s ceiling and then
surfacing as intended; a burst of 6 concurrent answers 6/6.

Test totals on this revision: `cargo test --workspace` → 2 589 passing with 5 ignored (the
Colab module's `no_run` doctest, one vendored-crate doctest and three quota doctests marked
`no_run`), and `node --test panel/test/*.test.mjs` → 451 passing. The Colab browser sign-in adds
its own tests: the scope-superset and quota-project rules in `colab_api.rs`, the platform's
authorization-URL and token-response shape in `mr-core`'s `oauth/colab.rs`, and the lane's login
routes. The Colab grant write keeps its own focused tests too: the platform round-trip in
`mr-core` (`rental.rs`), grant validation in
`colab_api.rs`, and the write path plus the lane-status flip in `gpu_api.rs`. The edit-window
work adds the deployment/account-dialog tests in `panel/test/gpu-rental-view.test.mjs` and the
update-semantics tests in `gpu_api.rs` (accounts-only requests, untouched optionals kept,
touched empties cleared), and the Kaggle lane's `save_notebook` builder was re-proven against
the live `tools/list` schema (the `*Nullable`/`has*` spelling and the `SaveAndRunAll`
enum member).

The gate for the OpenAI surface work was `cargo fmt --all -- --check`, `cargo clippy --workspace
--all-targets -- -D warnings`, `cargo test --workspace`, and the two Node suites above, all clean on
this tree. The release-profile run, the installer test and `tests/smoke_e2e.py` listed in §1 were not
re-run for it; nothing in this work touches installation or the serving path's startup.

### 4.2 What the OpenAI surface guarantees, and how each guarantee is held

Six properties are worth stating because each one is a place where a plausible implementation would
have lied:

* **A batch item is not a bypass.** Every item is dispatched through `attempt_step`, so routing,
  dialect translation, account selection, cooldowns, fallbacks and the capability gate all apply. A
  batch cannot reach a provider that a live request could not.
* **A failed fine-tuning upload stays failed.** The job is forwarded naming the local id and the
  provider's refusal is returned; the relay never substitutes an id it did not receive, and never
  reports a job as started when no file reached the trainer.
* **A fine-tuning job is not started on an account that cannot be shown to pay.** Creation requires
  more than $15 of known credit, read only from a declared balance or a fresh USD figure; a percentage,
  an unreported window or a missing row is unknown, not zero. A refusal for money is retried on the
  next funded account rather than returned, and the dead account is cooled.
* **A stored response is only stored when it is whole.** `asked_to_store` reads the request for
  `store: true`; `record_while_streaming` records on a clean end of stream and on nothing else, so a
  client that hangs up, an answer that overflows 8 MiB, and an upstream error leave no record — a
  truncated stored response would be a lie the next reader could not detect.
* **A file's name never becomes a path.** File and part paths are derived from relay-minted ids; the
  client's filename is metadata copied into the record and echoed back in the file object, so a name
  containing `../` cannot address anything outside the state directory
  (`crates/manarouter-relay/src/batch.rs:2360-2361`).
* **`/v1/search` is decided before anything is looked up.** A body naming `model` is handed to
  `dispatch_internal` byte for byte, so the gate answers exactly as it would for a socket request; a
  body without one is local retrieval and must name a store. `model` wins when both are present.

## 5. Claims that remain unverified or false

* That every hedge failover mode has been exercised under a real provider outage. All four are
  dispatched (§3), but the recovery paths are covered by unit tests rather than by a live outage
  drill, and `stable-fallback` honours its nominated step only when that step is still routable.
* That Antigravity works end to end. Authorization, token exchange, refresh, and Google userinfo
  identity are implemented, but Cloud Code onboarding and project injection/context are incomplete.
  The registered T2 OAuth client/PKCE behavior is reverse-engineered and unverified; do not rely on
  production access until a user explicitly opts into a live login and validates the upstream API.
  Codex and Copilot also still need real-provider opt-in smoke verification.
* That the provider catalogue was executed against every entry. `docs/providers/catalog.md` marks
  uncertain entries and the catalogue is not a live reachability guarantee.
* That every panel route works in a real browser. Firefox E2E verifies login and client-key create/rotate against a mock API; the remaining routes are still unverified. The boot failure path is visible.
* That all mock fault fields are effective: control and request-local patch endpoints are wired, but
  a subset of fault knobs still needs implementation/coverage.
* That the latency budget is enforced. `tools/bench/` has a harness that fails over budget, but it is deliberately not a CI gate.
* That any family added for OpenAI surface parity has been exercised against a live vendor. Every
  test behind §1.1 uses a fake upstream or a local socket, so what is verified is the wire shape —
  paths, bodies, status codes — not any provider's acceptance of it. The realtime pump has never
  carried a real audio session; the fine-tuning staging path has never been pointed at a real
  provider's file API; no eval run has been graded by a real grader model; and
  `deploy/modal-finetune/` (61 tests) has never been deployed, so the reference trainer is a design
  that compiles, not a training run that happened. Each of those is a live test away, and the honest
  reading of the current state is "the route is mounted and its shape is pinned", not "the feature
  works end to end".
* That vector-store retrieval has been measured. Chunking is character-based (a named limitation in
  `crates/manarouter-relay/src/vector_stores.rs`), scores are cosine in `[-1, 1]` rather than
  OpenAI's scale, and no store has been filled at a size where the linear scan would matter.
* That the panel's hedge editor round-trips through the backend **in a browser**. The wire form is
  now correct and pinned twice: `panel/format.js` (`parseWinnerFail`/`buildWinnerFail`) emits and
  accepts the internally tagged shape (`{"mode":"rerun-excluding","max_rounds":2}`) that
  `WinnerFailMode` deserializes, with a Node test on the round trip and
  `on_winner_fail_uses_the_internally_tagged_wire_form` in `crates/mr-core/src/dialect.rs` pinning the
  Rust side. The legacy externally tagged form is still *read*, so a config written before the fix
  renders correctly. What is not verified is the full editor flow in a real browser: the Firefox E2E
  covers login and client-key create/rotate only.

## 6. Preserved partial attempts

Three pieces of real work exist only as gitignored drafts, because each was left in a state that does
not compile and reverting the tracked files was the only way to keep the tree green. They are
resumable and they are worth reading before starting over:

| Path | What it is |
|---|---|
| `.research/incomplete-cli-attempt/` | `mr-cli`: 805-line `main.rs`, 544-line `output.rs`, its `Cargo.toml`. Declares eleven modules and writes two of them, so it fails to build. The *layout* is the useful part. |
| `.research/store-incomplete-attempt.rs` | `mr-core/src/store.rs`: 867 lines, truncated mid-`impl`. References `struct Store` and `struct UsageWriter`, neither of which was ever written. |
| `.research/incomplete-mock-faults-attempt.rs` | `tools/mock-upstream`: 1360 lines attempting the `faults.rs` contract. Superseded — the committed `lib.rs` compiles and its 13 tests pass, so start from that, not this. |

These are gitignored deliberately. Shipping a file that does not compile, to record that someone once
tried, trades a working tree for a note — and the note can live outside the build.

## 6.5. Night sweep (2026-11-19): behavior changes now live

- **Silent 429 absorption (config `rateLimitRetry`)** — every upstream 429, including Google/Vertex
  `RESOURCE_EXHAUSTED`, is waited out and retried on the same provider instead of surfacing. A
  *stated* `Retry-After` is honored up to `max_stated_wait_ms` (default 120s), even beyond the 10s
  default budget. Rate limits never advance a combo; only quota exhaustion (after the budget) does.
- **Snapshot format v28** — compilation behavior changed (catalog output/context fallbacks), so the
  frame version was bumped to force upgraded relays to rebuild cached frames instead of reusing
  digest-stable ones compiled by older logic.
- **Catalog ceilings** — bundled model metadata now carries `max_output_tokens`/`context_length`
  (+4,605 models), and the snapshot compiler falls back to it (fixed agnes `max_tokens` 400s).

## 6.6. v0.3.1 (2026-12-07): the cold-boot budget, the mounted secret, and the Kaggle wake path

Three defects found by running the GPU-rental path end to end against a 27B checkpoint, plus the
Kaggle lane's wake-on-request path.

- **A gated bundle rendered no secret when the deployment named one.** `deployment_bundle` gated the
  `modal.Secret` mount on `deployment.hf_token.is_some()` — a *reference into the panel's vault*, not
  a fact about Modal. A deployment whose secret was created directly in the operator's Modal
  workspace recorded `hf_secret_name` and no `hf_token`, so the app mounted **nothing**, vLLM started
  without `HF_TOKEN`, the gated download stalled, and the web server never opened its port: a 300 s
  boot timeout that read like a slow boot rather than a missing credential. The mount is now gated on
  `hf_secret_name.is_some() || hf_token.is_some()`. A public checkpoint still mounts nothing (an absent
  secret fails the deploy before the container starts), and a gated repo configured without its secret
  now fails loudly at `deploy` time instead of silently at request time.

- **The web-server boot budget was tuned on a model 20x smaller.** `@modal.web_server(startup_timeout=300)`
  came from a cold boot measured at ~152 s. The 27B FP8 checkpoint measured, on 2026-12-07: ~110 s to
  download 28.75 GiB, ~126 s to load it (28.51 GiB resident), and ~68 s in `torch.compile` — every boot
  was killed seconds before it could answer, and restarted from an empty disk, so no request could
  ever succeed. Now 900 s, matching the `startup_timeout` the function already used.

- **The Kaggle lane can wake a serve from a client request.** `crates/manarouter-relay/src/kaggle_wake.rs`
  (`KaggleWaker`) posts to the conductor's `/api/gpu/lanes/kaggle/serve/wake`, which submits a real
  kernel and is deduped per provider over a 15-minute window; the relay picks the waker by dialect
  (`ModalVllm` → the existing Modal waker, every other dialect → `KaggleWaker`). Also fixed here:
  `collect_log_body` read an SSE log stream frame-by-frame with an `END_OF_LOG` sentinel (the previous
  body read hung with "the kernel log body did not finish"), `ServeRunState` records the
  `kernel_session_id` so a run can be cancelled, and `POST /api/gpu/lanes/kaggle/serve/{run_id}/cancel`
  exists.

- **`MR_GPUS` defaulted to `"0"`**, restricting a serve kernel to one card and making a 14.2 GB
  checkpoint OOM on a multi-GPU host. It now defaults to empty, so every card the host grants is
  visible.

**Not fixed, and not fixable from this repository:** this Kaggle account's *accelerator* work is not
scheduled. CPU kernels pushed with the official CLI run to `COMPLETE` in ~40 s, while GPU and TPU
kernels — batch and interactive, with and without an explicit `--accelerator` — sit at `QUEUED`
indefinitely, with clean quota (`time_used 715.588s` of `108000s`, `time_reserved 0s`) and no live
session holding a slot; 98 kernels from other accounts ran in a single hour of the same window. Two
stuck GPU kernels do consume the account's `Maximum batch GPU session count of 2`, so a queued
accelerator kernel blocks further ones until it is deleted (`kaggle kernels delete <ref> -y`).
`kernels.KernelsApiService/CancelKernelSession` exists in the SDK but returns 403 for this token, and
the CLI exposes no session-kill. The wake path therefore remains **implemented and exercised at the
conductor/relay level** (endpoint returns `{"woken": true}` and submits a real kernel; dedupe and
404/400 paths are tested) while a *scheduled* GPU kernel could not be demonstrated on this account.

## 6.7. v0.3.2 (2026-12-07): a deployment's logs, and one real request from `mr doctor`

Two capabilities, both exercised against live infrastructure rather than a mock: the log action
against a real Modal app, and the doctor probe against a running relay. Neither invents a number or
a verdict it did not observe.

**`deployment-logs` reads an app instead of changing it.** `POST /api/gpu/apply` takes
`action: "deployment-logs"`, a required `provider_id` and an optional `tail` (1–5 000, default 200 —
`DEFAULT_LOG_TAIL` and `MAX_LOG_TAIL`, `crates/manarouter-conductor/src/gpu_api.rs:3157`), and runs
`modal app logs <app> --tail <n>` once per enabled account. The tail is always passed rather than
left to Modal, because `modal app logs` with no bound streams until something kills it and this call
has no way to hang up on it; it is capped because the whole tail is held in memory before the answer
is written, so an unbounded body would let one request pay for a million lines. The response is the
shape `stop-deployment` and `restart-deployment` already return — `action`, `provider_id`,
`accounts[]`, `ok`, `failed` — with `applies_on: "never"`, because `Lifecycle::mutates` is false for
a read (`:3218`). Answering `"immediately"` there would be a claim about state that was only
observed.

**An empty read is its own outcome, not a success.** `modal app logs` for an app that does not exist
exits **0** and prints nothing in a workspace that never had it, so a bare exit-status check reports
`ok` for a read that returned no evidence at all — the least useful answer available to an operator
asking why a model is failing. A row therefore requires output as well as a zero exit: one that read
nothing answers `ok: false` with `empty: true` and an `error_tail` naming the two explanations (the
app was never deployed in that workspace, or it has been stopped long enough for its logs to age out).
The key is present on every row and `false` for the mutating verbs, and an empty read counts toward
`failed`, because "read nothing" is not a result an operator should have to distinguish from success
by reading the tail.

**The app name addressed is the one that was deployed.** A deployment's Modal app name is derived from
the account and repository slugs, so adding, removing or renaming an account moves the derived name
while the published app keeps the one it was created under. A deployment in that state answered
`No App with name … found` for an app that was running and billing. `DeploymentAccountRef::app_name`
(`crates/mr-core/src/rental.rs:995`) carries the name a deploy actually used, and `deployed_app_name`
(`gpu_api.rs:3246`) prefers it over derivation — for `stop` and `restart` as much as for `logs`, since
all three address the same app. The Modal URL is deliberately not parsed back into a name: it carries
a truncated, hashed slug (`…-uncens-str-e7107f`), so parsing it would invent a name that matches
nothing.

**The field is read on every path and written on none.** `deploy-deployment` derives the name, runs
`modal deploy` and reports `bundle_id`, exit code and output tail per account (`gpu_api.rs:3120`) —
but never records the name it published, so the field is only ever filled in by hand. The rental
listing the panel reads does not include it either (`gpu_api.rs:1344` sends `id` and `enabled` per
account), and the per-account toggle writes those two fields straight back
(`panel/view-gpu-rentals.js:4152`), where `parse_deployment_accounts` rebuilds each entry from the
body it was given (`gpu_api.rs:3720`): a hand-added name is discarded by the next toggle, which is
the case the comment at `:3717` says must not happen. Until a writer exists this half rests on the
derivation test, and a drifted deployment is still repaired by editing the provider's rental record.

Six tests hold the action: the bounded tail and the absent `-y`, the empty-read rule, the
`applies_on` value, and the refusals (no `provider_id`, an out-of-range `tail`, an unknown provider)
that must answer before any CLI runs. The empty-read test reproduces the rule on two strings rather
than driving `control_deployment`, because the branch it protects sits between a subprocess and a
`json!` call.

**`mr doctor --live [MODEL]` closes the gap the offline checks cannot.** Those read paths and
metadata; none of them can say whether a request completes. `--live` creates a throwaway client key
labelled `doctor-live-probe` with the note "safe to remove", sends one `GET /v1/models` to prove the
key path and the running snapshot, and — only when a model is named — one chat completion with
`max_tokens: 8`, which may incur a provider charge. With no value the run stops after authentication
and spends nothing upstream; the model step reports itself as skipped and says how to promote the run.
A failed step makes `mr doctor` exit non-zero, because the operator asked for a request to work and
it did not.

The relay re-reads the routing snapshot on a 2 s timer, so a key written a moment ago is not visible
to it yet. That is the single most likely way this probe could fail, and reporting it as a broken
installation would be a false alarm, so the authentication step retries on `401` — eight attempts,
1.5 s apart — before it calls the key rejected. The key is removed on every path the command
completes, including a failed request and a relay that never answered; the cleanup re-reads the
configuration first so it cannot revert an edit someone else made while the probe ran, and a cleanup
that fails is reported as its own failing step naming `mr key remove <id>` rather than being
swallowed. A `SIGINT` during the probe is the one gap: no handler covers it, so a killed run leaves
the key behind — **enabled, uncapped and valid** — distinguishable from a real key only by its
`doctor-live-probe` label. The plaintext is never printed, never serialised into `--json`, and never
placed in `curl`'s argv: it travels as an `authorization` header in a 0600 file created with
`O_CREAT|O_EXCL` and read with `-K`, then deleted, because a doctor run is exactly the moment
someone is watching. The probe shells out to `curl` rather than taking a new HTTP dependency, so the
failure text is the same text an operator reproduces by hand.

`401`, `404`, `429`, `303` and `502`–`504` each get their own sentence — key not yet reloaded, no
such route, every account rate-limited, the Modal proxy redirecting while a scaled-to-zero container
boots, a bad upstream — with the relay's own words appended, bounded to 300 characters so a doctor
report pasted into an issue stays readable. `MANAROUTER_RELAY_URL` overrides the base URL when the
relay is not on the default `http://127.0.0.1:20900`. **Not built:** the panel has no button for
`deployment-logs` — its deployment row still carries `Deploy now`, `Stop`, `Restart`, `Edit` and
`Delete` — so reading a deployment's logs today means a `curl` against the conductor, and `mr` itself
has no subcommand for it.

## 6.8. v0.3.3 (2026-12-07): account priority, an honest rentals page, and two lanes made usable

Four operator requests. Three are done and verified live; the fourth is done as far as the platform
allows, and the wall is named rather than papered over.

**Account priority.** A rental account may declare `priority` (`mr-core/src/rental.rs`), a whole
number where **lower is tried first**. It lives on the account, not the deployment, because an
account is a platform credential several deployments can share. `None` sorts after every ranked
account and ties keep stored order, so a configuration written before the field existed is read in
the order its operator arranged it — that is what makes the addition non-destructive. Order is
honoured in behaviour, not just display: `accounts_in_preference_order` joins rank onto a
deployment's enabled list and is used by bring-online, stop, restart and logs. The Accounts table
leads with a Priority column and supports drag reordering; a drop rewrites the ranks of the whole
list to consecutive integers, because a half-renumbered list is how two accounts quietly end up
tied. Verified live: setting `gmail` to rank 0 moved it to the top of `GET /api/gpu/rentals`.

**The rentals page told three lies, each now fixed at the source.** Rendering the real view against
the live payload — not the hardcoded fixtures — is what exposed them:

1. **A workspace column that was always empty.** The panel read `workspace`; the conductor never sent
   it. It is in the payload now, which matters because several Modal accounts routinely point at
   different workspaces under one login, and a table showing only the id leaves them
   indistinguishable.
2. **`$0.00` for spend nobody measured.** The cell formatted `costUsd ?? 0`, so `usage: null` — the
   conductor's shape for "nothing was attributed to this account" — printed as a confident zero,
   contradicting the file's own rule that absent is not zero. It now reads *no spend recorded*, and
   a ceilinged account with no measurement shows a dash against its ceiling with an empty bar.
3. **No endpoint at all.** The URL is the one value on a deployment row that gets pasted elsewhere.
   A live URL now gets a copy button; a record that has never been deployed carries a
   placeholder-derived URL and is labelled *resolved from the account at request time* rather than
   offered as an address that does not resolve.

**The Kaggle lane can free a stuck kernel.** A queued accelerator session holds one of the account's
two batch GPU slots, so two stuck kernels block every later push and the lane cannot recover on its
own. Nothing in Kaggle's API can free one: MCP `cancel_notebook_session` answers `Permission
'kernelSessions.cancel' was denied`, and `api.kaggle.com` refuses `DeleteKernel` from a token that
did not create the kernel. `POST /api/gpu/lanes/kaggle/kernels/delete` therefore shells out to the
one client that can (`kaggle kernels delete <ref> -y`), with `env_clear` so no ambient token or
proxy can steer the identity, and the row is scrubbed of the token before it is returned. Verified
live: a real QUEUED kernel deleted, `ok: true`, `exit: 0`, gone from the account list; and
account-scoped, since the same ref under the wrong account answers Kaggle's 403 faithfully. Two bugs
were found on the way — one the subagent's (the resolver answered a bare `kaggle` while the child ran
with a cleared environment, which clears `PATH`, so a working install failed with ENOENT) and one
pre-existing and **not fixed**: serve records are written with a caller-supplied `username`, so a job
whose `username` is not the account's own identity records a ref that 403s. That is a separate defect
with its own fix.

**Colab refreshes.** `specs` answered a bare `401` because the stored grant was never renewed. There
is now a pre-flight refresh and a refresh-and-replay on a credential refusal, classified through
`is_permanent` so a dead grant reports `relogin_required` rather than a 401 the operator cannot act
on. Verified live: the answer moved from `401` to `403`, which is the refresh working. **What remains
is not ours to fix:** consumer Colab pins its own quota project on every call, and no third-party
client may borrow colab-cli's `1014160490159`. A grant carrying no `quota_project` cannot list specs,
and a fresh sign-in does not change that; the operator must point `quota_project` at a Cloud project
they own with the Colab API enabled. The refusal is now `colab_quota_project_denied` with that
sentence in it, instead of Google's raw 403. Also fixed: `login/complete` passed the provider id
where the session id belongs, so every successful sign-in 500'd *after* storing the grant.


## 6.9. v0.3.5 (2026-12-09): correctness closes, a size pass over the hot crates, and a live e2e

Round 3 of the plan, in three movements — correctness fixes, a size/dedup program, and the first
full e2e pass against an isolated relay — all verified before the switch.

**Correctness (each with tests):** the §4 items closed in order — (1) the config reloader's
security gate re-checks `keyless_bind_is_allowed` on *every* reload, not only at boot, so a config
edit that would leave a keyless relay exposed now refuses the table swap; (2) the proxy egress is
fail-closed per the standing D4 decision: a tunnel that fails ends the request 502
`proxy_error` — no direct fallback, no reroute — and the old fallback test pins the new contract;
(3) SSE edge cases on the OpenAI surface: a bare `data:` frame (no space) and an unterminated final
frame both survive translation, with the pending frame flushed at body end; (4) the realtime route
kinds split: a key scoped to `realtime.client-secrets` opens the socket but answers 403
`key_scope_refused` on `/v1/realtime/calls`, enforced at the router with zero upstream dials.
Late-credential rotation: a credential rewritten in the vault is picked up on the *next* request
after a reload, signature-checked, with no restart.

**Size program (§5, net ≈ −1,900 lines with zero behavior change):** the snapshot codec's body is
now one serde JSON document inside the unchanged 32-byte frame — magic, version, digest and
checksum all preserved; `SNAPSHOT_VERSION` is 33 and a stale snapshot recompiles from config as
the normal loader path (proven live: a v33 frame written by a real relay, a corrupted frame
refused by checksum and rebuilt). `usage_queue` (dead since the SQLite writer replaced it) removed
with the live accounting paths kept — e2e shows `key_usage` rows still landing. Modal-CLI helpers,
local API plumbing, base64/percent codecs and the quota fetchers' `to_number`/`declared_base_url`
all deduplicated into their owning modules; the fetcher error wordings deliberately stay
per-provider. Two rejections are recorded with reasons: the merged OpenAI-normalization pass
(would skip the role rewrite when the tool-choice strip fires) and the lazy credential
resolution (changes which failure surfaces first). `GET /v1/models/{model}` and its delete sibling
now resolve one row (`listed_model_row`) instead of building the full listing with its learning
probes, pinned row-for-row by an equivalence test.

**E2E, live (16 checks, isolated dirs, no modal, zero cost):** cold-start recompile, chat and
Anthropic-message round trips with the vault credential verified by signature match (values never
printed), hostile-framing SSE, snapshot write/refuse/rebuild, rotation without restart, the dead
proxy 502, the realtime scope split, panel API health with no secrets in output, parallel load
with failover behaving as designed. One tooling gap recorded, not blocking: `mr doctor --live`
probes port 20900 hardcoded and cannot target a non-default relay; its throwaway key was
correctly refused by the live relay and cleaned up.

## 6.10. v0.4.1 (2026-12-11): inference engines, the GGUF probe, monthly spend caps, and the switching demo

Four capabilities, all verified by tests against the real code paths (the engine table, the
relay's admission layer, and a failover harness driving the real `ModalWaker`); the two
newly-catalogued engines are the deliberate exception and are marked unverified below.

**Inference engines per deployment.** `RentalDeployment` carries `engine`
(`crates/mr-core/src/gpu/engine.rs`), defaulting to `vllm` and omitted from the wire form when
default, so pre-engine configs load unchanged. Known ids: `vllm`, `llamacpp`, `basalt`,
`maya`; any other word deserialises as `custom:<slug>` rather than failing, so a config
written by a newer release still loads. **vLLM behaviour is unchanged** — same bundle, same flags,
same `vllm/vllm-openai:v0.24.0` image — and the vLLM branch of `serve_command` is pinned
byte-for-byte to the conductor's generated command by a golden test on each side
(`the_vllm_bundle_matches_mr_cores_serve_command_byte_for_byte`). **llamacpp** serves the GGUF
from Hugging Face via `-m` with the pinned llama.cpp build `b12969` (the bundle downloads the
two release tarballs at image build; flags `-c`/`-np`/`-ctk`/`-ctv`/`-ngl` verified
against that build's server README, lines 71–72 and 85). **basalt** (`bin/basalt serve`,
`.basalt` packs, NVFP4/STQ, Blackwell sm_120/121, CUDA 13) and **maya** (per-model builds,
`setup.sh`, GGUF tiers XS/S/M/L or EXL3) are **catalogued best-effort with UNVERIFIED notes
surfaced in the panel catalog** — their serve commands are documented shapes, not verified ones,
and no deployment should be built on them before a live check. Advanced fields:
`model_file` (required for llamacpp), `gpu_utilization` (0.1..=1.0, vLLM-only in effect),
`command_override` (the operator's exact command, shlex-split, run verbatim), plus the existing
`startup_flags`. `GET /api/gpu/catalog` now returns the engine table.

**GGUF probe.** `POST /api/gpu/probe` on a repository that weights one `.gguf` file reads the
GGUF header — a Range request for the first 16 KiB, never a full download — and reports the same
`ArchFacts` shape the `config.json` path produces, with the source noted as
`gguf-metadata`. A repo listing several unnamed `.gguf` files probes nothing and lists the
files in a warning instead of guessing which one was meant.

**Monthly per-model spend caps.** A deployment may declare `monthly_cap_usd`
(`crates/mr-core/src/rental_caps.rs`; stored in the rental extra, no store or snapshot-format
change): absent = uncapped, zero = capped immediately, negative refused at the API. Enforcement
is in the relay **before dialling** (`attempt_step`): month-to-date attributed GPU spend ≥ cap →
the provider is skipped with reason `spend_cap_exceeded` (sticky preference cleared, combo
fallback taken). The window is the UTC calendar month. The month-to-date read is deliberately
uncached — a TTL would admit the very request that crosses the cap — and the reasoning is
documented in [25-gpu-rentals.md](25-gpu-rentals.md) §4.7. The conductor's rentals page shows the
cap, the month spend and the window label per deployment.

**Switching/holding demo and failover harness.** `scripts/gpu-switching-demo.py` (stdlib only,
read-only — one `GET /api/gpu/rentals`, `--base-url`/`--json`) prints accounts/priority,
deployments with their per-account toggles, month cap and spend, and the switching-rules narrative
read off the live data. `crates/manarouter-relay/src/rental_failover.rs` is a scripted harness
driving the **real** `ModalWaker` through `with_runner` (a fake deploy runner, so no CLI and
no network): the bundle and credential gates, in-flight dedup and the 30 s
`MIN_DEPLOY_INTERVAL` are all exercised on the same code path the production wake uses, and the
scenario proves priority order, toggle holds, spend-cap skips, container-death failover and
cap-reset return. 40 tests.

**Colab login polish.** The panel's sign-in flow gained a `quota_project` option, status
polling, and a suggested prefill for the Add-account form; `quota_project_note` explains the
default-project 403. The endpoint surface is documented in
[26-gpu-lanes.md](26-gpu-lanes.md), which was updated alongside this work.


## 7. Why this file is in the repository

A reader deciding whether to use this project needs to know which of its sentences are backed by
running code. Putting that question in one place, with a command beside each answer, is cheaper for
them than discovering it one 404 at a time.
