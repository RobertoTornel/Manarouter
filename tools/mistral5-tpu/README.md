# Mistral 5 Nano on TPU

This text-only reference evaluates the native Mistral 5 Nano checkpoint, with
JAX for attention, recurrent state, feed-forward layers, and logits. It reads
the indexed checkpoint from local safetensors shards. Routed expert matrices
stay packed on disk and only selected experts are decoded. The runner uses
one accelerator device and recomputes the short prompt for each generated
token. The short-context path includes every causal key within the checkpoint
indexer's top-k bound.

To keep the reference small, it evaluates dense BF16 checkpoint matrices
directly and does not simulate the production CUDA FP8 activation and KV
cache rounding. It omits vision, long-context sparse key selection, and MTP
speculative decoding. The small CPU fixtures verify the operators and
decoder wiring independently of a full checkpoint download.

## Local checks

With JAX and NumPy installed, run the focused CPU suite.

```sh
JAX_PLATFORMS=cpu python -m unittest discover -s tools/mistral5-tpu -v
```

With a local native checkpoint and `mistral-common`, run a short completion
on the selected accelerator.

```sh
python tools/mistral5-tpu/run.py /path/to/checkpoint --device tpu
```

## Finite Kaggle notebook

Export a script, then wrap it as a Custom Python notebook with the existing
Manarouter command.

```sh
python tools/mistral5-tpu/export_kaggle.py > nano_tpu.py
mr notebook create --script nano_tpu.py > nano_tpu.ipynb
```

Import the notebook in Kaggle, choose **TPU VM v5e-8**, enable internet access,
and run the script cell. The kernel installs a matched JAX and libtpu runtime,
then checks for a TPU before downloading the pinned checkpoint to scratch
space. It runs one next-token calculation, prints
its result, and exits. Scratch space needs about 63 GB for the native shards.
The notebook does not start a server.

References are [Mistral's model card and native checkpoint](https://huggingface.co/mistralai/NemoChonk-Nano-95B-A7B-Preview)
and [Mistral's reference implementation](https://github.com/mistral/Mistral5-NemoChonk-Preview).
