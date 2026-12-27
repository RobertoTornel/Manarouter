//! The **serving** contract for a Kaggle kernel: a llama.cpp server an operator can add in one step.
//!
//! ## Why this exists, next to the fine-tune contract
//!
//! This lane's original finding was that a Kaggle session is a training container: it has no
//! inbound socket, so nothing can connect to it. That is still true of the *kernel* - Kaggle opens
//! no port - but it is not true of the *process inside it*. Two facts, both measured against live
//! sessions, make serving real:
//!
//! 1. **The live log stream is readable while the session runs.** The endpoint
//!    GET /api/v1/kernels/logs/stream/{owner}/{slug} answers with text/event-stream from the moment
//!    a worker is allocated, emitting data lines of {stream_name, time, data} terminated by an
//!    END_OF_LOG sentinel; once the session is done it replays the persisted blob with a JSON
//!    content type instead. A process in the kernel can therefore print one line - a tunnel URL -
//!    and the operator can read it seconds later, while the session is still up.
//! 2. **A quick tunnel needs no account and no credentials.** cloudflared tunnel --url mints an
//!    ephemeral https://<random>.trycloudflare.com hostname that forwards to a local port, so the
//!    kernel can publish llama-server without a Kaggle port, webhook or ingress rule.
//!
//! Together those make the lane *outbound-published*: the endpoint is real and callable, and the
//! only thing that has to travel is one printed line. It is still not Inbound::Direct - the hostname
//! is ephemeral, it dies with the session, and no client can arrive before the kernel has published
//! it - so this module renders the job and the harvest while the lane facts keep describing what
//! stops working and when.
//!
//! ## What the renderer guarantees
//!
//! The kernel is a **fixed, embedded program**: the values that vary (model URL, GPU visibility,
//! context, speculative-decoding mode) are read from the environment at the top. Nothing a caller
//! supplies is interpolated into Python source, so a model name cannot smuggle a second command
//! into the kernel. The program never embeds a credential - the notebook is uploaded to Kaggle and
//! is readable there - and the published endpoint is the llama.cpp server's, whose URL is itself
//! the bearer of access.

use serde::{Deserialize, Serialize};

/// The llama.cpp release the kernel downloads: the newest build at the time of writing.
///
/// Pinned deliberately, not floating. "Latest" is the policy, but the pin is the mechanism: a tag
/// that tracked `latest` at download time would let an upstream release change what an operator's
/// deployment runs between two identical jobs, and make a failing session unreproducible. Moving
/// the pin is a commit, so the version a run used is always the version in the tree.
///
/// The Kaggle kernel uses the CUDA 12.8 assets for T4. Modal uses the CUDA 13.5 assets for
/// Blackwell. This release supports `--kv-unified-per-slot` for an explicit per-slot context cap.
pub const LLAMA_TAG: &str = "b13665";
/// Where the downloaded toolchain is unpacked inside the kernel.
pub const SERVE_DIR: &str = "/kaggle/working/serve";
/// The port llama-server binds on loopback. The tunnel forwards to it.
pub const SERVE_PORT: u16 = 8000;
/// The sentinel the kernel prints before the endpoint JSON, so the harvest can find it in a log
/// whose other lines are the downloader's and the server's.
pub const ENDPOINT_SENTINEL: &str = "ENDPOINT ";
/// The separator used to pass a list of extra arguments through one environment variable.
pub const ARG_SEPARATOR: char = '\u{1f}';

/// The kernel program, embedded at compile time.
///
/// It is a file rather than a string literal so it stays a real, lintable, syntax-checkable Python
/// program: a renderer that builds Python by concatenation is a renderer that ships syntax errors.
pub const SERVE_KERNEL: &str = include_str!("serve_kernel.py");

