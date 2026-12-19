# Colab notebooks

_Simplify, then add lightness_

This guide covers creating and running Google Colab notebooks for GPU inference. For accounts, quota projects, deployments and lane boundaries, see [GPU rentals](../gpu-rentals.md). For finite job lanes in general, see [GPU jobs](../gpu-jobs.md).

## Notebook sessions

A Colab notebook is a downloadable `.ipynb` file that the operator opens in Google Colab and runs there. Notebook inference is finite interactive text generation inside a managed Google runtime. It does not create a relay deployment and it never exposes a serving endpoint. The Colab lane refuses serving requests for this reason, and the refusal is part of the API contract in [`colab_api.rs`](../../crates/manarouter-conductor/src/colab_api.rs).

Google documents an authenticated Jupyter connection for managed runtimes and forbids connecting them to remote proxies. [Colab runtime API](https://developers.google.com/colab/api/reference/rest/v1beta/runtimes), [Colab FAQ](https://research.google.com/colaboratory/faq.html)

## Part 2 — Create a notebook in the panel

Open **GPU rentals → Add model**, choose **Colab**, and select **Create notebook**. The same dialog is reachable directly from **GPU rentals → Create Colab notebook**.

The dialog defaults to the **llama.cpp (GGUF)** notebook type and offers these fields.

| Field | Meaning |
| --- | --- |
| **GPU** | The accelerator preference recorded in the notebook, such as `T4` |
| **Notebook type** | **llama.cpp (GGUF)**, **Transformers**, or **Custom Python** |
| **Model** | A Hugging Face `owner/repo` reference, shown for llama.cpp and Transformers. The llama.cpp type requires a public GGUF repository |
| **Revision** | Optional GGUF repository revision. Defaults to `main` |
| **GGUF file (optional)** | An exact `.gguf` path takes precedence over matching by quantization suffix |
| **Quant** | GGUF weight quantization, `Q4_K_M` by default |
| **Cache quant** | The KV cache type applied to both K and V, `f16` by default |
| **Context** | Context size in tokens, `4096` by default |
| **Max output tokens** | Generated-token limit, `256` by default |
| **Python code** | The script body, shown for Custom Python |

Model, Revision, Probe, Quant, Cache quant, Context and the sizing readout are the same fields the Modal deployment dialog uses, including its VRAM math. **Probe** inspects the repository and reports parameter count and geometry; the estimated-sessions line beside **Context** combines the probe, the GPU catalog and the selected GPU, and reports nothing rather than a guess when the GPU, weights or geometry are unknown.

Choose **Download notebook** to save the generated `.ipynb` file locally.

The notebook has a runtime note and three code cells. **Settings** comes prefilled with your choices. **Setup** checks for an NVIDIA GPU, downloads the chosen GGUF files, and caches the pinned CUDA 12.8 toolchain. **Generate** runs `llama-cli` for one response using the same cache type for K and V. [llama.cpp releases](https://github.com/ggml-org/llama.cpp/releases)

**Load eligible GPUs** lists the accelerator models Google reports as eligible for your signed-in account. Use **View Colab GPUs** to see runtime shapes and eligibility details. The notebook dialog offers **Any available GPU** without a Google sign-in.

## Part 3 — What the GPU selection means

The notebook records the preferred GPU. Select the accelerator in Colab's runtime settings after importing the notebook. Google allocates it based on availability and account eligibility. The llama.cpp type requires an NVIDIA runtime; the setup cell stops with a message to select one if `nvidia-smi` finds no GPU.

## Part 4 — Create a notebook from the CLI

The `mr notebook create` command is offline. It writes the notebook to standard output, so redirect the result into a file.

```sh
mr notebook create --llama-cpp --model owner/gguf-repo --quant Q4_K_M --cache-quant q8_0 --context 4096 --gpu T4 > model.ipynb
mr notebook create --model owner/repo --gpu T4 > model.ipynb
mr notebook create --script task.py --gpu T4 > task.ipynb
```

Without `--llama-cpp`, `--model` generates a Transformers notebook as before. With `--llama-cpp`, the model must be a public Hugging Face GGUF repository; `--quant`, `--cache-quant`, `--context`, `--max-tokens`, `--gguf-file` and `--revision` adjust the settings the notebook prefills, and the defaults match the panel dialog. The `--script` form wraps a local Python file as a Custom Python notebook. `--gpu` records the accelerator preference and defaults to the generic entry when omitted. The command makes no network calls and needs no Google sign-in.

## Part 5 — Run the notebook in Colab

Open the downloaded file at [Colab](https://colab.research.google.com/) or upload it through the notebook import described in the [Colab FAQ](https://research.google.com/colaboratory/faq.html). Select a GPU runtime in Colab's runtime settings, then run all cells; rerun the setup cell after changing the settings cell. Model downloads from Hugging Face, the pinned toolchain download and any generation output happen inside the notebook session. Runtime sessions are finite, so results and downloaded weights last only for the session unless the notebook saves them elsewhere.

## See also

- [GPU rentals](../gpu-rentals.md)
- [GPU jobs](../gpu-jobs.md)
- [Create Kaggle notebooks](kaggle-notebooks.md)
- [Rental platform implementation guide](gpu-rental-platform.md)
