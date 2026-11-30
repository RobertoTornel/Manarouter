# Why the Modal route keeps breaking — two bundle templates, one of them wrong

Written 2026-11-30, after a session spent chasing "no upstreams available" and a model that
returned empty content. Both had the same root cause, and it is structural.

## The short version

There are **two different programs** that can deploy `qwen38-live`, and they are not the same
program:

| | `deploy/modal-vllm-qwen38/app.py` | `crates/manarouter-conductor/src/gpu_api.rs` |
| - | - | - |
| Serving decorator | `@app.server(port=8000)` | `@modal.web_server(port=8000)` |
| Image | `nvidia/cuda:13.0.1-devel` + pip `vllm==0.34.0` | `vllm/vllm-openai:v0.24.0` (CUDA 12) |
| `min_containers` | yes | **no** |
| `gpu-memory-utilization` / `max-num-seqs` | tuned (0.92 / 32) | not emitted |
| Output ceiling | `MAX_OUTPUT_TOKENS=131072` | **no** |
| Maintained | by hand, in this repo | a Rust format string, ~line 4225 |

The repo app is the one that works. The conductor's template is a *reimplementation* that has
drifted from it, and it is the one the panel's "deploy" button uses.

## Why that matters — three separate failures

1. **`@modal.web_server` is the wrong decorator for this shape.** `deploy/modal-vllm-qwen38/README.md`
   §78 records the measurement: with `web_server` in front of a blocking `vllm serve` child the
   public URL answered **303 for exactly 150 s and then nothing**, while the same container logged
   the engine healthy on loopback. `app.server()` exists for exactly this ("HTTP servers started in
   a `modal.enter()` method") and is what the working deploy uses.

2. **The image cannot drive the card the way the tuned one does.** The template pins
   `vllm/vllm-openai:v0.24.0`, which needs two workarounds the repo app never needs —
   `VLLM_USE_DEEP_GEMM=0` (its DeepGEMM recipe is missing sm_120) and
   `VLLM_USE_FLASHINFER_SAMPLER=0` (no nvcc in the image for the sampler JIT). Both are documented
   in `image_environment` at gpu_api.rs:4000. They are patches over an old image, not a design.

3. **Neither template bounded thinking.** A request with `max_tokens: 256` spent all 256 tokens
   thinking and returned `content: null` — a 200 with no answer, which is what the user sees as the
   model "shitting the bed". Fixed for the relay in `67f07f0` (the relay now sends
   `thinking_token_budget`), so it is fixed for **both** templates, because the relay is the one
   writing the request.

## What is actually fixed, and where

| Fix | Commit | Applies to repo app | Applies to conductor template |
| - | - | - | - |
| Keep one container warm (`min_containers=1`, 3600 s window) | `ed1067d` | yes | **no** — template has neither knob |
| 128k output ceiling | `90afeee` | yes | **no** |
| Thinking budget so an answer follows | `67f07f0` | yes — and it is relay-side, so it covers the conductor route too | yes |

## The decision this forces

Only one of these is honest long-term:

* **(a) Make the conductor emit the repo app.** The conductor stages a bundle because the relay's
  waker runs `modal deploy` on it unattended; it could carry `deploy/modal-vllm-qwen38/app.py`
  verbatim (or `include_str!` it) and only substitute the knobs it legitimately owns — model, GPU,
  app name. One template, no drift, and the README's measured reasoning stays true.
* **(b) Delete the conductor template and make the panel shell out to the repo app.** Simpler still,
  but it puts a repo path in the runtime's contract, which breaks for an installed binary.

(a) is the smaller change and keeps the unattended wake path working. Either way the current
situation — two templates, the maintained one not the one the button uses — is the bug.

## Until that lands

* Deploy with the repo app, not the panel button:
  `APP_NAME=qwen38-live MODAL_PROFILE=oze modal deploy deploy/modal-vllm-qwen38/app.py`
* A bundle must be staged at `$MANAROUTER_CONFIG_DIR/gpu-deploys/{provider}/{deployment_account}/`
  for the relay's waker to find it. For this provider that is `.../oze/modal_app.py` — the wake
  account comes from `secret_ref: "rental:oze"`, and the deployment's account *is* `oze`, so the
  code is correct and a `trolleytor/` directory beside it is simply stale.
* `auto_start_rentals` is `false` and is read **only at startup** (`startup.rs:274`). Turning it on
  therefore needs a relay restart, which is why a cold start still surfaces as a 503 rather than
  being held through the boot.