/// One model served from one Kaggle session through llama.cpp.
///
/// The fields describe *what to run*, not *how to reach Kaggle*: the account, username and token
/// stay on the conductor side, so a job can be logged or rendered without carrying a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeJob {
    /// The Hugging Face repository holding the weights, org/model.
    pub model_repo: String,
    /// The GGUF file inside that repository.
    pub model_file: String,
    /// The Hugging Face repository holding a standalone draft head, when MTP is wanted and the
    /// trunk does not carry its own nextn weights.
    ///
    /// This is not optional decoration: the stock OBLITERATUS GGUFs ship mtp_num_hidden_layers in
    /// their config but **none** of the mtp.* tensors, so --spec-type draft-mtp against the trunk
    /// alone initialises nothing. Attaching the head is what makes the speedup real.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_repo: Option<String>,
    /// The draft head's file inside the draft repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_file: Option<String>,
    /// Speculative-decoding type passed to --spec-type; "none" disables it.
    #[serde(default = "default_spec")]
    pub spec_type: String,
    /// --spec-draft-n-max: how many tokens the draft proposes per step.
    #[serde(default = "default_ndraft")]
    pub spec_draft_n_max: u8,
    /// --ctx-size.
    #[serde(default = "default_ctx")]
    pub ctx: u32,
    /// Which of the machine's GPUs to expose, or None for all of them.
    ///
    /// NvidiaTeslaT4 is **two** 16 GB cards, so Some(0) is how a job uses one visible T4 while still
    /// being scheduled on the shape Kaggle actually offers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_index: Option<u8>,
    /// Shut the session down after this many seconds with no request; 0 keeps it up.
    ///
    /// Kaggle bills wall-clock time, so a server nobody is calling costs the same as a busy one.
    /// The default is five minutes because that is long enough to survive a pause between clients
    /// and short enough that a forgotten session stops charging by lunchtime.
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u32,
    /// How many request slots the server exposes, or None to let llama.cpp decide.
    ///
    /// None is the right default and the safe one: llama.cpp's `--fit` measures the actual device
    /// and picks a slot count that fits, which no arithmetic here can beat, because the real
    /// budget depends on the quantisation's non-KV overhead and on what the driver has already
    /// reserved. Set this only when a specific number is wanted.
    ///
    /// # The arithmetic, when it is set
    ///
    /// `ctx` is the context for **one slot**, not for the server. That is the honest reading:
    /// "128k" describes what a single conversation may use, and the server's own `-c` is then
    /// `parallel * ctx` so every slot really gets that much.
    ///
    /// The `--kv-unified-per-slot` flag is what makes this a guarantee rather than an average.
    /// Without it, `-c` is **divided** across the slots: measured on b12969, `-c 32768 -np 4`
    /// with no per-slot flag reports `n_ctx_slot = 8192`, and the same command with
    /// `--kv-unified-per-slot 8192` reports `n_ctx_slot = 8192` against a 32768 pool. Passing
    /// both means the pool is sized for the slots and each slot's ceiling is stated, instead of
    /// being inferred from a division.
    ///
    /// At 128k per slot this model costs about 2.1 GiB of KV per slot in f16 and 1.04 GiB in q8_0
    /// (24 layers x 8 KV heads x 128 dims, of which 20 layers are sliding-window and cost almost
    /// nothing at that size). On two 16 GB T4s the quantised weight file decides the rest: the
    /// IQ2_S build leaves room for several parallel slots, the IQ3_S build far fewer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u16>,
    /// The KV cache type for the slots, or None for llama.cpp's default (f16).
    ///
    /// This is the difference between four 128k slots and eight on the same cards, and it is
    /// nearly free in quality at q8_0, which is why it is a first-class field rather than an
    /// `extra_args` trick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_type: Option<String>,
    /// Extra llama-server arguments, appended verbatim after the generated ones.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Build llama.cpp from this GitHub repository instead of downloading the pinned release.
    ///
    /// A model whose architecture is not in an upstream release yet (Dory 2.0, for example) can
    /// only run on a fork until its support merges. Both `llama_repo` and `llama_ref` are needed
    /// together: the repository is cloned and the ref checked out inside the kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_repo: Option<String>,
    /// The branch, tag or commit to check out in `llama_repo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_ref: Option<String>,
}

