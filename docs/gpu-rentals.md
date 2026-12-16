# GPU rentals

_Simplify, then add lightness_

This manual follows the implementation: the conductor manages platform credentials and deployment records; the relay routes requests to serving endpoints and accounts for usage. GPU catalog, sizing, quantization and engine rules are pure code in [`mr-core::gpu`](../crates/mr-core/src/gpu/mod.rs). HTTP adapters are in [`gpu_api.rs`](../crates/manarouter-conductor/src/gpu_api.rs). The deployment data model is [`rental.rs`](../crates/mr-core/src/rental.rs).

## Part 1 — The pieces and their boundaries

A rental account is a platform credential without a model. A deployment is a model on a GPU, attached to an account and stored as a normal provider with rental metadata in `Provider.extra["rental"]`. This lets the relay use its normal provider routing and usage path. Hugging Face credentials are separate records because they authenticate repository downloads, not the rental account.

The implemented platforms are defined by `RentalPlatform::KNOWN` (`modal`, `kaggle`, `colab`). Modal deployments use the direct serving integration; Kaggle and Colab also have lane-specific serving/job capabilities. Do not infer platform support from a UI label: check the enum, `GET /api/gpu/catalog`, and `GET /api/lanes` for the actual per-platform operations and refusals.

## Part 2 — Start with the catalog and probe

The conductor exposes `GET /api/gpu/catalog`, `POST /api/gpu/probe`, `GET /api/gpu/rentals`, and `POST /api/gpu/apply`. The catalog is the source of valid GPU, engine, quantization, KV dtype and template choices. The probe inspects a Hugging Face repository and reports architecture facts, supported choices, fit estimates and confidence; unknown facts remain unknown rather than being presented as verified.

Sizing separates weight memory from the KV cache. Parameter count times the selected quantization's bytes per parameter estimates weights; architecture and KV dtype determine cache cost, with overhead and GPU memory utilization applied by the sizing code. The resulting KV-token budget is the relay's admission limit, not a requests-per-second promise. Longer contexts and concurrent sessions consume more of that pool. Treat catalog estimates as planning inputs and validate with an actual workload before scaling up.

Quantization support is catalogued per GPU. A declared checkpoint quantization is detected from repository metadata; asking to change it yields a requantization plan/recipe, not a hidden conductor-side conversion. Requantization plans specify source and target formats, a suitable GPU path and estimated GPU-hours. Review and run that work separately. The serving bundle must match the artifact's actual format.

## Part 3 — Create credentials and deployment records

Use the panel's GPU rentals flow or the conductor apply API. `create-account` records a platform account and puts credentials in the local vault; config keeps references, not secret values. Modal uses distinct credentials for proxy requests and for Modal CLI/API operations. Kaggle uses its opaque API token. Never interchange these or put them in a command argument or generated bundle.

Add a Hugging Face token only when a model repository requires it. Then create a deployment with account, repository, mode, GPU, GPU count, engine and validated serving settings. Modal supports the generated vLLM serving bundle and the supported engine/template choices returned by the catalog. Review the generated bundle and deployment details before running it: creating the record does not itself mean a GPU is running.

Deployment identity includes account, repository, mode, card and GPU count. This permits separate streaming and batch deployments or the same model on multiple accounts. An account may carry multiple deployments. Monthly spend caps, when set, are calendar-month UTC caps per provider/model pair; the relay consults the usage ledger before dialing and the panel reports attributed spend. They are an admission guard based on recorded usage, not a provider-side billing limit.

## Part 4 — Deploy, serve, and manage lifecycle

The usual Modal path is prepare, review, then explicitly deploy. The conductor can generate the `modal_app.py` bundle and command, and `deploy-deployment` invokes the local Modal CLI under the selected account's credential. Modal deployment and stop/restart/log actions are explicit apply actions. A stopped app releases its containers; deleting a local account or provider record is a separate configuration operation and should not be mistaken for stopping remote resources.

The generated serving template sets the engine command, model, GPU, concurrency, context and scale-down behavior. Streaming and batch are separate modes. Batch fill policy controls when work is dispatched; `full` may wait for a complete batch, while timeout mode sends a partial batch after its configured interval. Fit is checked against the configured batch size or streaming sessions. Review generated values and costs before deploying.

Modal's scale-down cooldown is an idle lifecycle setting; it is not a guaranteed spend ceiling. The deployment's monthly cap is enforced by relay admission and does not terminate an already-running Modal app. Stop the deployment explicitly when it should no longer consume rental resources. Logs are available through the conductor's `deployment-logs` apply action; an empty log result can mean the app has not deployed in that workspace.

Kaggle's serving lane publishes a temporary tunnel from a notebook kernel. The optional relay waker sends `POST /api/gpu/lanes/kaggle/serve/wake` to the local conductor when a request finds the Kaggle provider cold; the conductor accepts the wake request and starts the lane. A per-provider interval coalesces bursts, and the request is held through the cold-start budget. This is separate from the Modal path: Modal's endpoint directly wakes a scaled-to-zero app through the platform integration, without a relay-to-conductor RPC. Kaggle also supports finite kernel jobs; see [`gpu-jobs.md`](gpu-jobs.md).

## Part 5 — Adding a platform or changing the implementation

Follow the existing platform branches in [`gpu_api.rs`](../crates/manarouter-conductor/src/gpu_api.rs): add the platform identity and credential validation/storage path, keep account secrets in the vault, expose only supported capabilities in catalog/lanes, and reject unsupported serving or lifecycle operations with a clear reason. Add a real adapter only for a documented platform API/CLI; do not make a platform appear to serve because it can run a notebook.

Update the pure catalog and sizing data in [`mr-core/src/gpu`](../crates/mr-core/src/gpu/mod.rs), the conductor request/response path, and the panel model/view as needed. Ensure the relay behavior is consistent with the new platform's actual endpoint or job semantics. Add focused offline tests for validation, catalog facts, generated templates and lifecycle refusals/results. Existing tests in the Rust modules and `panel/test/gpu-*` cover those boundaries. Do not use a live rental or provider call as a routine test; live checks can start billable compute and require explicit operator consent.

## See also

- [GPU jobs](gpu-jobs.md)
- [Rental platform implementation guide](guides/gpu-rental-platform.md)
