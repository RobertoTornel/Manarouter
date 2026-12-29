use serde::{Deserialize, Serialize};

use crate::gpu::catalog::{KV_CACHE_DTYPES, QUANT_METHODS};

pub const VLLM_SERVE_DOCS_URL: &str = "https://docs.vllm.ai/en/stable/cli/engine_args.html";

pub const LLAMACPP_SERVER_DOCS_URL: &str =
    "https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md";

pub const LLAMA_CPP_PINNED_BUILD: &str = crate::lane::serve::LLAMA_TAG;

pub const VLLM_IMAGE: &str = "vllm/vllm-openai:v0.35.0";

pub const BASALT_VERSION: &str = "v0.11.0";
pub const BASALT_CUDA_IMAGE: &str = "nvidia/cuda:13.0.2-runtime-ubuntu24.04";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelFile {
    Safetensors,
    Gguf,
    Basalt,
    Either,
}

impl ModelFile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Safetensors => "safetensors",
            Self::Gguf => "gguf",
            Self::Basalt => "basalt",
            Self::Either => "either",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServeSurface {
    OpenAiCompat,
}

impl ServeSurface {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai-compat",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    #[serde(rename = "vllm")]
    Vllm,
    #[serde(rename = "llamacpp")]
    LlamaCpp,
    #[serde(rename = "basalt")]
    Basalt,
    #[serde(rename = "maya")]
    Maya,
    #[serde(untagged)]
    Custom(String),
}

impl Engine {
    pub fn as_str(&self) -> String {
        match self {
            Self::Vllm => "vllm".to_string(),
            Self::LlamaCpp => "llamacpp".to_string(),
            Self::Basalt => "basalt".to_string(),
            Self::Maya => "maya".to_string(),
            Self::Custom(name) => format!("custom:{name}"),
        }
    }

    pub fn parse(s: &str) -> Self {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "vllm" => Self::Vllm,
            "llamacpp" | "llama-cpp" | "llama.cpp" => Self::LlamaCpp,
            "basalt" => Self::Basalt,
            "maya" => Self::Maya,
            _ => match lower.strip_prefix("custom:") {
                Some(rest) => Self::Custom(rest.to_string()),
                None => Self::Custom(trimmed.to_string()),
            },
        }
    }

    pub const KNOWN: [&'static str; 4] = ["vllm", "llamacpp", "basalt", "maya"];
}

impl Default for Engine {
    fn default() -> Self {
        Self::Vllm
    }
}

pub fn default_engine() -> Engine {
    Engine::Vllm
}

pub fn default_engine_is_vllm(engine: &Engine) -> bool {
    matches!(engine, Engine::Vllm)
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngineSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub model_file: ModelFile,
    pub serve: ServeSurface,
    pub kv_dtype_values: &'static [&'static str],
    pub quant_ids: &'static [&'static str],
    pub image: Option<&'static str>,
    pub notes: &'static str,
    pub sources: &'static [&'static str],
}

const VLLM_KV_DTYPE_VALUES: &[&str] = &{
    let mut out: [&str; KV_CACHE_DTYPES.len()] = [""; KV_CACHE_DTYPES.len()];
    let mut i = 0;
    while i < KV_CACHE_DTYPES.len() {
        out[i] = KV_CACHE_DTYPES[i].id;
        i += 1;
    }
    out
};

const VLLM_QUANT_IDS: &[&str] = &{
    let mut out: [&str; QUANT_METHODS.len() + crate::gpu::catalog::UNRESOLVED_QUANT_IDS.len()] =
        [""; QUANT_METHODS.len() + crate::gpu::catalog::UNRESOLVED_QUANT_IDS.len()];
    let mut i = 0;
    while i < QUANT_METHODS.len() {
        out[i] = QUANT_METHODS[i].id;
        i += 1;
    }
    let unresolved = crate::gpu::catalog::UNRESOLVED_QUANT_IDS;
    let mut j = 0;
    while j < unresolved.len() {
        out[i] = unresolved[j];
        i += 1;
        j += 1;
    }
    out
};

const LLAMACPP_KV_DTYPE_VALUES: &[&str] = &[
    "f32", "f16", "bf16", "f8_e4m3", "q8_0", "q5_1", "q5_0", "q4_1", "q4_0", "iq4_nl",
];

pub fn llama_cpp_kv_width(dtype: &str) -> Option<f64> {
    Some(match dtype {
        "f32" => 4.0,
        "f16" | "bf16" => 2.0,
        "f8_e4m3" => 1.0,
        "q8_0" => 34.0 / 32.0,
        "q5_1" => 22.0 / 32.0,
        "q5_0" | "q4_1" => 20.0 / 32.0,
        "q4_0" | "iq4_nl" => 18.0 / 32.0,
        _ => return None,
    })
}

const LLAMACPP_QUANT_IDS: &[&str] = &[
    "Q2_K", "Q2_K_S", "Q3_K_S", "Q3_K_M", "Q3_K_L", "Q4_K_S", "Q4_K_M", "Q5_K_S", "Q5_K_M", "Q6_K",
    "Q8_0", "IQ2_XXS", "IQ2_XS", "IQ2_S", "IQ2_M", "IQ3_XXS", "IQ3_S", "IQ3_M", "IQ4_XS", "IQ4_NL",
    "F16", "BF16",
];