fn default_spec() -> String {
    "draft-mtp".to_owned()
}
fn default_ndraft() -> u8 {
    3
}
fn default_ctx() -> u32 {
    8192
}
fn default_idle_secs() -> u32 {
    300
}

impl ServeJob {
    /// The first thing wrong with this job, or Ok.
    ///
    /// Only shape is checked: whether the repository exists, fits the card, or runs at all is
    /// Kaggle's and llama.cpp's answer to give. What is checked here is what would make the render
    /// meaningless or unsafe - a missing model, a path that escapes its repository, or an argument
    /// carrying a newline that would start a second kernel statement.
    pub fn validate(&self) -> Result<(), String> {
        if self.model_repo.trim().is_empty() {
            return Err("a serve job needs a model_repo".into());
        }
        if self.model_file.trim().is_empty() {
            return Err("a serve job needs a model_file".into());
        }
        for (label, value) in [
            ("model_repo", &self.model_repo),
            ("model_file", &self.model_file),
        ] {
            let v = value.trim();
            if v.contains("..") || v.starts_with('/') {
                return Err(format!("{label} must be a relative repository path"));
            }
            if v.split('/').any(str::is_empty) {
                return Err(format!("{label} has an empty path segment"));
            }
        }
        match (&self.draft_repo, &self.draft_file) {
            (Some(_), None) | (None, Some(_)) => {
                return Err("a draft head needs both draft_repo and draft_file".into())
            }
            _ => {}
        }
        if self.ctx < 512 {
            return Err("a ctx below 512 is not a usable context".into());
        }
        if self.spec_draft_n_max == 0 || self.spec_draft_n_max > 16 {
            return Err("spec_draft_n_max must be between 1 and 16".into());
        }
        if self.parallel == Some(0) {
            return Err("parallel must be at least 1 when it is given".into());
        }
        if let Some(kv) = self.kv_type.as_deref() {
            // K and V may be given separately as K:V; every element must be a type llama.cpp
            // knows, because an unknown one is a server that refuses to start after the whole
            // weights download has already been paid for.
            const KV_TYPES: [&str; 9] = [
                "f32", "f16", "bf16", "q8_0", "q5_1", "q5_0", "q4_1", "q4_0", "iq4_nl",
            ];
            let bad = kv
                .split(':')
                .map(str::trim)
                .find(|part| !KV_TYPES.contains(part));
            if let Some(bad) = bad {
                return Err(format!(
                    "kv_type `{bad}` is not a KV cache type; expected one of {KV_TYPES:?}"
                ));
            }
        }
        for arg in &self.extra_args {
            if arg.contains('\n') || arg.contains('\0') {
                return Err("an extra argument may not contain a newline or NUL".into());
            }
        }
        match (&self.llama_repo, &self.llama_ref) {
            (Some(_), None) | (None, Some(_)) => {
                return Err("a source build needs both llama_repo and llama_ref".into())
            }
            (Some(repo), Some(reference)) => {
                let repo = repo.trim();
                let reference = reference.trim();
                if repo.is_empty() || reference.is_empty() {
                    return Err("llama_repo and llama_ref must not be empty".into());
                }
                let repo_ok = repo.split('/').count() == 2
                    && repo.split('/').all(|part| {
                        !part.is_empty()
                            && !part.starts_with('.')
                            && !part.starts_with('-')
                            && part
                                .chars()
                                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
                    });
                if !repo_ok {
                    return Err(format!(
                        "llama_repo `{repo}` is not a GitHub owner/name repository"
                    ));
                }
                if !reference
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
                {
                    return Err(format!(
                        "llama_ref `{reference}` must be a branch, tag or commit with only letters, digits, '.', '_', '-' or '/'"
                    ));
                }
            }
            (None, None) => {}
        }
        Ok(())
    }

