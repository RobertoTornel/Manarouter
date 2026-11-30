# The Modal NVFP4 vLLM deployment

Operational notes for `deploy/modal-vllm-qwen38/`. Written while the deployment was being brought
up, so it records what was measured and what went wrong rather than only the happy path.

## Status

Serving. `qwen-abliterated` routes to it and answers in about 0.5 s warm:

```
POST http://127.0.0.1:20900/v1/chat/completions   {"model": "qwen-abliterated", ...}
-> 200  "Hello, how are you?"        (max_tokens 40, thinking off)
-> 200  content "17 x 23 = **391**",  reasoning "We need answer simple multiplication..."
```

Streaming works, tool calling is enabled, and the `reasoning` field is populated when thinking is
on. Custom GPU jobs work too -- see *Custom jobs* at the end.

| | |
| --- | --- |
| Endpoint | `https://trolleytor--manarouter-vllm-qwen38-servingserver.us-east.modal.direct` |
| Provider id | `rental-trolleytor-qwen3-8-27b-uncens-nvfp4` |
| Combo | `qwen-abliterated` (one step, this provider) |
| Model | `orcarouter/Qwen3.8-27B-Uncensored-NVFP4` |
| GPU | 1x RTX PRO 6000 Blackwell, 96 GB, SM120 |

## What is being served

Four properties of the checkpoint drive every decision below. They were read out of the repository
rather than assumed:

| Property | Value | Consequence |
| --- | --- | --- |
| Architecture | `Qwen3_5ForConditionalGeneration` | Needs a vLLM with `qwen3_5` support; older engines cannot load it at all |
| Attention | 64 layers, 48 `linear_attn` + 16 full, `full_attention_interval: 4` | Hybrid; the KV pool is sized mostly by the 16 full layers |
| Quantization | compressed-tensors, mixed FP8 (attention) + NVFP4 (MLP, group 16) | Needs the SM120 FP4 GEMM path, which is JIT-compiled |
| Speculation | `mtp_num_hidden_layers: 1`, 15 `mtp.*` tensors | MTP speculative decoding is real (`--speculative-config method=mtp`) |
| Context | `max_position_embeddings: 262144` | 262,144 is the largest honest `--max-model-len` |

The repository is gated (`gated: auto`), so a Hugging Face token with accepted terms is required.

## The image

**CUDA 13 devel, not 12.8.** vLLM 0.34 resolves `torch 2.14.0+cu130`, so the torch that actually runs
is a CUDA 13 build. A 12.8 toolkit beside it hands FlashInfer a host compiler and headers it cannot
use, and the failure surfaces deep inside a kernel build rather than at startup. Verified on this
image:

```
nvcc   Build cuda_13.0.r13.0/compiler.36424714_0
torch  2.14.0+cu130   capability (12, 0)
vllm   0.34.0        transformers 5.22.2   flashinfer 0.7.3
```

**devel rather than runtime.** FlashInfer compiles kernels on first use and shells out to `nvcc`,
which the runtime image does not ship. `probe.py` reproduces this table on any new image.

Note that the *job* image resolves `torch 2.15.0+cu132`, because it installs `torch` unpinned. That
is fine for arbitrary jobs but is not the serving stack; only the pinned `vllm==0.34.0` image serves.

## The token

Two traps, both hit for real:

1. **`HF_TOKEN: ""` in the image environment overrides the secret.** The first deploys failed with
   *"You are trying to access a gated repo"* while the secret held a perfectly good token. The
   variable must not appear in the image environment at all.
2. **`modal secret create ... HF_TOKEN=-` opens an editor** and hangs a non-interactive shell.
   Use the SDK:

```python
import subprocess, modal
tok = subprocess.run(["target/release/examples/read_hf", "hf:main"], capture_output=True, text=True).stdout.strip()
# source: deploy/modal-vllm-qwen38/tools/read_hf.rs -> cargo build --release --example read_hf
modal.Secret.objects.create("manarouter-hf", {"HF_TOKEN": tok})
```

## Why `@app.server()` and not `@modal.web_server()`

This cost most of a night, so it is worth recording precisely.

With `@modal.web_server` in front of a blocking `vllm serve` child, the public URL answered **303
after exactly 150 s and then nothing** -- zero bytes, or `modal-http: invalid function call`. The
same container was meanwhile perfectly healthy: it logged `INTERNAL HEALTH OK after 132s` and the
engine logged `GET /health HTTP/1.1 200 OK` from `127.0.0.1`. No request ever reached vLLM.

What was ruled out, each measured:

