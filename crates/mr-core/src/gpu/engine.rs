//! The inference-engine catalogue: what each serving engine is, and the exact command line it
//! receives.
//!
//! ## Why this is a table next to [`crate::gpu::catalog`]
//!
//! A rental deployment names three things: the card ([`crate::gpu::catalog`]), the platform
//! ([`crate::gpu::catalog::PLATFORMS`]) and — from v0.4.1 — the *engine* that serves the model on
//! that card. The engine decides the argv, the model-file format, the KV-cache vocabulary and the
//! quantisation vocabulary, so it gets the same treatment as the cards: a static table, a source
//! comment on every constant, and an honest `unverified` marker wherever the sources do not settle
//! a question. Like the rest of this module tree there is no I/O, no clock and no HTTP here: the
//! whole file answers questions from constants and from caller-supplied facts.
//!
//! ## The rule the command builder obeys
//!
//! [`serve_command`] produces the **exact argv the engine server receives** — the same vector the
//! panel shows in its advanced dropdown and the bundle embeds. The vLLM branch is pinned to the
//! generated command in `crates/manarouter-conductor/src/gpu_api.rs` (the `args = [...]` list
//! in `deployment_bundle`); a change there and a change here must land together or the golden
//! tests on either side fail. That divergence tripwire is deliberate: mr-core is the single source
//! for the command's *shape*, and the conductor template stays the reference for the *file* it is
//! embedded in.

use serde::{Deserialize, Serialize};

use crate::gpu::catalog::{KV_CACHE_DTYPES, QUANT_METHODS};

/// Where the vLLM flag surface below was read from: the engine's own argument documentation.
pub const VLLM_SERVE_DOCS_URL: &str = "https://docs.vllm.ai/en/stable/cli/engine_args.html";

/// Where the llama.cpp server flag surface was read from: the server's own README.
pub const LLAMACPP_SERVER_DOCS_URL: &str =
    "https://github.com/ggml-org/llama.cpp/blob/master/tools/server/README.md";

/// The llama.cpp release the serving lane pins. Shared with [`crate::lane::serve::LLAMA_TAG`] by
/// value: the pin is one fact and must not be able to drift between the Kaggle kernel and the argv
/// built here.
pub const LLAMA_CPP_PINNED_BUILD: &str = crate::lane::serve::LLAMA_TAG;

/// The vLLM image the generated bundle pins. Mirrored from the conductor's `deployment_bundle`
/// template (`vllm/vllm-openai:v0.35.0`, a CUDA 13.2.1 image); the two must agree or a bundle's
/// image and its argv describe different engines.
pub const VLLM_IMAGE: &str = "vllm/vllm-openai:v0.35.0";

/// The Basalt release the generated bundle installs. Basalt publishes Linux archives rather than
/// a Docker image; the archive URL and its CUDA/glibc requirements are part of the pin.
pub const BASALT_VERSION: &str = "v0.11.0";
/// The CUDA runtime base image Basalt's generated bundle uses. Basalt v0.11.0's Linux archives are
/// built for CUDA 13.0.2, driver R580+, glibc 2.38 and GLIBCXX_3.4.32 (Ubuntu 24.04).
pub const BASALT_CUDA_IMAGE: &str = "nvidia/cuda:13.0.2-runtime-ubuntu24.04";

/// What model-file format an engine's weights come in.
///
/// This decides which [`crate::rental::RentalDeployment`] field carries the weights: a
/// safetensors engine is pointed at a repository id, a GGUF engine at a file inside one, and an
/// engine that takes either accepts both spellings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelFile {
    /// HuggingFace safetensors shards; the repository id is the model reference.
    Safetensors,
    /// GGUF; a specific file inside the repository is the model reference.
    Gguf,
    /// A Basalt `.basalt` pack, a file inside a Hugging Face repository.
    Basalt,
    /// Either spelling is accepted; the engine (or its launcher) sorts it out.
    Either,
}

impl ModelFile {
    /// The wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Safetensors => "safetensors",
            Self::Gguf => "gguf",
            Self::Basalt => "basalt",
            Self::Either => "either",
        }
    }
}

