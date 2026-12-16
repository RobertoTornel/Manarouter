# GPU rental platform implementation guide

_Simplify, then add lightness_

This is a code map and implementation checklist for adding a rental platform or changing one. The current conductor adapter is [`gpu_api.rs`](../../crates/manarouter-conductor/src/gpu_api.rs); the rental data model is [`rental.rs`](../../crates/mr-core/src/rental.rs), GPU facts and algorithms are under [`mr-core/src/gpu`](../../crates/mr-core/src/gpu/mod.rs), relay job orchestration is [`jobs.rs`](../../crates/manarouter-relay/src/jobs.rs), and panel rental rendering lives in `panel/`.

## Part 1 — Define capabilities before code

Write down whether the platform supports serving, finite jobs, account-scoped deployment, logs, stop/restart, and remote cleanup. Serving requires a reachable endpoint and a lifecycle contract; a notebook that can run code is not automatically a serving platform. Kaggle has a notebook-based serving lane and finite kernel jobs; Modal supplies the generated deployment path.

Decide which credential authenticates each operation. Keep platform account credentials separate from Hugging Face download tokens and from client API keys. Store secrets in the vault and configuration as references. Validate credentials according to the platform's shape; do not apply Modal's split-token validation to opaque Kaggle credentials.

## Part 2 — Wire the platform into the conductor

Add the platform to the rental platform model and catalog/capability responses. Extend account creation and rotation/deletion paths in `gpu_api.rs`, including vault writes and account references. For CLI-backed operations, resolve the executable explicitly, construct a cleared child environment with only the intended account credential and scratch home/config, scrub secrets from captured output, bound arguments and output sizes, and return per-account results.

Implement apply actions for only the operations the platform actually supports. Keep create-account separate from create-deployment. Validate deployment GPU, quantization, KV dtype, engine and other inputs against catalog data before writing config. Generated templates should contain references/names for secrets rather than secret values. A saved provider record is not proof that a remote deployment is live.

For cleanup, identify which remote resources the action terminates and which records it removes. Account deletion, provider deletion, deployment stop and remote session deletion are different operations. Report partial failures; do not claim teardown completed from a local config change alone.

## Part 3 — Connect relay behavior and billing semantics

Serving integrations must produce a routable provider endpoint with the existing relay's limits and accounting metadata. The relay enforces rental KV-token admission and monthly spend caps from recorded usage; neither substitutes for provider-side billing controls. Idle cooldown/scale-to-zero settings affect remote lifecycle, while an explicit stop action is the operator's teardown control.

For job platforms, implement the relay backend lifecycle and any conductor operations needed for platform account context or cleanup. Kaggle's optional cold-wake RPC is a relay-to-conductor coordination path for its notebook serving lane. Modal serving does not call that RPC: its endpoint's direct platform wake behavior handles cold containers. Keep these paths distinct in configuration, errors and tests.

## Part 4 — Hardware facts, sizing, and templates

Put GPU identifiers, memory, prices, architecture requirements, quantization support, KV dtypes and engine compatibility in the core GPU catalog with source/provenance. Unknown support must remain unverified. Keep sizing and requantization logic pure and deterministic so it is testable without a GPU or network.

Serving templates should derive command flags from the engine specification, validate GPU/CUDA compatibility, and include the selected model, concurrency, context, KV dtype, mode and cooldown. Check that the generated bundle agrees with the platform's port and concurrency semantics. Requantization is a separately reviewed job/recipe; never silently transform a checkpoint as part of deployment creation.

## Part 5 — Panel, CLI, and test coverage

Update the panel's account/deployment forms and rental view only after the API contract is defined. The view should show capability, state, endpoint, GPU/model settings and spend/cap information without exposing credentials. CLI commands should call the same API actions and clearly distinguish record creation from remote deployment or teardown.

Add offline tests at each boundary: core catalog/sizing/quantization, conductor validation and vault references, generated bundles, account-specific child environment and output scrubbing, relay job lifecycle, and panel model/view behavior. Test unsupported actions as explicit refusals. Use mocked commands/services for success, empty output, timeout and partial failure. Live platform checks can incur cost or alter remote state and are not ordinary tests; run them only with explicit operator consent.