const VLLM: EngineSpec = EngineSpec {
    id: "vllm",
    label: "vLLM",
    model_file: ModelFile::Safetensors,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: VLLM_KV_DTYPE_VALUES,
    quant_ids: VLLM_QUANT_IDS,
    image: Some(VLLM_IMAGE),
    notes: "The engine every pre-v0.4.1 deployment used, and the serde default. Sizing, the KV \
            formula and the quantisation matrix all describe this engine; see \
            docs/gpu-rentals.md. The bundle sets \
            VLLM_USE_FLASHINFER_SAMPLER/VLLM_USE_DEEP_GEMM as environment variables, not flags, \
            so they are deliberately absent from the argv built here.",
    sources: &[VLLM_SERVE_DOCS_URL, crate::gpu::catalog::VLLM_KV_CACHE_URL],
};

const LLAMACPP: EngineSpec = EngineSpec {
    id: "llamacpp",
    label: "llama.cpp (llama-server)",
    model_file: ModelFile::Gguf,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: LLAMACPP_KV_DTYPE_VALUES,
    quant_ids: LLAMACPP_QUANT_IDS,
    image: None,
    notes: "Pinned to the same build the Kaggle serving lane downloads (see \
            crate::lane::serve::LLAMA_TAG). Quantisation is chosen by GGUF file choice, not by a \
            server flag, so `quant_ids` lists filename suffixes. The -ctk/-ctv, -c, -np and -ngl \
            spellings below are the server README's; per-slot context is ctx/parallel \
            (server-wide pool divided across slots) unless a per-slot flag is passed, and \
            --kv-unified-per-slot is deliberately NOT emitted by default: its presence at the \
            pinned build is not settled, and a flag a build does not know is a server that \
            refuses to start.",
    sources: &[LLAMACPP_SERVER_DOCS_URL],
};

const BASALT: EngineSpec = EngineSpec {
    id: "basalt",
    label: "Basalt",
    model_file: ModelFile::Basalt,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: &["fp16", "int8", "nvfp4"],
    quant_ids: &["nvfp4", "stq"],
    image: Some(BASALT_CUDA_IMAGE),
    notes: "Basalt v0.11.0: Linux x64 archive (CUDA 13.0.2, driver R580+, glibc 2.38, Python \
            3.12-3.14, cuBLAS 13), Blackwell-only (sm_120/sm_121). Models are .basalt packs, not \
            GGUF; the config schema is version 2 and paths are relative to the config file. The \
            generated bundle extracts the release, runs uv sync, downloads the pack from the Hugging \
            Face repository, and starts bin/basalt serve with --host 0.0.0.0, --port, --allowed-host \
            '*' (Modal's proxy requires auth), --max-context and --max-running. Basalt's api-key is \
            command-line only; the bundle does not set one because the relay sends Modal proxy \
            headers at the edge.",
    sources: &[
        "https://github.com/jesdga95/basalt",
        "https://github.com/jesdga95/basalt/blob/v0.11.0/docs/configuration/index.md",
        "https://github.com/jesdga95/basalt/blob/v0.11.0/docs/platforms.md",
    ],
};

const MAYA: EngineSpec = EngineSpec {
    id: "maya",
    label: "Maya",
    model_file: ModelFile::Either,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: &[],
    quant_ids: &[
        "exl3-3.5",
        "maya-gguf-xs",
        "maya-gguf-s",
        "maya-gguf-m",
        "maya-gguf-l",
    ],
    image: None,
    notes: "LESS-DOCUMENTED; SERVE TEMPLATE BEST-EFFORT; UNVERIFIED. What the project's own \
            material states: a per-model engine family — installation is ./setup.sh --model (NOT \
            a generic serve), and the serving binary is model-specific with flags --port (default \
            8080), --model ID, --parallel N (<= 8), --ds4-quant exl3-3.5, --mmap-experts auto; \
            model files are Maya-GGUF tiers (XS/S/M/L) or EXL3. UNVERIFIED and deliberately \
            minimal in serve_command: the exact flag surface per model, the context-flag family \
            (--ctx-family takes model-specific values) and whether a plain argv (without the \
            setup step) can start a server at all are unconfirmed. A deployment on this row needs \
            engine-specific setup beyond the argv built here.",
    sources: &["https://github.com/mw00/project-maya"],
};

pub static ENGINES: [EngineSpec; 4] = [VLLM, LLAMACPP, BASALT, MAYA];

pub fn engines() -> &'static [EngineSpec] {
    &ENGINES
}

pub fn engine_by_id(id: &str) -> Option<&'static EngineSpec> {
    let wanted = id.trim();
    ENGINES.iter().find(|engine| engine.id == wanted)
}

pub fn spec_for(engine: &Engine) -> Option<&'static EngineSpec> {
    match engine {
        Engine::Vllm => engine_by_id("vllm"),
        Engine::LlamaCpp => engine_by_id("llamacpp"),
        Engine::Basalt => engine_by_id("basalt"),
        Engine::Maya => engine_by_id("maya"),
        Engine::Custom(name) => engine_by_id(name),
    }
}