* **GPU capacity.** A GPU app with a trivial `http.server` answered `200` in 3.5 s.
* **The model and the engine.** In-container benchmarks ran the engine at full speed (see below).
* **`max_containers=1`, the secret, the Volumes.** Isolated one at a time; none of them alone
  reproduced the failure. (The bisect probe that was supposed to prove this was itself broken: it
  was named `bisect.py`, which shadows Python's stdlib `bisect` module that Modal imports, so the
  containers died on import. Worth knowing -- never name a Modal app file after a stdlib module.)

The fix is the API Modal 1.6 introduced for exactly this shape -- an HTTP server started in a
`@modal.enter` method:

```python
@app.server(image=..., gpu=..., port=8000, startup_timeout=45*60, unauthenticated=UNAUTHENTICATED)
class ServingServer:
    @modal.enter()
    def start(self):
        self.proc = subprocess.Popen(_engine_command())
```

One behavioural difference to expect: with `@app.server`, a request that arrives while no container
exists gets an immediate **503 `{"error":"no upstreams available"}`** and the container boots in the
background. Measured from the router end (app stopped, then a request fired and polled): the first
`200` arrived about 100 s in, with 503s before that. The relay classifies this 503 as a cold start
(`ColdStart` cooldown, `dial_is_down` treats 502/503 as down) and keeps the endpoint in rotation, so
the request succeeds once the boot finishes. A client that gives up on the first 503 will never see
the service, which matters for the relay's cold-start budget; the provider's
`cold_start_ttfb_timeout_ms` (300 s) is the right ceiling for it.

Also removed along the way: `@modal.concurrent(max_inputs=16)` above `@modal.web_server`. It is
documented for `fastapi_endpoint` and `.remote()` fan-out, not for `web_server`.

## Measured performance

All numbers from `bench.py`, which runs the engine and the load in the same container and appends
each result to `results.jsonl` on a Volume as it goes. Never measured through the proxy.

### Memory and capacity

```
Available KV cache memory: 60.0 GiB
GPU KV cache size: 1,594,469 tokens
Maximum concurrency for 262,144 tokens per request: 6.08x
Model loading took 23.27 GiB and 47.2 s
Graph capturing finished in 4 s, took 0.34 GiB
```

The requested six concurrent 262,144-token requests fit with headroom (6.08x). Breakdown: 23.82 GiB
weights and non-torch, 1.72 GiB peak activation, 0.34 GiB CUDA graphs, 60.0 GiB KV, against a 0.90
utilisation cap of 85.53 GiB on a 95.03 GiB device. The default leaves 7.49 GiB unused, which is a
deliberate margin for anything else that allocates on the card; vLLM suggests
`--kv-cache-memory=63898233344` (59.51 GiB) to fit the cap exactly or `73320016384` (68.28 GiB) to
take the whole card.

### Throughput

| Metric | 3 speculative tokens | 2 speculative tokens |
| --- | --- | --- |
| Cold start (warm caches) | 306.1 s | 123.1 s |
| Prefill, ~4.8K prompt | 13,868 tok/s | 13,757 tok/s |
| Prefill, ~19.1K prompt | 14,919 tok/s | 14,866 tok/s |
| Prefill, ~76.3K prompt | 8,310 tok/s | 8,274 tok/s |
| Prefill, ~152.6K prompt | 6,989 tok/s | 6,965 tok/s |
| Decode, single stream (median) | 94.7 tok/s | 90.7 tok/s |
| Decode, 6 streams, aggregate | 357.7 tok/s | 340.7 tok/s |
| **MTP acceptance rate** | **50.5%** (644/1275) | **59.9%** (587/980) |

Two things stand out. Prefill throughput is essentially identical between the two settings, as it
should be -- speculative decoding only affects decode. And **acceptance falls from 59.9% to 50.5%
when the draft length goes from 2 to 3**, which is the usual shape: a longer draft has more chances
to be rejected. The 3-token setting still wins on decode (94.7 vs 90.7 tok/s), so the extra draft
is paying for itself, but the margin is small and the choice is closer than it looks.

`NUM_SPECULATIVE_TOKENS` is env-driven precisely so this comparison needs no code change.

### Prefix cache

Measured speedup for an identical repeated prompt: **1.00x-1.03x**, i.e. no reuse observed. The
second call to the same 19K-token prompt took 0.225 s against 0.226 s for the first.
`--enable-prefix-caching` is set and this model has only 16 full-attention layers, so the likely
explanation is that the hybrid `linear_attn` state cannot be reused across requests even when the
token prefix matches. Treat prefix caching as **not effective for this model** rather than as
configured wrong; it is not worth tuning further without a reason.

## The `reasoning` field (important for clients)

This model is a thinking model and its non-streaming response puts its deliberation in a string
field literally named **`reasoning`** -- a sibling of `content`, not the `reasoning_content` that
OpenRouter and DeepSeek use. Probed directly:

