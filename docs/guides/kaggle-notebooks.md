# Kaggle notebooks

_Simplify, then add lightness_

This guide covers creating and running Kaggle notebooks for GPU inference, and where serving fits. For accounts, deployments and lane boundaries, see [GPU rentals](../gpu-rentals.md). For finite job lanes in general, see [GPU jobs](../gpu-jobs.md).

## Notebook sessions

A Kaggle notebook is a downloadable `.ipynb` file that the operator imports in Kaggle and runs there as a kernel session. Notebook inference is finite interactive text generation inside Kaggle's managed runtime. It does not create a relay deployment. Kaggle allocates no GPU until a session actually runs, and a free account draws on a weekly GPU-hours allowance. Kaggle's own documentation describes the notebook editor, import paths, and runtime and accelerator options at <https://www.kaggle.com/docs/notebooks>.

For a dedicated serving kernel with a tunnel endpoint, see [GPU rentals](../gpu-rentals.md).

## Part 2 — Create a notebook in the panel

Open **GPU rentals → Add model**, choose **Kaggle**, and select **Create notebook**. The dialog is the same one Colab uses, with **llama.cpp (GGUF)** as the default notebook type; its fields are described in [Create Colab notebooks](colab-notebooks.md). **Download notebook** saves the `.ipynb` file.

| Field | Meaning |
| --- | --- |
| **GPU** | The accelerator preference recorded in the notebook, such as `T4` |
| **Notebook type** | **llama.cpp (GGUF)**, **Transformers**, or **Custom Python** |
| **Model** | A Hugging Face `owner/repo` reference, shown for llama.cpp and Transformers. The llama.cpp type requires a public GGUF repository |
| **Python code** | The script body, shown for Custom Python |

The **GPU** choice offers **T4 ×2**, **L4**, or any available GPU. The generated notebook records your preference. Select the session's accelerator in Kaggle's notebook settings. Kaggle grants it subject to quota and availability.

## Part 3 — Create a notebook from the CLI

The `mr notebook create` command is offline and platform-neutral: the same `.ipynb` imports into Kaggle or Colab. It writes the notebook to standard output, so redirect the result into a file.

```sh
mr notebook create --llama-cpp --model owner/gguf-repo --quant Q4_K_M --cache-quant q8_0 --context 4096 --gpu T4 > model.ipynb
mr notebook create --model owner/repo --gpu T4 > model.ipynb
mr notebook create --script task.py --gpu T4 > task.ipynb
```

Without `--llama-cpp`, `--model` generates a Transformers notebook as before. With `--llama-cpp`, the model must be a public Hugging Face GGUF repository; `--quant`, `--cache-quant`, `--context`, `--max-tokens`, `--gguf-file` and `--revision` adjust the settings the notebook prefills, and the defaults match the panel dialog. The `--script` form wraps a local Python file as a Custom Python notebook. `--gpu` records the accelerator preference and defaults to the generic entry when omitted. The command makes no network calls and needs no Kaggle sign-in.

## Part 4 — Run the notebook in Kaggle

Import the downloaded file through **File → Import Notebook** in the notebook editor. Select a GPU and enable internet access in the session settings before running the cells; the GGUF download and the pinned llama.cpp toolchain download both need internet. Select the accelerator first, then run all cells. Model weights and generation results live inside the session. Save outputs you want to keep through Kaggle's notebook output controls. [Kaggle Notebooks](https://www.kaggle.com/docs/notebooks)

The llama.cpp setup cell checks for an NVIDIA GPU. Use **Probe** and the estimated-sessions readout to choose a model and context that fit the selected GPU. For a Transformers notebook, choose a public text-generation model whose weights fit the GPU.

## See also

- [GPU rentals](../gpu-rentals.md)
- [Create Colab notebooks](colab-notebooks.md)
- [GPU jobs](../gpu-jobs.md)
- [Rental platform implementation guide](gpu-rental-platform.md)
