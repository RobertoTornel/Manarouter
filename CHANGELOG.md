# Changelog

## v0.4.1

The GPU-rental overhaul: inference engines per deployment, Colab sign-in polish, monthly spend
caps, and a demonstrable account-switching/holding harness.

### Added

- **Inference engines per deployment.** A rental deployment now carries an `engine`
  (vllm — the unchanged default — llamacpp, basalt, maya, or any custom id). The catalog exposes
  each engine's model-file kind, KV vocabulary, quant vocabulary, and notes; the bundle generator
  builds the serve command through one shared `serve_command` (vLLM bundles are byte-for-byte
  unchanged, pinned by a golden test). Advanced fields: `model_file` (required for llamacpp),
  `gpu_utilization` (0.1–1.0), `command_override` (the operator's exact command, run verbatim).
  basalt and maya are catalogued best-effort with their unverified parts named, never invented.
- **GGUF probe.** `POST /api/gpu/probe` on a GGUF repository parses the GGUF header (a Range
  request for the first 16 KiB — the file is never downloaded whole) into the same architecture
  facts the config.json path produces, with `arch.source = "gguf-metadata"`. A repository with
  several unnamed .gguf files lists them and probes nothing.
- **Monthly per-model spend caps.** A deployment can declare `monthly_cap_usd` (absent = uncapped,
  zero = capped at once, negative refused). The relay enforces it before dialing: month-to-date
  attributed GPU spend at or over the cap skips the provider with the reason `spend_cap_exceeded`.
  The window is the UTC calendar month; the read is deliberately uncached (a TTL would admit the
  request that crosses the cap). The rentals page shows cap, spend, and window on the row.
- **Colab sign-in, finished.** The panel's Sign in with Google flow accepts an optional
  `quota_project` up front (avoiding the guaranteed first-call 403 with Google's colab-cli
  project), polls a non-blocking status route instead of holding a 10-minute request, prefills
  the Add-account id/label from the signed-in identity, and always surfaces the note when the
  default project was stored.
- **Switching/holding demonstration.** `scripts/gpu-switching-demo.py` (read-only, stdlib)
  narrates the live account roster, toggles, and spend caps; a 40-test scripted harness in the
  relay drives the real `ModalWaker` through a fake deploy runner and proves the switching rules:
  priority order, toggle holds, spend-cap skips, container-death failover, and cap-reset return —
  with no real GPU anywhere.
- **Rebuilt `#/gpu-rentals` panel.** The view was deleted and rebuilt around one dialog:
  Platform → GPU → Serving engine → Model (drag-drop a repository) → Quant → Stream/Batch →
  Context, with the max concurrency derived live from real VRAM beneath it, and an Advanced
  disclosure (cache quant, requantize, a red non-approved-N warning, GPU utilization, and the
  exact command the server will receive, live). Deploy, stop, restart, and logs are panel
  buttons; nothing in the flow requires the command line.

### Fixed

- The GGUF multi-file probe warning no longer contains stray interior whitespace.

## v0.4.0