```
finish_reason: stop      content: "\n\nHello"    reasoning: null
finish_reason: length    content: None            reasoning: 25 reasoning tokens spent
msgkeys: ["audio","content","function_call","reasoning","refusal","role"]
```

So with a small `max_tokens`, **all** the budget goes to thinking and `content` comes back `null`.
A client that reads only `content` sees an empty answer on a request that in fact succeeded. Two
ways out, both verified:

```json
{"chat_template_kwargs": {"enable_thinking": false}}   // content: "Hello! How can I help you today?"
{"max_tokens": 300}                                    // content populated, reasoning alongside it
```

The relay passes both fields through untouched for an OpenAI-wire client, so this is the model's
payload rather than a proxy artifact. Recorded here because it is the same failure shape as the
Antigravity bug -- an assistant turn that did work but shows the user no text -- and the same
question ("is content empty, and if so why?") diagnoses both.

## Custom jobs

`run_job` runs an arbitrary shell command on the same GPU, with the Hugging Face token and the model
caches mounted, so a job can load the served model without downloading it again.

```bash
# a shell command
modal run deploy/modal-vllm-qwen38/app.py --command "nvidia-smi --query-gpu=name --format=csv,noheader"

# a local script, sent with the call (no redeploy, not baked into the image)
modal run deploy/modal-vllm-qwen38/app.py --script-file ./my_job.py --timeout-s 1800
```

From Python, `run_job.remote(command=..., script=..., files_json=..., env_json=..., timeout_s=...)`.
`script` is Python source written to `$JOB_SCRIPT`; `files_json` is `{"rel/path": "contents"}`
written under `$JOB_DIR`, which is also the working directory; `env_json` adds environment
variables. Anything the job writes into its working directory comes back in the result under
`outputs` (text files up to 64 KiB), so a job can return a small artifact without a Volume round
trip.

Verified end to end:

```
torch 2.15.0+cu132 cuda True
device NVIDIA RTX PRO 6000 Blackwell Server Edition
matmul ok, sum: True
{"vram_gb": 102.0}
```

This is an operator tool, not a sandbox: `command` runs under `bash -lc` with no filtering, because
the point is to drive a card you are already paying for.

## Cost

`scaledown_window` is 1200 s, Modal's ceiling, so a container survives between requests during a
benchmark sweep. It is also the dominant cost while idle: the GPU is billed for the whole window
after the last request. Lower it for a service used sporadically. `run_job` uses 60 s.

## Files

| File | Purpose |
| --- | --- |
| `app.py` | The deployment: image, volumes, `@app.server` serving class, `run_job` |
| `modal_app.py` | Symlink to `app.py`, matching the filename the conductor/relay wake stager deploys |
| `bench.py` | In-container benchmark; writes `results.jsonl` to the `manarouter-bench-out` Volume |
| `probe.py` | Prints nvcc / torch / vLLM / transformers / FlashInfer versions for an image |
| `tools/read_hf.rs` | Prints the vault's `hf:main` token to stdout; the only way to move it into a Modal secret without an editor |

## Reproducing the deploy

```bash
export MODAL_PROFILE=oze
modal deploy deploy/modal-vllm-qwen38/app.py
```

The profile is **oze for this app in particular**, and getting it wrong is quiet rather than
loud. `qwen38-live` lives under `oze`; deploying with `--profile trolleytor` does not update it.
Modal instead creates a second, separate app of the same name under that account - the command
succeeds promising "Web server setup complete", and the relay keeps calling the old
`ozeanaa--qwen38-live-servingserver` URL, which still answers from the app that was never
touched. Verified with `modal app list` under each profile: `oze` reports
`qwen38-liveUX ap-nfXI70pvP2UoSdla73nKnz`, `trolleytor` reports only the unrelated
`manarouter` app and no `qwen38` at all.

`trolleytor` is the right profile for the other rental providers (the credential behind
`rental:trolleytor`); it is wrong for this one, because this provider's account is
`rental:oze`.

Then point a `modal-vllm` provider's `base_url` at the `-servingserver` URL. The endpoint is
**authenticated by default**: `unauthenticated` follows the `UNAUTHENTICATED`
environment variable and is false unless it is set to `1`, `true` or `yes`. Attach the
`modal-key`/`modal-secret` headers the rest of the rental path uses.

It used to be hardcoded `True`, matching the other rental providers on this workspace. That
makes the endpoint callable by anyone who has the URL, which is the whole of the protection on
a service that bills per GPU-second: `max_containers=1` bounds concurrency rather than spend,
so a stranger does not get turned away, they get queued. Enable it deliberately when the URL
is genuinely private:

```bash
MODAL_PROFILE=trolleytor UNAUTHENTICATED=true modal deploy deploy/modal-vllm-qwen38/app.py
```