/// The serving surface an engine exposes, as far as this catalogue states it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ServeSurface {
    /// An OpenAI-compatible HTTP server (all four catalogued engines).
    OpenAiCompat,
}

impl ServeSurface {
    /// The wire spelling.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompat => "openai-compat",
        }
    }
}

/// Which inference engine serves a deployment's model.
///
/// The known engines are variants rather than plain strings so the panel can offer them, but the
/// set is deliberately open — the same reasoning that keeps [`crate::rental::RentalPlatform`]
/// open: a new serving engine should be recordable before this crate ships a release for it.
/// Serialisation is an untagged single-word string (`"vllm"`, `"llamacpp"`, ...), and an
/// unknown word deserialises as [`Engine::Custom`] carrying that word, so a config written by a
/// newer release still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Engine {
    /// vLLM — the engine every deployment written before v0.4.1 used, and the serde default.
    #[serde(rename = "vllm")]
    Vllm,
    /// llama.cpp's `llama-server`.
    ///
    /// The id is the single word `llamacpp` (the serving lane's own spelling), so the rename
    /// is explicit: a blanket kebab-case rename would produce `llama-cpp`, a different id.
    #[serde(rename = "llamacpp")]
    LlamaCpp,
    /// Basalt.
    #[serde(rename = "basalt")]
    Basalt,
    /// Maya.
    #[serde(rename = "maya")]
    Maya,
    /// Any other engine, by its own slug.
    #[serde(untagged)]
    Custom(String),
}

impl Engine {
    /// The stable identifier written to config and shown in the panel.
    ///
    /// The known variants return their single-word id; [`Engine::Custom`] returns the slug it
    /// carries, prefixed `custom:` so a slug that collides with a future built-in name cannot
    /// silently change meaning on a re-parse.
    pub fn as_str(&self) -> String {
        match self {
            Self::Vllm => "vllm".to_string(),
            Self::LlamaCpp => "llamacpp".to_string(),
            Self::Basalt => "basalt".to_string(),
            Self::Maya => "maya".to_string(),
            Self::Custom(name) => format!("custom:{name}"),
        }
    }

    /// Parse an engine identifier, accepting the `custom:<x>` spelling written by
    /// [`Self::as_str`].
    ///
    /// Case-insensitive and trimmed, like [`crate::rental::RentalPlatform::parse`]; an unknown
    /// word becomes [`Engine::Custom`] rather than an error, because a config written by a newer
    /// release must still load here.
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

    /// Every engine this build knows by name, for a panel's dropdown.
    pub const KNOWN: [&'static str; 4] = ["vllm", "llamacpp", "basalt", "maya"];
}

impl Default for Engine {
    /// vLLM: every deployment recorded before engines existed used it, so it is the only honest
    /// default for a field those records do not carry.
    fn default() -> Self {
        Self::Vllm
    }
}

/// The serde default for [`crate::rental::RentalDeployment::engine`].
///
/// A named function, because `#[serde(default = "...")]` needs one; paired with
/// [`default_engine_is_vllm`] so the skip condition and the default cannot drift apart.
pub fn default_engine() -> Engine {
    Engine::Vllm
}

/// Whether an engine is the serde default (vLLM) and therefore omitted from the wire form.
///
/// Kept next to [`default_engine`] so the two cannot drift: if the default ever changes, this
/// predicate must change with it or a default-valued field would be written while another absent
/// one claims it is the default.
pub fn default_engine_is_vllm(engine: &Engine) -> bool {
    matches!(engine, Engine::Vllm)
}

/// One inference engine, with everything the panel and the bundle need to drive it.
///
/// The shape mirrors [`crate::gpu::catalog::PlatformSpec`]: a static, read-only record whose
/// every field carries its provenance in a neighbouring field or a source comment. Adding an
/// engine is one more entry in [`ENGINES`] plus tests — no enum change is needed to *list* one,
/// only to make it a named [`Engine`] variant with a serde spelling.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EngineSpec {
    /// Stable engine id, matching [`Engine::as_str`] for the known variants.
    pub id: &'static str,
    /// Display name.
    pub label: &'static str,
    /// What model-file format the engine's weights come in.
    pub model_file: ModelFile,
    /// The serving surface the engine exposes.
    pub serve: ServeSurface,
    /// Every KV-cache type the engine accepts, in the order the panel offers them.
    pub kv_dtype_values: &'static [&'static str],
    /// Every weight-quantisation identifier the engine accepts. For vLLM these are
    /// `--quantization` values; for llama.cpp they are the GGUF filename-suffix family, because
    /// quantisation is chosen by *which file* is downloaded, not by a flag.
    pub quant_ids: &'static [&'static str],
    /// The container image a bundle pins, when the engine is distributed as one.
    pub image: Option<&'static str>,
    /// What is known, and — just as loudly — what is not. An engine with unverified facts says so
    /// here rather than letting a plausible-looking default stand in for research.
    pub notes: &'static str,
    /// Where the facts in this row were read from.
    pub sources: &'static [&'static str],
}

