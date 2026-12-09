# Changelog

## v0.4.0

Two operator-facing features: named model plans, and the mistral-vibe-api budget fallback.

### Added

- **Named model plans.** A provider can define named plans (`model_plans`, each with an id,
  optional label and a model list), and an account carries just a plan tag (`model_plan`). The
  compiled snapshot resolves the tag to a gate: an account on a plan only serves the models the
  plan names. An account without a plan keeps serving everything its allow/deny lists permit —
  every pre-existing configuration routes exactly as before.
  - Plans are filters, not exclusive assignments. Where two plans name the same model, the
    normal candidate order still decides (priority, strategy order, health, prefer-free-first):
    the first account in order with quota serves.
  - The gate composes with allow/deny lists: deny wins, then the plan, then the allow list. A
    plan is necessary, not sufficient — it narrows what the allow list already permits.
  - CLI: `mr account add ... --plan <id>`, `mr account set-plan <provider> <account> <plan>`
    (with `--clear`), `mr provider plan add/list <provider> ...`. Unknown plan ids are refused
    with the known list printed.
  - Panel: a Plan column on accounts (inline editing), a plan selector on the add-account form,
    and a Model plans section per provider. Account model chips show plan-gated models as
    not eligible with the reason.
- **mistral-vibe-api falls back from the vibe budget to the api budget.** When the relay itself
  chose vibe billing for a request (the client did not name a `metadata.call_source`) and the
  upstream answers 2304 `billing_vibe_budget_exhausted`, the relay flips the billing to
  `api` and dials again in the same request. One extra round trip while the vibe bucket is
  spent buys automatic return to subscription credits the moment the bucket resets or is topped
  up. The api bucket's own refusals (2303/2314) are terminal as before; `-vibe-free` models never
  fall back; a client-supplied `call_source` is never flipped.

### Changed

- Docs: model plans in the configuration, key-selection and panel guides; the mistral-vibe-api
  provider guide documents the measured billing buckets and the fallback.
- One passthrough copy, one honest proxy doc (misc cleanup).

## v0.3.5

Round 3 of the plan, all of it verified before the switch: correctness closes, a size pass over
the hot crates, and the first full end-to-end pass against an isolated test relay.

### Fixed

- **The config reloader re-checks keyless-bind safety on every reload, not only at boot.** An edit
  that would leave a keyless relay exposed now refuses the table swap instead of waiting for the
  next restart.
- **Proxy egress is fail-closed, per the standing D4 decision.** A tunnel that fails ends the
  request with HTTP 502 `proxy_error` — no direct fallback, no reroute to another provider. The
  old fallback test pinned the wrong behavior; it now pins the contract.
- **SSE edge cases on the OpenAI surface.** A bare `data:` frame (no space after the colon) and
  an unterminated final frame both survive translation, and the pending frame is flushed at body
  end rather than dropped.
- **The realtime route kinds split.** A key scoped to `realtime.client-secrets` opens the socket
  but answers 403 `key_scope_refused` on `/v1/realtime/calls` — enforced at the router, with zero
  upstream dials on the refused path.
- **A credential rewritten in the vault is live on the next request.** The vault signature is
  re-checked on reload; no restart is needed to rotate an account credential.
- **`mr doctor --live` probes the relay the configuration actually names** (`relay.host`/`relay.port`),
  overridable with `--relay-url` or `MANAROUTER_RELAY_URL`, instead of a hardcoded port 20900.
- Model-scan escapes, boolean delimiters, and multipart line-ending edge cases; SIGINT/SIGTERM
  during `mr serve`'s backoff sleep now interrupt the backoff.

### Changed

- **The routing snapshot's body is one serde JSON document** inside the unchanged 32-byte frame
  (magic, version, digest, checksum all preserved). `SNAPSHOT_VERSION` is 33; a stale snapshot
  recompiles from config as the normal loader path. Roughly 1,400 lines of hand-rolled codec gone.
- **Dead `usage_queue` family removed** (−457 lines); the live accounting paths
  (`record_key_usage` and friends) are untouched and verified end-to-end.
