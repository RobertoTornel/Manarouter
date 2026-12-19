# GPU rentals

_Simplify, then add lightness_

This manual follows the implementation: the conductor manages platform credentials and deployment records; the relay routes requests to serving endpoints and accounts for usage. GPU catalog, sizing, quantization and engine rules are pure code in [`mr-core::gpu`](../crates/mr-core/src/gpu/mod.rs). HTTP adapters are in [`gpu_api.rs`](../crates/manarouter-conductor/src/gpu_api.rs). The deployment data model is [`rental.rs`](../crates/mr-core/src/rental.rs).

## Part 1 — The pieces and their boundaries

A rental account is a platform credential without a model. A deployment is a model on a GPU, attached to an account and stored as a normal provider with rental metadata in `Provider.extra["rental"]`. This lets the relay use its normal provider routing and usage path. Hugging Face credentials are separate records because they authenticate repository downloads, not the rental account.

The implemented platforms are defined by `RentalPlatform::KNOWN` (`modal`, `kaggle`, `colab`). The panel creates Modal serving deployments. Kaggle supports serving through its notebook lane API, and Colab supports notebooks and finite jobs. See `GET /api/gpu/catalog` and `GET /api/lanes` for each platform's operations.

## Part 2 — Start with the catalog and probe

The conductor exposes `GET /api/gpu/catalog`, `POST /api/gpu/probe`, `GET /api/gpu/rentals`, and `POST /api/gpu/apply`. The catalog is the source of valid GPU, engine, quantization, KV dtype and template choices. The probe inspects a Hugging Face repository and reports architecture facts, supported choices, fit estimates and confidence; unknown facts remain unknown rather than being presented as verified.

Sizing separates weight memory from the KV cache. Parameter count times the selected quantization's bytes per parameter estimates weights; architecture and KV dtype determine cache cost, with overhead and GPU memory utilization applied by the sizing code. The resulting KV-token budget is the relay's admission limit, not a requests-per-second promise. Longer contexts and concurrent sessions consume more of that pool. Treat catalog estimates as planning inputs and validate with an actual workload before scaling up.

Quantization support is catalogued per GPU. A declared checkpoint quantization is detected from repository metadata; asking to change it yields a requantization plan/recipe, not a hidden conductor-side conversion. Requantization plans specify source and target formats, a suitable GPU path and estimated GPU-hours. Review and run that work separately. The serving bundle must match the artifact's actual format.

## Part 3 — Create credentials and deployment records

Open **GPU rentals → Add account** to store credentials in the local vault. For Modal, enter the workspace and the two pairs you use:

- **Token ID** (`ak-…`) and **Token Secret** (`as-…`) authenticate the Modal API and CLI for deployments and lifecycle commands.
- **Proxy ID** (`wk-…`) and **Proxy Secret** (`ws-…`) authenticate inference requests to the deployed endpoint.

Fill both fields in a pair or leave both blank. Kaggle takes one opaque API token. See the [credential storage path](../crates/manarouter-conductor/src/gpu_api.rs).

For Google Colab, choose **Sign in with Google**. If the callback page fails to load, copy the full URL from the browser's address bar and use **Callback URL**. After sign-in, Manarouter picks a Google Cloud project the account can use. It prefers a project with the Colab API already enabled and enables the API when needed. A project you provide before signing in takes priority. You can also choose a project or enter its ID and select **Enable Colab API** yourself.

