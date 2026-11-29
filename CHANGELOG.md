# Changelog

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
