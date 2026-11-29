import modal

app = modal.App("manarouter-imgcheck")
image = (
    modal.Image.from_registry("nvidia/cuda:13.0.1-devel-ubuntu22.04", add_python="3.12")
    .apt_install("git", "curl", "build-essential", "ninja-build")
    .pip_install("vllm==0.34.0", "transformers>=5.8.0", "huggingface_hub[hf_transfer]>=0.34", "flashinfer-python")
)

@app.function(image=image, gpu="RTX-PRO-6000", timeout=2400)
def probe():
    import subprocess, shutil, os
    print("PROBE nvcc path:", shutil.which("nvcc"), flush=True)
    cmds = [
        ["nvcc", "--version"],
        ["python3", "-c", "import torch;print(torch.__version__, torch.version.cuda, torch.cuda.get_device_capability(0))"],
        ["python3", "-c", "import vllm;print(\"vllm\", vllm.__version__)"],
        ["python3", "-c", "import transformers;print(\"tf\", transformers.__version__)"],
        ["python3", "-c", "import flashinfer;print(\"flashinfer\", flashinfer.__version__)"],
    ]
    for c in cmds:
        try:
            r = subprocess.run(c, capture_output=True, text=True, timeout=300)
            lines = (r.stdout or r.stderr).strip().splitlines()
            tail = [l for l in lines if l.strip()][-1][:170] if lines else "(none)"
            print("PROBE", c[0], "rc", r.returncode, "->", tail, flush=True)
        except Exception as e:
            print("PROBE", c[0], "FAILED:", type(e).__name__, str(e)[:130], flush=True)

@app.local_entrypoint()
def main():
    probe.remote()