/// vLLM's `--kv-cache-dtype` values, restated as plain strings from the catalog's typed table.
///
/// Sourced from [`KV_CACHE_DTYPES`] rather than retyped independently, so adding a dtype to the
/// catalog adds it here; the const block below is what keeps the two from drifting. The order is
/// the catalog's: `auto` first, because it is the default.
const VLLM_KV_DTYPE_VALUES: &[&str] = &{
    let mut out: [&str; KV_CACHE_DTYPES.len()] = [""; KV_CACHE_DTYPES.len()];
    let mut i = 0;
    while i < KV_CACHE_DTYPES.len() {
        out[i] = KV_CACHE_DTYPES[i].id;
        i += 1;
    }
    out
};

/// vLLM's `--quantization` vocabulary: the catalog's matrix ids plus the shorthands vLLM
/// accepts that this catalog carries no verified per-card row for
/// ([`crate::gpu::catalog::UNRESOLVED_QUANT_IDS`]).
///
/// Sourced from [`QUANT_METHODS`] and `UNRESOLVED_QUANT_IDS` for the same reason as
/// [`VLLM_KV_DTYPE_VALUES`]: one definition, no drift.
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

/// llama.cpp's KV-cache type vocabulary, as `-ctk`/`--cache-type-k` and
/// `-ctv`/`--cache-type-v` accept it (the server README's type table; the default is `f16`).
///
/// There is no single `--kv-cache-dtype` spelling here — that is vLLM's. `f8_e4m3` is
/// llama.cpp's own spelling of the format vLLM writes `fp8_e4m3`; the two vocabularies are
/// deliberately *not* normalised into each other, because the string the engine receives is the
/// string this table stores.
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

/// The GGUF quantisation suffix family, as free-form strings.
///
/// Quantisation in llama.cpp is chosen by *file choice* — `model-Q4_K_M.gguf` versus
/// `model-Q8_0.gguf` — not by a server flag, so this list is the filename-suffix vocabulary the
/// panel offers, not argv fragments. The common K-quant, I-quant and legacy names are listed; the
/// list is a vocabulary, not a statement that every build of every model ships every entry.
const LLAMACPP_QUANT_IDS: &[&str] = &[
    "Q2_K", "Q2_K_S", "Q3_K_S", "Q3_K_M", "Q3_K_L", "Q4_K_S", "Q4_K_M", "Q5_K_S", "Q5_K_M", "Q6_K",
    "Q8_0", "IQ2_XXS", "IQ2_XS", "IQ2_S", "IQ2_M", "IQ3_XXS", "IQ3_S", "IQ3_M", "IQ4_XS", "IQ4_NL",
    "F16", "BF16",
];

/// The vLLM entry. The flag set and image pin are exactly the generated bundle's
/// (`crates/manarouter-conductor/src/gpu_api.rs`, `deployment_bundle`); [facts: vLLM docs].
const VLLM: EngineSpec = EngineSpec {
    id: "vllm",
    label: "vLLM",
    model_file: ModelFile::Safetensors,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: VLLM_KV_DTYPE_VALUES,
    quant_ids: VLLM_QUANT_IDS,
    // The image the generated bundle pins; changing one side changes both or a golden test fails.
    image: Some(VLLM_IMAGE),
    notes: "The engine every pre-v0.4.1 deployment used, and the serde default. Sizing, the KV \
            formula and the quantisation matrix all describe this engine; see \
            docs/gpu-rentals.md. The bundle sets \
            VLLM_USE_FLASHINFER_SAMPLER/VLLM_USE_DEEP_GEMM as environment variables, not flags, \
            so they are deliberately absent from the argv built here.",
    sources: &[VLLM_SERVE_DOCS_URL, crate::gpu::catalog::VLLM_KV_CACHE_URL],
};