- **Deduplicated**: Modal-CLI helpers (gpu_api), the relay's local API plumbing (new `local_api`
  module), base64/percent codecs, and the quota fetchers' `to_number`/`declared_base_url`/
  `number_keys`. Per-provider error wording is deliberately preserved.
- **`GET /v1/models/{model}` resolves one row** instead of building the full listing with its
  learning probes; pinned row-for-row against the listing by an equivalence test.

### Removed

- `panel-lab/` and `tools/panel-lab/` (an untracked, diverged duplicate of `panel/`; the real
  panel's suite passes standalone), the stale root `HANDOVER.md` (superseded by
  `docs/HANDOVER-2026-11-30.md`, still in git history), and the round-3 scratch directories.

## v0.3.0

The release where the router stops lying to clients about time and tokens.

### Fixed

- **A silent rate-limit hold no longer outlives its usefulness.** A throttled
  step with no later combo step used to keep the full `max_total_hold_ms`
  budget (default two minutes) on the theory that waiting was the only answer it
  had. Measured on antigravity it was not an answer: a single-step combo
  absorbed a 429 every ten seconds for the whole budget and then failed anyway,
  with the client having received no bytes at all. The 15-second ceiling now
  applies whether or not a sibling step exists, and the sleep is bounded by the
  remaining budget so the loop cannot overshoot by one poll interval.
- **The generation-cap clamp reaches where Gemini actually puts the value.**
  `clamp_generation_caps` only looked at top-level snake_case fields
  (`max_tokens`, `max_output_tokens`). Gemini and Antigravity spell the same cap
  `generationConfig.maxOutputTokens`, nested, and the antigravity translator
  injects a 262144 default for every model on the provider — so the 21 of its 34
  models that declare a lower ceiling had the whole request refused with
  `max_tokens: 262144 > 128000`. The clamp now reaches both the top level and
  the Cloud Code envelope's `request` object.
- **Token usage reconciles with the total the provider reports.** Gemini bills
  thinking under `thoughtsTokenCount` and already counts it in
  `totalTokenCount`, but `candidatesTokenCount` excludes it. Passing the
  candidate count through as `completion_tokens` left the components summing to
  less than the total (36 + 5 against a stated 88). The thinking share is now
  folded into `completion_tokens` and surfaced separately under
  `completion_tokens_details.reasoning_tokens`.
- **A bad config is recoverable, never destructive.** The relay starts degraded
  and serves, the panel locks the affected surfaces, and the suggested fixes can
  be approved in one click or applied by hand.
- **The status decides a RESOURCE_EXHAUSTED refusal.** Google answers that code
  for both a spent window and a short per-minute throttle; a 429 is held and
  re-probed, anything else fails over.
- **A named plan allowance is not a model-wide spend.** A refusal that names a
  plan allowance parks the plan, not every model behind the provider.
- **Cursor, Mistral and Google corrections.** Streaming thinking blocks in the
  pivot-to-Anthropic adapter, embeddings/ocr/speech on Mistral, and Google
  account verification surfaced as a clickable login step.

### Hardened

- The vault flushes a written secret before returning and rolls back the
  in-memory entry when the flush fails, so a transient I/O error cannot leave it
  dirty and brick later reloads. First-start key creation uses
  `O_CREAT|O_EXCL` at 0600, so two concurrent starts cannot overwrite each
  other's freshly minted key.
- The installer gained `--systemd-user`, `--tailnet`, `--relay-host`,
  `--control-host`, `--preserve-config` and `--from-checkout`, and refuses a
  missing option value instead of consuming the next argument.

### Added

- Antigravity serves the Gemini and Claude roster through the captured CLI wire
  identity, including `gemini-4-hydrogen-*` with per-tier thinking levels.
- GPU rentals on Modal: an `@app.server`-based vLLM deployment that survives
  cold start, measured throughput and memory in `deploy/modal-vllm-qwen38`, and
  multi-account credential routing.

### Known limits

- Prefix caching gives no speedup on the served Qwen3.8 hybrid `linear_attn`
  model; measured 1.00-1.03x.
- MTP acceptance is 50.5% at three speculative tokens against 59.9% at two, and
  three tokens costs 306s of cold start against 123s.