    /// The public URL of the weights this job serves.
    pub fn model_url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/main/{}",
            self.model_repo.trim(),
            self.model_file.trim()
        )
    }

    /// The public URL of the draft head, when one is configured.
    pub fn draft_url(&self) -> Option<String> {
        self.draft_repo
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
            .zip(
                self.draft_file
                    .as_deref()
                    .map(str::trim)
                    .filter(|f| !f.is_empty()),
            )
            .map(|(repo, file)| format!("https://huggingface.co/{repo}/resolve/main/{file}"))
    }

    /// The CUDA_VISIBLE_DEVICES value the kernel should set, or None to leave it alone.
    pub fn visible_devices(&self) -> Option<String> {
        self.gpu_index.map(|i| i.to_string())
    }

    /// The environment the kernel reads its parameters from.
    ///
    /// This is the whole interface between the renderer and the program: the kernel is fixed text,
    /// so every varying value travels here rather than being pasted into source.
    pub fn kernel_env(&self) -> Vec<(String, String)> {
        let mut env = vec![
            ("MR_MODEL_URL".to_owned(), self.model_url()),
            ("MR_CTX".to_owned(), self.ctx.to_string()),
            ("MR_IDLE_SECS".to_owned(), self.idle_secs.to_string()),
            ("MR_SPEC".to_owned(), self.spec_type.clone()),
            ("MR_NDRAFT".to_owned(), self.spec_draft_n_max.to_string()),
            ("MR_LLAMA_TAG".to_owned(), LLAMA_TAG.to_owned()),
            ("MR_SERVE_DIR".to_owned(), SERVE_DIR.to_owned()),
            ("MR_PORT".to_owned(), SERVE_PORT.to_string()),
        ];
        if let Some(parallel) = self.parallel {
            env.push(("MR_PARALLEL".to_owned(), parallel.to_string()));
            // The server-wide pool is the slots times the per-slot limit. Sending it explicitly
            // is what makes ctx a per-session ceiling rather than a pool the slots average out:
            // --kv-unified-per-slot enforces the per-slot number, and -c sizes the pool so no
            // slot is quietly short-changed.
            env.push((
                "MR_CTX_TOTAL".to_owned(),
                (u64::from(parallel) * u64::from(self.ctx)).to_string(),
            ));
        }
        if let Some(kv) = self.kv_type.as_deref() {
            env.push(("MR_KV_TYPE".to_owned(), kv.to_owned()));
        }
        if let Some(url) = self.draft_url() {
            env.push(("MR_DRAFT_URL".to_owned(), url));
        }
        if let Some(visible) = self.visible_devices() {
            env.push(("MR_GPUS".to_owned(), visible));
        }
        if !self.extra_args.is_empty() {
            env.push((
                "MR_EXTRA_ARGS".to_owned(),
                self.extra_args.join(&ARG_SEPARATOR.to_string()),
            ));
        }
        if let (Some(repo), Some(reference)) =
            (self.llama_repo.as_deref(), self.llama_ref.as_deref())
        {
            env.push(("MR_LLAMA_REPO".to_owned(), repo.trim().to_owned()));
            env.push(("MR_LLAMA_REF".to_owned(), reference.trim().to_owned()));
        }
        env
    }
}

/// The kernel program for a job, with its parameters bound in front of the fixed body.
///
/// The env prelude is generated from the job's own environment table and uses only
/// os.environ assignments of JSON-escaped string literals, so no value can terminate the
/// literal it sits in. The body is the embedded kernel, unchanged.
pub fn render_serve_script(job: &ServeJob) -> Result<String, String> {
    job.validate()?;
    let mut script = String::from("import os\n");
    for (key, value) in job.kernel_env() {
        script.push_str(&format!(
            "os.environ[{}] = {}\n",
            python_string(&key),
            python_string(&value)
        ));
    }
    script.push_str(SERVE_KERNEL);
    Ok(script)
}