/// The llama.cpp entry. Flags per the server README; the build is pinned to
/// [`LLAMA_CPP_PINNED_BUILD`] exactly as the Kaggle serving lane pins it.
/// [facts: llama.cpp server README]
const LLAMACPP: EngineSpec = EngineSpec {
    id: "llamacpp",
    label: "llama.cpp (llama-server)",
    model_file: ModelFile::Gguf,
    serve: ServeSurface::OpenAiCompat,
    kv_dtype_values: LLAMACPP_KV_DTYPE_VALUES,
    quant_ids: LLAMACPP_QUANT_IDS,
    // llama.cpp is distributed as a prebuilt release archive, not a Docker image; the serving
    // lane downloads the pinned build inside the kernel. No image is therefore claimed here.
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

/// The Basalt entry. Verified against Basalt v0.11.0's docs, config v2 schema and CLI flag table.
const BASALT: EngineSpec = EngineSpec {
    id: "basalt",
    label: "Basalt",
    model_file: ModelFile::Basalt,
    serve: ServeSurface::OpenAiCompat,
    // The schema's KV vocabulary per model family includes fp16/int8/nvfp4/k8v4/k8v5 etc.; the
    // common baseline is fp16 (unset default) and int8 (the recommended half-memory choice). The
    // catalog leaves the engine's full per-model list to the flag table rather than promising a
    // family-specific value here.
    kv_dtype_values: &["fp16", "int8", "nvfp4"],
    // Quantisation is baked into the .basalt pack (NVFP4 and STQ pack variants), not a server flag.
    quant_ids: &["nvfp4", "stq"],
    // Basalt distributes Linux archives rather than an image; the bundle builds on NVIDIA's CUDA
    // runtime base image and extracts basalt-v0.11.0-linux-x64.tar.gz.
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

/// The Maya entry. [facts: project README; serve template unverified — see notes]
const MAYA: EngineSpec = EngineSpec {
    id: "maya",
    label: "Maya",
    model_file: ModelFile::Either,
    serve: ServeSurface::OpenAiCompat,
    // The project's own material names no KV-cache type knob; the array stays empty rather than
    // borrowing llama.cpp's or vLLM's vocabulary, which would be an invented fact.
    kv_dtype_values: &[],
    quant_ids: &[
        "exl3-3.5",
        "maya-gguf-xs",
        "maya-gguf-s",
        "maya-gguf-m",
        "maya-gguf-l",
    ],
    // No published container image is known; the project documents a per-model setup script.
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

/// Every engine in the catalog, in the order the API returns them.
pub static ENGINES: [EngineSpec; 4] = [VLLM, LLAMACPP, BASALT, MAYA];

/// All engines.
pub fn engines() -> &'static [EngineSpec] {
    &ENGINES
}

/// Look an engine up by its catalog id.
pub fn engine_by_id(id: &str) -> Option<&'static EngineSpec> {
    let wanted = id.trim();
    ENGINES.iter().find(|engine| engine.id == wanted)
}

/// The spec for an [`Engine`], following a `Custom` slug to a catalog row when one matches.
pub fn spec_for(engine: &Engine) -> Option<&'static EngineSpec> {
    match engine {
        Engine::Vllm => engine_by_id("vllm"),
        Engine::LlamaCpp => engine_by_id("llamacpp"),
        Engine::Basalt => engine_by_id("basalt"),
        Engine::Maya => engine_by_id("maya"),
        Engine::Custom(name) => engine_by_id(name),
    }
}