pub struct ServeSpec<'a> {
    pub engine: &'a Engine,
    pub model_path: &'a str,
    pub model_file: Option<&'a str>,
    pub context: u64,
    pub parallel: u32,
    pub kv_type: Option<&'a str>,
    pub gpu_utilization: Option<f64>,
    pub extra: &'a [String],
}

pub const LLAMA_CPP_KV_BYTES_PER_TOKEN_NOTE: &str =
    "bytes/token/layer = 2 * n_head_kv * head_dim * B(ctk); B: f32=4, f16/bf16=2, f8_e4m3=1,      q8_0=34/32, q4_0/iq4_nl=18/32, q4_1/q5_0=20/32, q5_1=22/32";

impl<'a> ServeSpec<'a> {
    pub fn minimal(engine: &'a Engine, model_path: &'a str, context: u64, parallel: u32) -> Self {
        Self {
            engine,
            model_path,
            model_file: None,
            context,
            parallel,
            kv_type: None,
            gpu_utilization: None,
            extra: &[],
        }
    }
}

pub fn split_command(command: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if let Some(arg) = current.take() {
                    out.push(arg);
                }
            }
            '\\' => current.get_or_insert_with(String::new).push(chars.next()?),
            '\'' => {
                let buf = current.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => buf.push(c),
                        None => return None,
                    }
                }
            }
            '"' => {
                let buf = current.get_or_insert_with(String::new);
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(escaped @ ('\\' | '"')) => buf.push(escaped),
                            Some(other) => {
                                buf.push('\\');
                                buf.push(other);
                            }
                            None => return None,
                        },
                        Some(c) => buf.push(c),
                        None => return None,
                    }
                }
            }
            _ => current.get_or_insert_with(String::new).push(c),
        }
    }
    if let Some(arg) = current {
        out.push(arg);
    }
    Some(out)
}

pub fn serve_command(spec: &ServeSpec<'_>) -> Vec<String> {
    match spec.engine {
        Engine::Vllm => {
            let mut cmd = vec![
                "vllm".to_string(),
                "serve".to_string(),
                spec.model_path.to_string(),
                "--served-model-name".to_string(),
                spec.model_path.to_string(),
            ];
            if spec.context > 0 {
                cmd.push("--max-model-len".to_string());
                cmd.push(spec.context.to_string());
            }
            if spec.parallel > 0 {
                cmd.push("--max-num-seqs".to_string());
                cmd.push(spec.parallel.to_string());
            }
            if let Some(kv) = spec.kv_type {
                if kv != "auto" {
                    cmd.push("--kv-cache-dtype".to_string());
                    cmd.push(kv.to_string());
                }
            }
            if let Some(util) = spec.gpu_utilization {
                cmd.push("--gpu-memory-utilization".to_string());
                cmd.push(util.to_string());
            }
            cmd.extend(spec.extra.iter().cloned());
            cmd
        }
        Engine::LlamaCpp => {
            let model = spec.model_file.unwrap_or(spec.model_path);
            let mut cmd = vec![
                "llama-server".to_string(),
                "-m".to_string(),
                model.to_string(),
                "-c".to_string(),
                spec.context.to_string(),
                "-np".to_string(),
                spec.parallel.to_string(),
            ];
            if let Some(kv) = spec.kv_type {
                cmd.push("-ctk".to_string());
                cmd.push(kv.to_string());
                cmd.push("-ctv".to_string());
                cmd.push(kv.to_string());
            }
            cmd.push("-ngl".to_string());
            cmd.push("999".to_string());
            cmd.extend(spec.extra.iter().cloned());
            cmd
        }
        Engine::Basalt => {
            let model = spec.model_file.unwrap_or(spec.model_path);
            let mut cmd = vec![
                "bin/basalt".to_string(),
                "serve".to_string(),
                "--model".to_string(),
                model.to_string(),
            ];
            if !spec.model_path.is_empty() && spec.model_path != model {
                cmd.push("--alias".to_string());
                cmd.push(spec.model_path.to_string());
            }
            if let Some(kv) = spec.kv_type {
                if !matches!(kv, "auto" | "") {
                    cmd.push("--kv".to_string());
                    cmd.push(kv.to_string());
                }
            }
            if spec.context > 0 {
                cmd.push("--max-context".to_string());
                cmd.push(spec.context.to_string());
            }
            if spec.parallel > 0 {
                cmd.push("--max-running".to_string());
                cmd.push(spec.parallel.to_string());
            }
            cmd.extend(spec.extra.iter().cloned());
            cmd
        }
        Engine::Maya => {
            let mut cmd = vec![
                "maya-serve".to_string(),
                "--model".to_string(),
                spec.model_path.to_string(),
            ];
            if spec.parallel > 0 {
                cmd.push("--parallel".to_string());
                cmd.push(spec.parallel.to_string());
            }
            cmd.extend(spec.extra.iter().cloned());
            cmd
        }
        Engine::Custom(command) => split_command(command).unwrap_or_default(),
    }
}