/// A string as a Python literal. JSON string syntax is valid Python; Rust's `{:?}` is not (it
/// writes `\u{..}` for non-printable characters, which Python rejects as a syntax error).
fn python_string(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize to a Python-compatible literal")
}

/// The endpoint a running kernel published, as the log harvest reads it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeEndpoint {
    /// The OpenAI-compatible base URL, ending in /v1.
    pub base_url: String,
    /// The bare tunnel origin.
    pub endpoint: String,
    /// The llama.cpp health URL.
    #[serde(default)]
    pub health: String,
    /// The weight file the server was started with.
    #[serde(default)]
    pub model: String,
    /// The speculative-decoding type that was active.
    #[serde(default)]
    pub spec: String,
    /// The context size the server was started with.
    ///
    /// Older kernels printed it as a string (`"8192"`, straight from the environment), and a strict
    /// `u32` made the whole endpoint line unreadable, so the session ran and billed while the
    /// router never learned its address. A number and a numeric string are both accepted.
    #[serde(default, deserialize_with = "lenient_u32")]
    pub ctx: u32,
}

fn lenient_u32<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<u32, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Count {
        Number(u32),
        Text(String),
    }
    match Option::<Count>::deserialize(deserializer)? {
        None => Ok(0),
        Some(Count::Number(n)) => Ok(n),
        Some(Count::Text(text)) => text.trim().parse().map_err(serde::de::Error::custom),
    }
}

/// Read the published endpoint out of a kernel's log text.
///
/// The kernel prints exactly one ENDPOINT {json} line once the tunnel is up, so the last such line
/// wins: a resumed session or a retried tunnel can print more than one, and the newest is the one
/// that is still alive. None means the kernel has not published yet - queued, still downloading, or
/// failed before the tunnel - and is deliberately not an error, because that is the normal state
/// for the first several minutes of a run.
pub fn harvest_endpoint(log: &str) -> Option<ServeEndpoint> {
    let line = log
        .lines()
        .filter_map(|l| l.split_once(ENDPOINT_SENTINEL).map(|(_, rest)| rest.trim()))
        .rfind(|rest| rest.starts_with('{'))?;
    serde_json::from_str(line).ok()
}