/// One engine-server launch request: everything [`serve_command`] needs.
///
/// The fields are the deployment's *decisions*, not the engine's facts — which model, how much
/// context, how many parallel sequences — plus an escape hatch (`extra`) for flags this struct
/// has no field for. `model_path` is the repository id for a safetensors engine and the model
/// reference for a GGUF one; `model_file` is the file inside the repository, which only a GGUF
/// engine consumes.
pub struct ServeSpec<'a> {
    /// Which engine's command line to build.
    pub engine: &'a Engine,
    /// The model reference: an HF repo id (`org/model`) for vLLM; for llama.cpp the path or repo
    /// id the `-m` argument is built from.
    pub model_path: &'a str,
    /// The GGUF file inside the repository, when the engine wants one.
    pub model_file: Option<&'a str>,
    /// Context length. For vLLM this is `--max-model-len`; for llama.cpp it is `-c`, the
    /// server-wide pool.
    pub context: u64,
    /// Parallel sequences / request slots. For vLLM this is `--max-num-seqs`; for llama.cpp
    /// `-np`.
    pub parallel: u32,
    /// The KV-cache type from the engine's own `kv_dtype_values`, or `None` to omit the flag
    /// and let the engine default.
    pub kv_type: Option<&'a str>,
    /// GPU memory utilisation, when the engine takes one. vLLM: `--gpu-memory-utilization`
    /// (a 0.0-1.0 fraction). llama.cpp has no such fraction flag, so it is ignored there.
    pub gpu_utilization: Option<f64>,
    /// Extra arguments appended verbatim after the generated ones, one per argument.
    pub extra: &'a [String],
}

/// The per-slot KV bytes-per-token arithmetic the sizing work builds on, recorded here because it
/// is an engine fact and the sizing module is engine-agnostic.
///
/// Bytes per token per layer is `2 * n_head_kv * head_dim * B(ctk)` — the factor 2 is the K and
/// V caches, which llama.cpp sizes identically unless told otherwise — and the whole cache is that
/// times the layer count and the per-slot context. `B` is the bytes per element of the cache
/// type: 4 for f32, 2 for f16 and bf16, 1 for f8_e4m3, and for the quantised types the width of
/// the block times its cost over 32 elements: 34/32 for q8_0, 18/32 for q4_0 and iq4_nl, 20/32
/// for q4_1 and q5_0, 22/32 for q5_1. Total VRAM is then roughly weights + KV total + compute
/// buffers (about 0.3-1.5 GiB, model-dependent) + framework overhead + margin, and the largest
/// safe slot count is the floor of (VRAM budget) / (bytes per token) / (per-slot context).
/// [facts: llama.cpp; the per-type widths are the quant block arithmetic, not measured].
pub const LLAMA_CPP_KV_BYTES_PER_TOKEN_NOTE: &str =
    "bytes/token/layer = 2 * n_head_kv * head_dim * B(ctk); B: f32=4, f16/bf16=2, f8_e4m3=1,      q8_0=34/32, q4_0/iq4_nl=18/32, q4_1/q5_0=20/32, q5_1=22/32";

impl<'a> ServeSpec<'a> {
    /// A spec with only the required fields: engine, model, context and parallelism.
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

/// A shlex-style argument splitter, implemented here because adding a dependency for twenty lines
/// is not a trade this crate makes.
///
/// Splits on whitespace, honours single and double quotes (a quoted section may contain spaces and
/// the quote characters themselves via backslash escapes), honours backslash escaping outside
/// quotes, and never produces an empty argument from surrounding whitespace. An unterminated quote
/// or a trailing lone backslash yields `None` rather than a command that would mean something
/// else once a shell saw it.
#[allow(unused_assignments)] // the flag is re-stored in every push arm; the lint cannot see
                             // the intervening whitespace-arm read across loop iterations
pub fn split_command(command: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut has_current = false;
    let mut chars = command.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\n' | '\r' => {
                if has_current {
                    out.push(std::mem::take(&mut current));
                    has_current = false;
                }
            }
            '\\' => {
                // Outside quotes a backslash escapes the next character. An unpaired trailing
                // backslash is a malformed command, not an empty one.
                current.push(chars.next()?);
                has_current = true;
            }
            '\'' => {
                // Single quotes: everything literal until the closing quote; no escapes at all.
                loop {
                    match chars.next() {
                        Some('\'') => {
                            // A quoted section is an argument even when empty: `""` must yield
                            // an empty argv entry, not nothing.
                            has_current = true;
                            break;
                        }
                        Some(c) => {
                            current.push(c);
                            has_current = true;
                        }
                        None => return None,
                    }
                }
            }
            '"' => {
                loop {
                    match chars.next() {
                        Some('"') => {
                            has_current = true;
                            break;
                        }
                        Some('\\') => match chars.next() {
                            // Inside double quotes only these two escape; any other backslash is
                            // kept literally, which is what a shell does.
                            Some(escaped @ ('\\' | '"')) => {
                                current.push(escaped);
                                has_current = true;
                            }
                            Some(other) => {
                                current.push('\\');
                                current.push(other);
                                has_current = true;
                            }
                            None => return None,
                        },
                        Some(c) => {
                            current.push(c);
                            has_current = true;
                        }
                        None => return None,
                    }
                }
            }
            _ => {
                current.push(c);
                has_current = true;
            }
        }
    }
    if has_current {
        out.push(current);
    }
    Some(out)
}

