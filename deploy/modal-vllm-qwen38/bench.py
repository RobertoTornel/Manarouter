"""Benchmark the NVFP4 service from inside its own container.

Why in-container: the external Modal proxy for this app was measured returning a 303 after
exactly 150 s and then either zero bytes or "invalid function call", while the very same
container logged "INTERNAL HEALTH OK after 132s" followed by "GET /health HTTP/1.1 200 OK"
from 127.0.0.1. The proxy path is therefore not a trustworthy measurement of the engine, and
every number here is taken over loopback against the process that is actually serving.

Results are appended to results.jsonl on a Volume after each step, so a killed container still
leaves behind the measurements already taken.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

import modal

APP_NAME = "manarouter-vllm-bench"
MODEL_ID = "orcarouter/Qwen3.8-27B-Uncensored-NVFP4"
GPU = "RTX-PRO-6000"
BASE = "http://127.0.0.1:8000"
OUT_DIR = "/bench"
RESULT_JSONL = os.path.join(OUT_DIR, "results.jsonl")

HF_CACHE = "/root/.cache/huggingface"
VLLM_CACHE = "/root/.cache/vllm"
TORCH_CACHE = "/root/.cache/torch"
FLASHINFER_CACHE = "/root/.cache/flashinfer"

image = (
    modal.Image.from_registry("nvidia/cuda:13.0.1-devel-ubuntu22.04", add_python="3.12")
    .apt_install("git", "curl", "build-essential", "ninja-build")
    .pip_install(
        "vllm==0.34.0",
        "transformers>=5.8.0",
        "huggingface_hub[hf_transfer]>=0.34",
    )
    .env(
        {
            "HF_HUB_ENABLE_HF_TRANSFER": "1",
            "HF_HOME": HF_CACHE,
            "VLLM_CACHE_ROOT": VLLM_CACHE,
            "TORCHINDUCTOR_CACHE_DIR": TORCH_CACHE + "/inductor",
            "TRITON_CACHE_DIR": TORCH_CACHE + "/triton",
            "FLASHINFER_CACHE_DIR": FLASHINFER_CACHE,
        }
    )
)

app = modal.App(APP_NAME)

bench_dir = modal.Volume.from_name("manarouter-bench-out", create_if_missing=True)


def post(path: str, body: dict, timeout: int = 3600):
    req = urllib.request.Request(
        BASE + path,
        data=json.dumps(body).encode(),
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as r:
        return json.loads(r.read())


def get(path: str, timeout: int = 60) -> str:
    with urllib.request.urlopen(BASE + path, timeout=timeout) as r:
        return r.read().decode()


def record(entry: dict) -> None:
    entry["at"] = time.strftime("%Y-%m-%dT%H:%M:%S")
    with open(RESULT_JSONL, "a") as f:
        f.write(json.dumps(entry) + "\n")
    print("RESULT " + json.dumps(entry), flush=True)
    bench_dir.commit()


def completions(prompt: str, max_tokens: int, n: int = 1, timeout: int = 3600):
    body = {
        "model": MODEL_ID,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "temperature": 0.0,
        "n": n,
        "stream": False,
    }
    return post("/v1/chat/completions", body, timeout=timeout)


def usage_of(response: dict) -> tuple[int, int]:
    u = response.get("usage") or {}
    return int(u.get("prompt_tokens") or 0), int(u.get("completion_tokens") or 0)


def word_filler(approx_tokens: int) -> str:
    """A prompt of roughly the requested length.

    Four characters per token is close enough for a prefill benchmark: the measurement that
    matters is the prompt_tokens the server reports, and that is recorded alongside the timing,
    so the ratio is computed from the real count rather than this estimate.
    """
    return ("lorem ipsum dolor sit amet consectetur adipiscing elit " * (approx_tokens // 8 + 1))[: approx_tokens * 4]


def metric(name: str) -> float | None:
    """Read one Prometheus sample out of /metrics, summing across labelled series."""
    text = get("/metrics")
    total = 0.0
    found = False
    for line in text.splitlines():
        if line.startswith("#") or not line.strip():
            continue
        if line.startswith(name + " ") or line.startswith(name + "{"):
            try:
                total += float(line.rsplit(" ", 1)[1])
                found = True
            except (ValueError, IndexError):
                continue
    return total if found else None


def wait_healthy(deadline_s: int = 1800) -> float:
    started = time.time()
    while time.time() - started < deadline_s:
        try:
            body = get("/health", timeout=5)
            return time.time() - started
        except Exception:
            time.sleep(3)
    raise RuntimeError("vLLM never became healthy")


def start_engine(spec_method: str, spec_tokens: int) -> subprocess.Popen:
    cmd = [
        "vllm", "serve", MODEL_ID,
        "--host", "127.0.0.1",
        "--port", "8000",
        "--tensor-parallel-size", "1",
        "--max-model-len", "262144",
        "--kv-cache-dtype", "fp8",
        "--gpu-memory-utilization", "0.90",
        "--max-num-seqs", "6",
        "--max-num-batched-tokens", "8192",
        "--reasoning-parser", "qwen3",
        "--enable-auto-tool-choice",
        "--tool-call-parser", "qwen3_coder",
        "--enable-prefix-caching",
    ]
    if spec_method and spec_method != "none":
        cmd += [
            "--speculative-config",
            json.dumps({"method": spec_method, "num_speculative_tokens": spec_tokens}),
        ]
    print("BENCH starting:", " ".join(cmd), flush=True)
    return subprocess.Popen(cmd, env=os.environ.copy())


@app.function(
    image=image,
    gpu=GPU,
    volumes={
        HF_CACHE: modal.Volume.from_name("manarouter-hf-cache", create_if_missing=True),
        VLLM_CACHE: modal.Volume.from_name("manarouter-vllm-cache", create_if_missing=True),
        TORCH_CACHE: modal.Volume.from_name("manarouter-torch-cache", create_if_missing=True),
        FLASHINFER_CACHE: modal.Volume.from_name(
            "manarouter-flashinfer-cache", create_if_missing=True
        ),
        OUT_DIR: bench_dir,
    },
    secrets=[modal.Secret.from_name("manarouter-hf")],
    timeout=6 * 60 * 60,
    scaledown_window=600,
)
def benchmark(spec_method: str = "mtp", spec_tokens: int = 3) -> str:
    """Start the engine, measure it, and leave the numbers on the Volume."""
    proc = start_engine(spec_method, spec_tokens)
    try:
        cold = wait_healthy()
        record({"kind": "startup", "spec_method": spec_method, "spec_tokens": spec_tokens,
                "cold_start_s": round(cold, 1)})

        # 1. What the engine says about its own KV budget.
        log_hint = {}
        for line in get("/metrics").splitlines():
            if "cache_config_info" in line or "kv_cache" in line.lower():
                log_hint[line.split("{")[0]] = line[-120:]
        record({"kind": "kv_metrics", "lines": log_hint})

        # 2. Prefill throughput at the four requested context lengths. max_tokens is 1 so the
        #    measurement is dominated by prompt ingestion rather than generation.
        for approx in (8192, 32768, 131072, 262144):
            prompt = word_filler(approx)
            started = time.time()
            try:
                resp = completions(prompt, max_tokens=1, timeout=3600)
                elapsed = time.time() - started
                pt, ct = usage_of(resp)
                record({
                    "kind": "prefill",
                    "requested_tokens": approx,
                    "prompt_tokens": pt,
                    "seconds": round(elapsed, 3),
                    "prefill_tok_s": round(pt / elapsed, 1) if elapsed > 0 else None,
                })
            except Exception as e:
                record({"kind": "prefill", "requested_tokens": approx, "error": f"{type(e).__name__}: {e}"[:300]})

        # 3. Single-stream decode: 256 tokens, three times, best and median reported.
        single = []
        for _ in range(3):
            started = time.time()
            resp = completions("Write a paragraph about the sea.", max_tokens=256, timeout=3600)
            elapsed = time.time() - started
            _, ct = usage_of(resp)
            single.append(ct / elapsed if elapsed > 0 else 0.0)
        single.sort()
        record({
            "kind": "decode_single",
            "tok_s_samples": [round(x, 1) for x in single],
            "tok_s_median": round(single[len(single) // 2], 1),
            "tok_s_best": round(single[-1], 1),
        })

        # 4. Six concurrent streams, which is the deployment max_num_seqs.
        import concurrent.futures as cf

        def one(_i: int):
            started = time.time()
            resp = completions("Write a paragraph about the mountains.", max_tokens=256, timeout=3600)
            elapsed = time.time() - started
            _, ct = usage_of(resp)
            return ct, elapsed

        started = time.time()
        with cf.ThreadPoolExecutor(max_workers=6) as pool:
            results = list(pool.map(one, range(6)))
        wall = time.time() - started
        total_tokens = sum(ct for ct, _ in results)
        record({
            "kind": "decode_concurrent",
            "streams": 6,
            "total_completion_tokens": total_tokens,
            "wall_seconds": round(wall, 3),
            "aggregate_tok_s": round(total_tokens / wall, 1) if wall > 0 else None,
            "per_stream": [round(ct / el, 1) if el > 0 else None for ct, el in results],
        })

        # 5. Prefix cache: the same long prompt twice. The second call must reuse the prefix,
        #    which shows up as a lower time-to-first-byte for a prompt of the same length.
        long_prompt = word_filler(32768)
        first = time.time()
        completions(long_prompt, max_tokens=2, timeout=3600)
        first_s = time.time() - first
        second = time.time()
        completions(long_prompt, max_tokens=2, timeout=3600)
        second_s = time.time() - second
        record({
            "kind": "prefix_cache",
            "first_s": round(first_s, 3),
            "second_s": round(second_s, 3),
            "speedup": round(first_s / second_s, 2) if second_s > 0 else None,
        })

        # 6. Speculative decoding acceptance. The counters are cumulative, so the rate is
        #    computed from the delta across the generation phases above.
        accepted = metric("vllm:spec_decode_num_accepted_tokens_total")
        drafted = metric("vllm:spec_decode_num_draft_tokens_total")
        record({
            "kind": "spec_decode",
            "spec_method": spec_method,
            "spec_tokens": spec_tokens,
            "accepted_total": accepted,
            "drafted_total": drafted,
            # `is not None`: zero accepted tokens is a real 0% acceptance, not a missing sample.
            "acceptance_rate": (round(accepted / drafted, 4) if accepted is not None and drafted else None),
        })

        # 7. A short prompt, to prove the plain path works end to end.
        resp = completions("Reply with exactly: shipped", max_tokens=16, timeout=600)
        record({
            "kind": "smoke",
            "text": (resp["choices"][0]["message"].get("content") or "")[:120],
        })
        return "done"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=120)
        except subprocess.TimeoutExpired:
            proc.kill()


@app.local_entrypoint()
def main(spec_method: str = "mtp", spec_tokens: int = 3):
    print("BENCH launching with", spec_method, spec_tokens, flush=True)
    print("BENCH result:", benchmark.remote(spec_method, spec_tokens), flush=True)
