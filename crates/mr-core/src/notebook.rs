//! Build portable Jupyter notebooks without allocating a runtime.

#[path = "notebook_llama.rs"]
mod llama;
pub use llama::{valid_basalt_file, valid_gguf_file, LlamaNotebook};
use serde::Deserialize;
use serde_json::{json, Value};

pub const MAX_SCRIPT_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
pub struct NotebookRequest {
    pub gpu: Option<String>,
    #[serde(flatten)]
    pub workload: NotebookWorkload,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NotebookWorkload {
    Inference { model: String },
    LlamaCpp(LlamaNotebook),
    Custom { script: String },
}

impl NotebookRequest {
    pub fn build(self) -> Result<Value, &'static str> {
        let gpu = self.gpu.as_deref().unwrap_or("GPU").trim();
        if gpu.is_empty()
            || gpu.len() > 48
            || !gpu
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" _-".contains(&b))
        {
            return Err("Enter a GPU name using letters, numbers, spaces, underscores or dashes");
        }

        let mut cells = vec![json!({
            "id": "runtime",
            "cell_type": "markdown",
            "metadata": {},
            "source": format!(
                "Preferred accelerator: **{gpu}**. Select the GPU in your notebook runtime settings before running the cells."
            ),
        })];
        match self.workload {
            NotebookWorkload::Inference { model } => {
                let model = model_repo(&model)?;
                cells.extend([
                    code_cell("dependencies", "%pip install -q 'transformers>=4.48,<5'"),
                    code_cell(
                        "load-model",
                        &format!(
                            "import torch\nfrom transformers import pipeline\n\nif not torch.cuda.is_available():\n    raise RuntimeError('Select a GPU runtime and rerun this cell.')\n\ngenerate = pipeline(\n    'text-generation',\n    model='{model}',\n    device=0,\n    torch_dtype=torch.float16,\n    trust_remote_code=False,\n)"
                        ),
                    ),
                    code_cell(
                        "generate",
                        "prompt = 'Explain how a solar panel works.'\nresult = generate(prompt, max_new_tokens=128, return_full_text=False)\nprint(result[0]['generated_text'])",
                    ),
                ]);
            }
            NotebookWorkload::LlamaCpp(spec) => cells.extend(spec.cells()?),
            NotebookWorkload::Custom { script } => {
                if script.len() > MAX_SCRIPT_BYTES || script.trim().is_empty() {
                    return Err("Enter Python code between 1 byte and 256 KiB");
                }
                cells.push(code_cell("custom", &script));
            }
        }
        Ok(json!({
            "nbformat": 4,
            "nbformat_minor": 5,
            "metadata": {
                "accelerator": "GPU",
                "kernelspec": {"display_name": "Python 3", "language": "python", "name": "python3"},
            },
            "cells": cells,
        }))
    }
}

fn model_repo(model: &str) -> Result<&str, &'static str> {
    let model = model.trim();
    if model.split_once('/').is_some_and(|(owner, repo)| {
        [owner, repo].into_iter().all(|part| {
            (1..=96).contains(&part.len())
                && part.as_bytes()[0].is_ascii_alphanumeric()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
    }) {
        Ok(model)
    } else {
        Err("Enter a Hugging Face model as owner/repo")
    }
}

fn code_cell(id: &str, source: &str) -> Value {
    json!({
        "id": id,
        "cell_type": "code",
        "metadata": {},
        "execution_count": null,
        "outputs": [],
        "source": source,
    })
}