/// Build the exact argv the engine server receives.
///
/// One branch per engine; the vLLM branch is pinned to the conductor's generated command and the
/// golden tests on both sides keep them from drifting. `Custom` passes the operator's command
/// through [`split_command`] verbatim — no generated flags are added to it, because a command
/// the operator wrote is a command the operator owns.
///
/// An empty `extra` appends nothing, a `None` `kv_type` omits the flag entirely, and an
/// engine whose spec carries no facts for a knob does not get a flag invented for it.
pub fn serve_command(spec: &ServeSpec<'_>) -> Vec<String> {
    match spec.engine {
        Engine::Vllm => {
            // Pinned to the conductor's generated `args = [...]` in `deployment_bundle`
            // (crates/manarouter-conductor/src/gpu_api.rs): model, then the flags in the same
            // order the template emits them. The template's `--host`/`--port` come from the
            // platform wiring, not from the deployment, so they are not built here.
            let mut cmd = vec![
                "vllm".to_string(),
                "serve".to_string(),
                spec.model_path.to_string(),
                // The template passes the served model name unconditionally: the relay resolves
                // the model by the name the deployment was created under.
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
                // "auto" is vLLM's default and the template emits no flag for it; matching that
                // keeps the generated command identical for default deployments.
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
            // Flags per the llama.cpp server README; the pinned build is the serving lane's
            // LLAMA_TAG. Per-slot context is ctx/parallel by default; no per-slot flag is emitted
            // by default (--kv-unified-per-slot's presence at the pinned build is unsettled).
            // Confirmed against the pinned build's own README
            // (https://raw.githubusercontent.com/ggml-org/llama.cpp/b13665/tools/server/README.md,
            // lines 71-72): -ctk/-ctv carry the values this file's vocabulary lists, so the flag
            // surface below is the documented one, not a guess.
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
                // K and V take the same type unless extra carries an override; that is what the
                // serving lane does, and one knob is what the deployment model stores.
                cmd.push("-ctk".to_string());
                cmd.push(kv.to_string());
                cmd.push("-ctv".to_string());
                cmd.push(kv.to_string());
            }
            // All layers offloaded: the deployment model assumes a GPU-only server, matching the
            // serving lane's kernel.
            // The pinned build's README (same source, line 85) documents `-ngl` as a number
            // with `auto`/`all` accepted, so the value below is the documented shape.
            cmd.push("-ngl".to_string());
            cmd.push("999".to_string());
            cmd.extend(spec.extra.iter().cloned());
            cmd
        }
        Engine::Basalt => {
            // Basalt v0.11.0's `serve` parser takes the pack through the `--model FILE.basalt`
            // option, with `--alias`, `--max-context` and `--max-running` among the server
            // options (docs/configuration/index.md also shows a positional spelling through the
            // launcher; the server parser itself is unambiguous about `--model`). The generated
            // bundle substitutes the downloaded pack path for the model file.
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
                // "auto" is the vLLM default spelling, not a Basalt value; omit it and let the
                // model's own default apply.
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
            // Best-effort, per the spec's own notes: per-model builds installed via
            // `./setup.sh --model`; the serve invocation below mirrors the documented flags and
            // is UNVERIFIED until a live run confirms the flag surface for the chosen model.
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
