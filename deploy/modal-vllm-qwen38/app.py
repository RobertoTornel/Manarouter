"""Serve orcarouter/Qwen3.8-27B-Uncensored-NVFP4 on Modal, and run arbitrary GPU jobs beside it.

Two entry points:

* ServingServer -- an OpenAI-compatible endpoint. Uses app.server(), whose documented purpose is
  "HTTP servers that are started in a modal.enter() method". That is exactly this shape:
  vllm serve is a subprocess that owns port 8000, and the platform proxies to it. It replaces
  modal.web_server, which measured 303 after exactly 150 s and then nothing for this app while
  the same container logged the engine healthy on loopback (see README.md).
* run_job -- submit any shell command on a GPU and get its output back.

A note on why this is a Server and not an ASGI app: an ASGI wrapper would have to reimplement
every route vLLM exposes, and would add a second proxy hop in front of an engine that already
speaks OpenAI. Pointing the platform at vLLM own port avoids both.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
import time
import urllib.request

import modal

APP_NAME = os.environ.get("APP_NAME", "manarouter-vllm-qwen38")
MODEL_ID = os.environ.get("MODEL_ID", "orcarouter/Qwen3.8-27B-Uncensored-NVFP4")
GPU = os.environ.get("GPU", "RTX-PRO-6000")

MAX_MODEL_LEN = int(os.environ.get("MAX_MODEL_LEN", "262144"))

MAX_OUTPUT_TOKENS = int(os.environ.get("MAX_OUTPUT_TOKENS", "131072"))
MAX_NUM_SEQS = int(os.environ.get("MAX_NUM_SEQS", "32"))
MAX_NUM_BATCHED_TOKENS = int(os.environ.get("MAX_NUM_BATCHED_TOKENS", "8192"))
KV_CACHE_DTYPE = os.environ.get("KV_CACHE_DTYPE", "fp8")
GPU_MEMORY_UTILIZATION = os.environ.get("GPU_MEMORY_UTILIZATION", "0.92")

SPEC_METHOD = os.environ.get("SPEC_METHOD", "mtp")
NUM_SPECULATIVE_TOKENS = int(os.environ.get("NUM_SPECULATIVE_TOKENS", "3"))

SCALEDOWN_WINDOW = int(os.environ.get("SCALEDOWN_WINDOW", "3600"))

MIN_CONTAINERS = int(os.environ.get("MIN_CONTAINERS", "0"))

ENGINE_READY_TIMEOUT_S = int(os.environ.get("ENGINE_READY_TIMEOUT_S", "270"))
PROBE_INTERVAL_S = 5

UNAUTHENTICATED = os.environ.get("UNAUTHENTICATED", "false").strip().lower() in ("1", "true", "yes")

HF_CACHE = "/root/.cache/huggingface"
VLLM_CACHE = "/root/.cache/vllm"
TORCH_CACHE = "/root/.cache/torch"
FLASHINFER_CACHE = "/root/.cache/flashinfer"

app = modal.App(APP_NAME)

hf_cache = modal.Volume.from_name("manarouter-hf-cache", create_if_missing=True)
vllm_cache = modal.Volume.from_name("manarouter-vllm-cache", create_if_missing=True)
torch_cache = modal.Volume.from_name("manarouter-torch-cache", create_if_missing=True)
flashinfer_cache = modal.Volume.from_name("manarouter-flashinfer-cache", create_if_missing=True)

VOLUMES = {
    HF_CACHE: hf_cache,
    VLLM_CACHE: vllm_cache,
    TORCH_CACHE: torch_cache,
    FLASHINFER_CACHE: flashinfer_cache,
}

vllm_image = (
    modal.Image.from_registry("nvidia/cuda:13.0.1-devel-ubuntu22.04", add_python="3.12")
    .apt_install("git", "curl", "build-essential", "ninja-build")
    .pip_install(
        "vllm==0.34.0",
        "transformers>=5.8.0",
        "huggingface_hub[hf_transfer]>=0.34",
        "flashinfer-python",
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

def _engine_command():
    cmd = [
        "vllm", "serve", MODEL_ID,
        "--host", "0.0.0.0",
        "--port", "8000",
        "--tensor-parallel-size", "1",
        "--max-model-len", str(MAX_MODEL_LEN),
        "--kv-cache-dtype", KV_CACHE_DTYPE,
        "--gpu-memory-utilization", GPU_MEMORY_UTILIZATION,
        "--max-num-seqs", str(MAX_NUM_SEQS),
        "--max-num-batched-tokens", str(MAX_NUM_BATCHED_TOKENS),
        "--reasoning-parser", "qwen3",
        "--enable-auto-tool-choice",
        "--tool-call-parser", "qwen3_coder",
        "--enable-prefix-caching",
    ]
    flag = _generation_config_flag()
    if flag is not None:
        cmd += [flag, json.dumps({"max_new_tokens": MAX_OUTPUT_TOKENS})]
    if SPEC_METHOD and SPEC_METHOD != "none":
        cmd += [
            "--speculative-config",
            json.dumps({"method": SPEC_METHOD, "num_speculative_tokens": NUM_SPECULATIVE_TOKENS}),
        ]
    return cmd

_OVERRIDE_FLAG = None

def _generation_config_flag():
    """The vLLM flag that overrides the checkpoint generation config, or None.

    Probing instead of assuming: the flag was called --override-generation-config when it was
    introduced and --generation-config before that, and an unrecognised flag makes vllm serve
    exit immediately - which would turn a cosmetic default into a container that never becomes
    healthy. Asking the installed binary is the only answer that cannot be wrong for the version
    in this image, and the result is cached because it cannot change inside one container.
    """
    global _OVERRIDE_FLAG
    if _OVERRIDE_FLAG is not None:
        return _OVERRIDE_FLAG or None
    try:
        out = subprocess.run(
            ["vllm", "serve", "--help"], capture_output=True, text=True, timeout=120
        )
        help_text = (out.stdout or "") + (out.stderr or "")
    except Exception:
        _OVERRIDE_FLAG = ""
        return None
    for candidate in ("--override-generation-config", "--generation-config"):
        if candidate in help_text:
            _OVERRIDE_FLAG = candidate
            return candidate
    _OVERRIDE_FLAG = ""
    return None

@app.server(
    image=vllm_image,
    gpu=GPU,
    volumes=VOLUMES,
    secrets=[modal.Secret.from_name("manarouter-hf")],
    port=8000,
    startup_timeout=300,
    scaledown_window=SCALEDOWN_WINDOW,
    min_containers=MIN_CONTAINERS,
    max_containers=1,
    unauthenticated=UNAUTHENTICATED,
)
class ServingServer:
    """vLLM, as a subprocess that the platform proxies to directly."""

    @modal.enter()
    def start(self):
        cmd = _engine_command()
        print("engine starting: " + " ".join(cmd), flush=True)
        self.proc = subprocess.Popen(cmd, env=os.environ.copy())
        self._await_engine()

    def _await_engine(self):
        """Wait for vLLM to serve, or raise with the tail of its output."""
        deadline = time.monotonic() + ENGINE_READY_TIMEOUT_S
        url = "http://127.0.0.1:8000/health"
        attempts = 0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    "vLLM exited with code %s before it began serving; see the log above"
                    % self.proc.returncode
                )
            attempts += 1
            try:
                with urllib.request.urlopen(url, timeout=5) as resp:
                    if resp.status == 200:
                        print("engine ready after %d probes" % attempts, flush=True)
                        return
            except Exception:
                pass
            time.sleep(PROBE_INTERVAL_S)
        raise TimeoutError(
            "vLLM did not answer %s within %ds; the platform would never register the upstream"
            % (url, ENGINE_READY_TIMEOUT_S)
        )

    @modal.exit()
    def stop(self):
        self.proc.terminate()
        try:
            self.proc.wait(timeout=120)
        except subprocess.TimeoutExpired:
            self.proc.kill()

JOB_IMAGES = {
    "torch": modal.Image.from_registry("nvidia/cuda:13.0.1-devel-ubuntu22.04", add_python="3.12")
    .apt_install("git", "curl", "build-essential")
    .pip_install("torch", "numpy", "transformers>=5.8.0", "huggingface_hub[hf_transfer]>=0.34"),
    "vllm": vllm_image,
    "plain": modal.Image.debian_slim(python_version="3.12").apt_install("git", "curl", "jq"),
}

@app.function(
    image=JOB_IMAGES["torch"],
    gpu=GPU,
    volumes=VOLUMES,
    secrets=[modal.Secret.from_name("manarouter-hf")],
    timeout=6 * 60 * 60,
    scaledown_window=60,
)
def run_job(command, image="torch", timeout_s=3600, env_json="{}", script="", files_json="{}"):
    """Run an arbitrary shell command on a GPU and return its output.

    command is executed with bash -lc, so pipes, redirection and && work. Nothing is filtered:
    this is an operator tool for driving a rented card, not a sandbox for untrusted input. The
    Hugging Face token and the model caches are present, so a job can load the served model
    without downloading it again.

    image names the intent and is recorded in the result; the actual image is fixed per function
    at deploy time, so this does not switch images at runtime -- see README.md.

    For code that is not on the container already, two more inputs avoid needing a redeploy:

      script      Python source, written to a temp file and run with the container's python3.
                  Its path is exported as $JOB_SCRIPT so the command can refer to it.
      files_json  {"relative/path": "text content"}; each is written under $JOB_DIR, which is
                  the working directory, so a job can carry its own data files.

    Nothing is left behind: the temp tree is removed after the command finishes.
    """
    timeout_s = int(timeout_s)
    env = os.environ.copy()
    try:
        env.update({str(k): str(v) for k, v in json.loads(env_json).items()})
    except Exception:
        return {"ok": False, "error": "env_json is not a JSON object of strings"}

    started = time.time()

    job_dir = tempfile.mkdtemp(prefix="job-")
    env["JOB_DIR"] = job_dir
    try:
        for rel, content in json.loads(files_json or "{}").items():
            dest = os.path.normpath(os.path.join(job_dir, rel.lstrip("/")))
            if not dest.startswith(job_dir + os.sep):
                raise ValueError("path escapes the job directory: %s" % rel)
            os.makedirs(os.path.dirname(dest) or job_dir, exist_ok=True)
            with open(dest, "w") as f:
                f.write(content)
        if script:
            script_path = os.path.join(job_dir, "job_script.py")
            with open(script_path, "w") as f:
                f.write(script)
            env["JOB_SCRIPT"] = script_path
    except Exception as e:
        shutil.rmtree(job_dir, ignore_errors=True)
        return {"ok": False, "error": "could not stage the job files: %s" % e}

    try:
        completed = subprocess.run(
            ["bash", "-lc", command],
            capture_output=True,
            text=True,
            timeout=timeout_s,
            env=env,
            cwd=job_dir,
        )
        elapsed = time.time() - started
        for v in (hf_cache, vllm_cache, torch_cache):
            try:
                v.commit()
            except Exception:
                pass
        return {
            "ok": completed.returncode == 0,
            "exit_code": completed.returncode,
            "seconds": round(elapsed, 2),
            "image": image,
            "stdout": completed.stdout[-20000:],
            "stderr": completed.stderr[-8000:],
            "outputs": _collect_outputs(job_dir),
        }
    except subprocess.TimeoutExpired as e:
        out = e.stdout or ""
        if isinstance(out, bytes):
            out = out.decode(errors="replace")
        return {
            "ok": False,
            "error": "timed out after %ss" % timeout_s,
            "seconds": round(time.time() - started, 2),
            "stdout": out[-8000:],
        }
    finally:
        shutil.rmtree(job_dir, ignore_errors=True)

def _collect_outputs(job_dir, limit=64 * 1024):
    """Files a job wrote into its working directory, as {name: text} for the small ones."""
    out = {}
    try:
        for root, _dirs, names in os.walk(job_dir):
            for name in names:
                path = os.path.join(root, name)
                rel = os.path.relpath(path, job_dir)
                if rel == "job_script.py":
                    continue
                try:
                    if os.path.getsize(path) > limit:
                        out[rel] = "<%d bytes, too large to return>" % os.path.getsize(path)
                        continue
                    with open(path, "rb") as f:
                        out[rel] = f.read().decode("utf-8", errors="replace")
                except OSError as e:
                    out[rel] = "<unreadable: %s>" % e
    except OSError:
        pass
    return out

@app.local_entrypoint()
def cli(command="", image="torch", timeout_s=3600, script_file=""):
    """modal run app.py --command with a shell command, for a one-off job from a terminal.

    For a script instead of a shell command, pass --script-file path/to/local.py and make the
    command refer to it as "$JOB_SCRIPT". The file is read here and sent with the call, so it does
    not need to be part of the image.
    """
    timeout_s = int(timeout_s)
    script = ""
    if script_file:
        with open(script_file) as f:
            script = f.read()
        if not command:
            command = 'python3 "$JOB_SCRIPT"'
    if not command:
        print('pass --command "<shell command>" or --script-file <local.py>')
        return
    result = run_job.remote(command=command, image=image, timeout_s=timeout_s, script=script)
    print(json.dumps(result, indent=2)[:20000])
