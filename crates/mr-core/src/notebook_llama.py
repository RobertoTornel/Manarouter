import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
from tempfile import TemporaryDirectory

if not (subprocess.run(["nvidia-smi", "-L"], capture_output=True).stdout.startswith(b"GPU ")):
    raise RuntimeError("Select an NVIDIA GPU runtime, then run this cell again.")

subprocess.run([sys.executable, "-m", "pip", "install", "-q", "huggingface_hub"], check=True)
from huggingface_hub import HfApi, hf_hub_download

api = HfApi()
files = api.list_repo_files(MODEL_REPO, revision=REVISION)
weights = [
    name for name in files
    if name.lower().endswith(".gguf") and not Path(name).name.lower().startswith("mmproj")
]
def variant(name):
    return re.sub(r"-\d{5}-of-\d{5}\.gguf$", ".gguf", name, flags=re.IGNORECASE)

if MODEL_FILE:
    if MODEL_FILE not in weights:
        raise ValueError(f"{MODEL_FILE} is not a GGUF model file in {MODEL_REPO}@{REVISION}.")
    selected = variant(MODEL_FILE)
else:
    quant_suffix = re.compile(r"(?:^|[._-])" + re.escape(WEIGHT_QUANT) + r"\.gguf$", re.IGNORECASE)
    matches = {variant(name) for name in weights if quant_suffix.search(Path(variant(name)).name)}
    if len(matches) != 1:
        raise ValueError(f"Expected one {WEIGHT_QUANT} variant in {MODEL_REPO}@{REVISION}. "
                         f"Set MODEL_FILE to an exact path. Available files: {', '.join(weights[:20])}")
    selected, = matches

parts = sorted(name for name in weights if variant(name) == selected)
for part in parts:
    local_path = hf_hub_download(MODEL_REPO, part, revision=REVISION)
    if part == parts[0]:
        model_path = local_path

toolchain = Path.home() / ".cache" / "manarouter" / "llama.cpp" / LLAMA_TAG
if not (toolchain / ".ready").exists():
    toolchain.mkdir(parents=True, exist_ok=True)
    release = f"https://github.com/ggml-org/llama.cpp/releases/download/{LLAMA_TAG}"
    with TemporaryDirectory() as temp:
        for prefix in ("llama", "cudart-llama"):
            asset = f"{prefix}-{LLAMA_TAG}-bin-ubuntu-cuda-12.8-x64.tar.gz"
            archive = Path(temp) / asset
            subprocess.run(["curl", "-fLsS", "--retry", "3", "-o", str(archive),
                            f"{release}/{asset}"], check=True)
            with tarfile.open(archive, "r:gz") as bundle:
                bundle.extractall(toolchain, filter="data")
    if not any(toolchain.rglob("llama-cli")):
        raise RuntimeError("The llama.cpp release did not contain llama-cli.")
    (toolchain / ".ready").touch()

llama_cli = next(toolchain.rglob("llama-cli"))
libraries = sorted({str(path.parent) for path in toolchain.rglob("*.so*")})
env = dict(os.environ)
if env.get("LD_LIBRARY_PATH"):
    libraries.append(env["LD_LIBRARY_PATH"])
env["LD_LIBRARY_PATH"] = os.pathsep.join(libraries)