If project discovery confirms that your Google account has no Cloud projects, Manarouter automatically creates a project named **Manarouter Colab**, enables the API, and saves it as the quota project. Google checks [project creation permissions](https://docs.cloud.google.com/resource-manager/docs/creating-managing-projects). Repeat sign-ins preserve the saved quota project for the same Google account. If activation fails, the project stays selected so you can retry **Enable Colab API**. You can also use **Create project and enable Colab API** directly.

For a saved account, open **Quota project** in its row to run the same setup. If an administrator already enabled the API, **Save quota project** sets it directly. The [Google Cloud Console](https://console.cloud.google.com/apis/library/colaboratory.googleapis.com) can be used when Google requires an administrator or additional setup.

Choose **View Colab GPUs** beside the account controls to check the accelerator models, runtime shapes, and eligibility that Google returns for the signed-in account. The same action appears if you choose Colab in **Add model**. The Colab lane exposes notebook runtimes and finite jobs. **Add model** creates a relay inference deployment, which the Colab lane cannot expose as a serving endpoint.

**Create Colab notebook** generates a notebook you run in Google Colab. Open **GPU rentals → Add model → Colab** and choose **Create notebook**, or use **GPU rentals → Create Colab notebook** directly. The dialog defaults to the **llama.cpp (GGUF)** notebook type, with **Transformers** and **Custom Python** also available; a **GPU** choice, the model fields with an optional exact GGUF file, Quant, Cache quant, Context and Max output tokens, or Python code for Custom Python, then **Download notebook** saves the `.ipynb` file.

When signed in, **Load eligible GPUs** fills the GPU choices from the existing Colab specs API (`GET /api/gpu/lanes/colab/specs`), the runtime specs Google reports for the account. A generic GPU choice stays usable without sign-in. The selected GPU is a visible preference recorded in the notebook; the exporter does not request or allocate hardware, and the operator selects the accelerator in Colab's runtime settings. Google allocates a GPU when the operator opens or imports the `.ipynb` in Colab and runs it. Notebook inference is finite interactive text generation, not a serving endpoint. Colab's managed runtimes forbid remote proxies (see the [Colab FAQ](https://research.google.com/colaboratory/faq.html)), so a Colab notebook cannot back a relay provider the way a Modal deployment does. The [Create Colab notebooks](guides/colab-notebooks.md) guide walks an example. The notebook lane has no serving form: a Colab notebook runs finite generation inside Google's managed runtime, and there is no managed tunnel out of Colab. Offline, `mr notebook create --llama-cpp --model owner/gguf-repo --quant Q4_K_M --cache-quant q8_0 --context 4096 --gpu T4 > model.ipynb`, `mr notebook create --model owner/repo --gpu T4 > model.ipynb` or `mr notebook create --script task.py --gpu T4 > task.ipynb` writes the same notebook without contacting any service.

**Add model → Kaggle** offers the same two actions. **Create notebook** opens the same download dialog as Colab — a **GPU** preference, the **llama.cpp (GGUF)** default notebook type with **Transformers** and **Custom Python** also available, the model fields with an optional exact GGUF file, Quant, Cache quant, Context and Max output tokens, or Python code for Custom Python — and **Download notebook** saves the `.ipynb` file. Manarouter does not upload it: importing and running the notebook are operator actions in Kaggle (see the [Kaggle Notebooks docs](https://www.kaggle.com/docs/notebooks)). The GPU choice is again a visible preference only; the operator selects the session's accelerator in Kaggle's notebook settings. See [Create Kaggle notebooks](guides/kaggle-notebooks.md). The other action, **Serve model**, is the serving lane described in Part 4.

Open **GPU rentals → Add model → Modal**, select a **Modal account**, and choose the GPU and model repository. Add a Hugging Face token if the repository requires one. Set the engine and serving options, then select **Add model** to save the deployment. If the combined workspace and app name exceeds the 63-character hostname label limit, the create-deployment API requires the endpoint URL printed by Modal.

Deployment identity includes account, repository, mode, card and GPU count. This permits separate streaming and batch deployments or the same model on multiple accounts. An account may carry multiple deployments. Monthly spend caps, when set, are calendar-month UTC caps per provider/model pair; the relay consults the usage ledger before dialing and the panel reports attributed spend. They are an admission guard based on recorded usage, not a provider-side billing limit.

## Part 4 — Deploy, serve, and manage lifecycle

Select **Deploy** on the saved row under **Deployments**. The conductor generates the `modal_app.py` bundle and runs the Modal CLI under the selected account's credential. The CLI must be on the conductor service's PATH. Use **Stop** to release the remote app's containers.

The generated serving template sets the engine command, model, GPU, concurrency, context and scale-down behavior. Streaming and batch are separate modes. Batch fill policy controls when work is dispatched; `full` may wait for a complete batch, while timeout mode sends a partial batch after its configured interval. Fit is checked against the configured batch size or streaming sessions. Review generated values and costs before deploying.

Modal's scale-down cooldown is an idle lifecycle setting; it is not a guaranteed spend ceiling. The deployment's monthly cap is enforced by relay admission and does not terminate an already-running Modal app. Stop the deployment explicitly when it should no longer consume rental resources. Logs are available through the conductor's `deployment-logs` apply action; an empty log result can mean the app has not deployed in that workspace.

The notebook lane publishes a temporary tunnel from a Kaggle notebook kernel. Open **GPU rentals → Add model → Kaggle → Serve model**, choose the rental **Account**, enter the **Kaggle username** that owns the notebook, the model **repo** and its **GGUF file**, then select **Start serving**. The submit sends `POST /api/gpu/lanes/kaggle/serve`, which launches a kernel that consumes GPU quota and publishes an unauthenticated public quick tunnel. The serving lane currently uses the fixed T4 ×2 lane. The conductor harvests the endpoint from the kernel log and publishes it as a provider alias `kaggle-<gguf-slug>` pointing at the tunnel; a fresh run re-points that provider at the new URL. Open **Kaggle serving runs** under **GPU rentals** to list state, endpoint, and **Stop** for active runs. Serving state expires with the session: a conductor restart recovers a run's record from the rental journal, but the tunnel itself dies with the kernel.

The optional relay waker sends `POST /api/gpu/lanes/kaggle/serve/wake` to the local conductor when a request finds the Kaggle provider cold; the conductor accepts the wake request and starts the lane. A per-provider interval coalesces bursts, and the request is held through the cold-start budget. This is separate from the Modal path: Modal's endpoint directly wakes a scaled-to-zero app through the platform integration, without a relay-to-conductor RPC. Kaggle also supports finite kernel jobs; see [`gpu-jobs.md`](gpu-jobs.md).

## Part 5 — Adding a platform or changing the implementation

Follow the existing platform branches in [`gpu_api.rs`](../crates/manarouter-conductor/src/gpu_api.rs): add the platform identity and credential validation/storage path, keep account secrets in the vault, expose only supported capabilities in catalog/lanes, and reject unsupported serving or lifecycle operations with a clear reason. Add a real adapter only for a documented platform API/CLI; do not make a platform appear to serve because it can run a notebook.

Update the pure catalog and sizing data in [`mr-core/src/gpu`](../crates/mr-core/src/gpu/mod.rs), the conductor request/response path, and the panel model/view as needed. Ensure the relay behavior is consistent with the new platform's actual endpoint or job semantics. Add focused offline tests for validation, catalog facts, generated templates and lifecycle refusals/results. Existing tests in the Rust modules and `panel/test/gpu-*` cover those boundaries. Do not use a live rental or provider call as a routine test; live checks can start billable compute and require explicit operator consent.

## See also

- [GPU jobs](gpu-jobs.md)
- [Create Colab notebooks](guides/colab-notebooks.md)
- [Create Kaggle notebooks](guides/kaggle-notebooks.md)
- [Rental platform implementation guide](guides/gpu-rental-platform.md)
