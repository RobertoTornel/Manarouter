use serde::Deserialize;
use serde_json::Value;

use super::{code_cell, model_repo};
use crate::gpu::engine::engine_by_id;

#[derive(Deserialize)]
pub struct LlamaNotebook {
    pub model: String,
    pub revision: Option<String>,
    pub model_file: Option<String>,
    pub weight_quant: Option<String>,
    pub cache_quant: Option<String>,
    pub context: Option<u32>,
    pub max_tokens: Option<u32>,
}

impl LlamaNotebook {
    pub(super) fn cells(self) -> Result<[Value; 3], &'static str> {
        let model = model_repo(&self.model)?;
        let revision = self.revision.as_deref().unwrap_or("main").trim();
        let file = self.model_file.as_deref().unwrap_or_default().trim();
        let engine = engine_by_id("llamacpp").expect("llama.cpp catalog entry");
        let quant = self.weight_quant.as_deref().unwrap_or("Q4_K_M");
        let cache = self.cache_quant.as_deref().unwrap_or("f16");
        let context = self.context.unwrap_or(4096);
        let max_tokens = self.max_tokens.unwrap_or(256);
        if revision.is_empty() || revision.len() > 200 || revision.chars().any(char::is_control) {
            return Err("Enter a valid Hugging Face revision");
        }
        if !file.is_empty() && !valid_gguf_file(file) {
            return Err("Enter a relative path to a GGUF model file");
        }
        if !engine.quant_ids.contains(&quant) || !engine.kv_dtype_values.contains(&cache) {
            return Err("Choose a supported llama.cpp weight and cache quantization");
        }
        if context < 512 || max_tokens == 0 || max_tokens >= context {
            return Err(
                "Use a context of at least 512 tokens and an output limit below the context",
            );
        }
        let settings = format!(
            "MODEL_REPO = {model}\nREVISION = {revision}\nMODEL_FILE = {file}\nWEIGHT_QUANT = {quant}\nCACHE_QUANT = {cache}\nCONTEXT = {context}\nMAX_TOKENS = {max_tokens}\nLLAMA_TAG = {tag}",
            model = python_string(model),
            revision = python_string(revision),
            file = python_string(file),
            quant = python_string(quant),
            cache = python_string(cache),
            tag = python_string(crate::lane::serve::LLAMA_TAG),
        );
        Ok([
            code_cell("settings", &settings),
            code_cell("setup-llama", include_str!("notebook_llama.py")),
            code_cell(
                "generate",
                r#"prompt = "Explain how a solar panel works."
subprocess.run(
    [str(llama_cli), "--model", model_path, "--ctx-size", str(CONTEXT),
     "--cache-type-k", CACHE_QUANT, "--cache-type-v", CACHE_QUANT,
     "--n-gpu-layers", "999", "--flash-attn", "on", "--n-predict", str(MAX_TOKENS),
     "--single-turn", "--prompt", prompt],
    env=env, stdin=subprocess.DEVNULL, check=True,
)"#,
            ),
        ])
    }
}

pub fn valid_gguf_file(file: &str) -> bool {
    valid_model_file(file, ".gguf")
}

/// A safe relative path to a `.basalt` pack inside a Hugging Face repository.
pub fn valid_basalt_file(file: &str) -> bool {
    valid_model_file(file, ".basalt")
}

fn valid_model_file(file: &str, suffix: &str) -> bool {
    file.len() <= 512
        && file.to_ascii_lowercase().ends_with(suffix)
        && file.split('/').all(|part| !matches!(part, "" | "." | ".."))
        && !file
            .chars()
            .any(|c| matches!(c, '\\' | '?' | '#') || c.is_control())
}

fn python_string(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize to a Python-compatible literal")
}