/// The kernel slug for a serve job: the GGUF stem, lower-cased, `serve-` prefixed.
pub fn serve_kernel_slug(model_file: &str) -> String {
    let stem = model_file
        .rsplit('/')
        .next()
        .unwrap_or(model_file)
        .trim_end_matches(".gguf");
    let mut slug: String = stem
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let prefixed = format!("serve-{}", if slug.is_empty() { "model" } else { slug });
    // Kaggle uses the slug as the kernel title and refuses titles over 50 characters
    // (`The title cannot exceed 50 characters.`), even though the slug itself allows 63.
    // Cap at the title limit so a long GGUF filename never makes submission fail.
    prefixed
        .chars()
        .take(SERVE_TITLE_MAX)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// Kaggle's notebook title limit, applied to the derived serve slug as well.
const SERVE_TITLE_MAX: usize = 50;

/// Build the `save_notebook` MCP request payload for a Kaggle serve job.
///
/// Always sends Kaggle's SCREAMING_SNAKE machine shape (`NVIDIA_TESLA_T4`) so the scheduler
/// allocates the GPU, and sets `enable_internet: true` so the kernel can download weights and open
/// its tunnel.
pub fn serve_notebook_request(
    job: &ServeJob,
    slug: &str,
    script: &str,
    deadline_secs: u64,
) -> Result<serde_json::Value, String> {
    if !slug.contains('/') || slug.split('/').any(str::is_empty) {
        return Err(format!("{slug} is not a full Kaggle notebook slug"));
    }
    let title = slug
        .rsplit('/')
        .next()
        .unwrap_or(&job.model_file)
        .to_owned();
    let gym = super::kaggle::FineTuneJob {
        model: title,
        dataset_sources: Vec::new(),
        script: script.to_owned(),
        language: "python".to_owned(),
        enable_internet: true,
        accelerator: Some("NVIDIA_TESLA_T4".to_owned()),
    };
    super::kaggle::save_notebook_request_with_timeout(&gym, slug, deadline_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harvest_accepts_a_string_ctx() {
        let log = r#"[serve] ENDPOINT {"base_url":"https://x.trycloudflare.com/v1","endpoint":"https://x.trycloudflare.com","ctx":"8192"}"#;
        assert_eq!(harvest_endpoint(log).expect("endpoint").ctx, 8192);
        let log = r#"ENDPOINT {"base_url":"b","endpoint":"e","ctx":4096}"#;
        assert_eq!(harvest_endpoint(log).expect("endpoint").ctx, 4096);
    }

    #[test]
    fn python_literals_are_valid_python_for_odd_characters() {
        assert_eq!(python_string("a\u{1}\"\n"), "\"a\\u0001\\\"\\n\"");
    }

    fn base_job() -> ServeJob {
        ServeJob {
            model_repo: "owner/repo".to_owned(),
            model_file: "model.gguf".to_owned(),
            draft_repo: None,
            draft_file: None,
            spec_type: "none".to_owned(),
            spec_draft_n_max: 3,
            ctx: 16384,
            gpu_index: None,
            idle_secs: 300,
            parallel: None,
            kv_type: None,
            extra_args: Vec::new(),
            llama_repo: None,
            llama_ref: None,
        }
    }

    #[test]
    fn source_build_requires_repo_and_ref_together() {
        let mut job = base_job();
        job.llama_repo = Some("shan18/llama.cpp".to_owned());
        assert!(job
            .validate()
            .unwrap_err()
            .contains("llama_repo and llama_ref"));

        let mut job = base_job();
        job.llama_ref = Some("nemotron-academia".to_owned());
        assert!(job
            .validate()
            .unwrap_err()
            .contains("llama_repo and llama_ref"));

        let mut job = base_job();
        job.llama_repo = Some("shan18/llama.cpp".to_owned());
        job.llama_ref = Some("nemotron-academia".to_owned());
        assert!(job.validate().is_ok());
        let env: std::collections::BTreeMap<_, _> = job.kernel_env().into_iter().collect();
        assert_eq!(env["MR_LLAMA_REPO"], "shan18/llama.cpp");
        assert_eq!(env["MR_LLAMA_REF"], "nemotron-academia");
    }

    #[test]
    fn source_build_rejects_unsafe_repo_and_ref() {
        let mut job = base_job();
        job.llama_repo = Some("shan18/llama.cpp/extra".to_owned());
        job.llama_ref = Some("main".to_owned());
        assert!(job.validate().is_err());

        let mut job = base_job();
        job.llama_repo = Some("shan18/llama.cpp".to_owned());
        job.llama_ref = Some("main;rm -rf /".to_owned());
        assert!(job.validate().is_err());
    }

    #[test]
    fn slug_fits_kaggle_title_limit() {
        let slug = serve_kernel_slug("NVIDIA-Nemotron-Labs-Dory2.0-4B-abliterated-Q4_K_M.gguf");
        assert!(slug.len() <= 50, "{slug} is {} chars", slug.len());
        assert_eq!(slug, "serve-nvidia-nemotron-labs-dory2-0-4b-abliterated");
    }

    #[test]
    fn source_build_renders_env_into_the_kernel_prelude() {
        let mut job = base_job();
        job.llama_repo = Some("shan18/llama.cpp".to_owned());
        job.llama_ref = Some("nemotron-academia".to_owned());
        let script = render_serve_script(&job).unwrap();
        assert!(script.contains("os.environ[\"MR_LLAMA_REPO\"] = \"shan18/llama.cpp\""));
        assert!(script.contains("os.environ[\"MR_LLAMA_REF\"] = \"nemotron-academia\""));
        assert!(script.contains("LLAMA_REPO = os.environ.get(\"MR_LLAMA_REPO\""));
    }
}
