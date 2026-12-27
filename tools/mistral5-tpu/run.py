"""Run finite Nano text completion, using a local or downloaded checkpoint."""

import argparse
import json
from pathlib import Path
import shutil
import time

import jax
import numpy as np

from model import Nano
from weights import Weights


REPOSITORY = "mistralai/NemoChonk-Nano-95B-A7B-Preview"
CHECKPOINT_BYTES = 63_283_851_710


def download_checkpoint(directory, revision):
    from huggingface_hub import snapshot_download

    directory.mkdir(parents=True, exist_ok=True)
    present = sum(path.stat().st_size for path in directory.glob("consolidated-*.safetensors"))
    if shutil.disk_usage(directory).free < max(0, CHECKPOINT_BYTES - present):
        raise RuntimeError(f"Insufficient checkpoint storage in {directory}; Nano needs about 63 GB")
    return Path(snapshot_download(
        REPOSITORY, revision=revision, local_dir=directory, token=False,
        allow_patterns=["params.json", "tekken.json", "consolidated*.safetensors*"],
    ))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkpoint", type=Path)
    parser.add_argument("--download", action="store_true")
    parser.add_argument("--revision", help="Hugging Face checkpoint revision")
    parser.add_argument("--device", choices=["cpu", "tpu"], default="tpu")
    parser.add_argument("--prompt", default="The capital of France is")
    parser.add_argument("--max-new-tokens", type=int, default=1)
    args = parser.parse_args()
    if args.max_new_tokens < 1:
        parser.error("--max-new-tokens must be positive")

    device = jax.devices(args.device)[0]
    print(f"Nano reference device: {device}", flush=True)
    path = download_checkpoint(args.checkpoint, args.revision) if args.download else args.checkpoint

    from mistral_common.tokens.tokenizers.tekken import Tekkenizer

    tokenizer = Tekkenizer.from_file(path / "tekken.json")
    ids = tokenizer.encode(args.prompt, bos=True, eos=False)
    initial_length = len(ids)
    model = Nano(Weights(path))
    if len(ids) + args.max_new_tokens - 1 > model.config["dsa"]["topk"]:
        parser.error("prompt and completion exceed the short-context reference limit")
    start = time.monotonic()
    with jax.default_device(device), jax.default_matmul_precision("highest"):
        for _ in range(args.max_new_tokens):
            logits = np.asarray(model.logits(ids))
            if logits.shape != (model.config["vocab_size"],) or not np.isfinite(logits).all():
                raise RuntimeError("Nano returned invalid next-token logits")
            ids.append(int(np.argmax(logits)))
            print(f"Generated token {len(ids) - initial_length}", flush=True)
            if ids[-1] == tokenizer.eos_id:
                break
    generated = ids[initial_length:]
    print(json.dumps({
        "model": REPOSITORY,
        "device": device.platform,
        "input_tokens": initial_length,
        "output_token_ids": generated,
        "text": tokenizer.decode(generated),
        "elapsed_seconds": round(time.monotonic() - start, 3),
    }), flush=True)


if __name__ == "__main__":
    main()
