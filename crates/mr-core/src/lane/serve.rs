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
/// b12969 is where `--kv-unified-per-slot` exists, which is what makes "128k per session" a hard
/// per-slot cap rather than a pool average.
pub const LLAMA_TAG: &str = "b12969";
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
    /// NvidiaTeslaT4 is **two** 16 GB cards, so Some(0) is how a job asks for *one* T4 while still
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
        env
    }
}

/// The kernel program for a job, with its parameters bound in front of the fixed body.
///
/// The env prelude is generated from the job's own environment table and uses only
/// os.environ assignments of Rust-debug-escaped string literals, so no value can terminate the
/// literal it sits in. The body is the embedded kernel, unchanged.
pub fn render_serve_script(job: &ServeJob) -> Result<String, String> {
    job.validate()?;
    let mut script = String::from("import os\n");
    for (key, value) in job.kernel_env() {
        script.push_str(&format!("os.environ[{key:?}] = {value:?}\n"));
    }
    script.push_str(SERVE_KERNEL);
    Ok(script)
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
    #[serde(default)]
    pub ctx: u32,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn job() -> ServeJob {
        ServeJob {
            model_repo: "OBLITERATUS/Ornith-1.5-9B-OBLITERATED".into(),
            model_file: "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf".into(),
            draft_repo: Some("protoLabsAI/Ornith-1.5-9B-MTP-GGUF".into()),
            draft_file: Some("mtp-head/mtp-Ornith-1.5-9B-head-Q8_0.gguf".into()),
            spec_type: "draft-mtp".into(),
            spec_draft_n_max: 3,
            ctx: 8192,
            gpu_index: Some(0),
            idle_secs: 300,
            parallel: None,
            kv_type: None,
            extra_args: vec![],
        }
    }

    /// A job that names no card must expose every card.
    ///
    /// Kaggle's T4 shape is *two* 16 GB cards. The kernel defaulted MR_GPUS to "0", so a job that
    /// asked for no particular card - which is how "use all of them" is spelled - was silently
    /// pinned to one, halving the memory. A 14.2 GB model then could not load at ctx 4096, and
    /// llama.cpp reported only "cudaMalloc failed: out of memory", which reads as a model too big
    /// for the machine rather than a limit the kernel itself imposed.
    #[test]
    fn a_job_without_a_gpu_index_leaves_every_card_visible() {
        assert_eq!(
            job().visible_devices().as_deref(),
            Some("0"),
            "an explicit index pins that one card"
        );
        let mut all = job();
        all.gpu_index = None;
        assert_eq!(
            all.visible_devices(),
            None,
            "no index means no MR_GPUS at all, so the kernel does not narrow the device list"
        );
        let env = all.kernel_env();
        assert!(
            !env.iter().any(|(key, _)| key == "MR_GPUS"),
            "MR_GPUS must be absent, not defaulted to one card: {env:?}"
        );
        assert!(
            !SERVE_KERNEL.contains("\"MR_GPUS\", \"0\""),
            "the kernel must not default MR_GPUS to a single card"
        );
    }

    #[test]
    fn renders_the_kernel_with_parameters_bound() {
        let script = render_serve_script(&job()).unwrap();
        assert!(script.contains("MR_MODEL_URL"));
        assert!(script.contains("Ornith-1.5-9B-OBLITERATED-Q8_0.gguf"));
        assert!(script.contains("MR_GPUS"));
        assert!(script.contains(SERVE_KERNEL.trim_start()));
    }

    #[test]
    fn the_idle_limit_is_passed_to_the_kernel() {
        let script = render_serve_script(&job()).unwrap();
        assert!(
            script.contains("os.environ[\"MR_IDLE_SECS\"] = \"300\""),
            "{script}"
        );
    }

    #[test]
    fn an_idle_limit_of_zero_is_renderable_and_means_never() {
        // 0 is the documented way to ask for a session that stays up until Kaggle's own 12 h cap,
        // so it must survive rendering rather than being treated as unset and replaced by 300.
        let mut j = job();
        j.idle_secs = 0;
        let script = render_serve_script(&j).unwrap();
        assert!(
            script.contains("os.environ[\"MR_IDLE_SECS\"] = \"0\""),
            "{script}"
        );
    }

    #[test]
    fn a_job_without_an_idle_field_defaults_to_five_minutes() {
        // The conductor and the panel both send jobs, and neither is obliged to mention the
        // limit; an omitted field must mean "the sane default", never "never shut down".
        let raw = serde_json::json!({
            "model_repo": "OBLITERATUS/Ornith-1.5-9B-OBLITERATED",
            "model_file": "Ornith-1.5-9B-OBLITERATED-Q8_0.gguf",
        });
        let j: ServeJob = serde_json::from_value(raw).unwrap();
        assert_eq!(j.idle_secs, 300);
    }

    #[test]
    fn one_gpu_is_asked_for_by_index_on_a_two_card_shape() {
        assert_eq!(job().visible_devices().as_deref(), Some("0"));
        let all = ServeJob {
            gpu_index: None,
            ..job()
        };
        assert_eq!(all.visible_devices(), None);
    }

    #[test]
    fn the_draft_head_url_is_built_only_when_both_halves_are_present() {
        let url = job().draft_url().unwrap();
        assert!(url.starts_with("https://huggingface.co/protoLabsAI/Ornith-1.5-9B-MTP-GGUF/"));
        assert!(url.ends_with("mtp-Ornith-1.5-9B-head-Q8_0.gguf"));
        let half = ServeJob {
            draft_file: None,
            ..job()
        };
        assert!(half.validate().is_err());
    }

    #[test]
    fn a_model_path_cannot_escape_its_repository() {
        let bad = ServeJob {
            model_file: "../../etc/passwd".into(),
            ..job()
        };
        assert!(bad.validate().is_err());
        let absolute = ServeJob {
            model_file: "/etc/passwd".into(),
            ..job()
        };
        assert!(absolute.validate().is_err());
    }

    #[test]
    fn an_extra_argument_cannot_start_a_second_statement() {
        let bad = ServeJob {
            extra_args: vec!["--temp\nimport os".into()],
            ..job()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn parallel_sends_a_pool_that_is_slots_times_the_per_slot_context() {
        // "128k per session" is the contract: the pool must be parallel * ctx, and the per-slot
        // flag must carry ctx itself. Sending only -c 128k would let four slots average 32k each.
        let mut j = job();
        j.ctx = 131_072;
        j.parallel = Some(4);
        let env = j.kernel_env();
        let get = |k: &str| env.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(get("MR_CTX").as_deref(), Some("131072"));
        assert_eq!(get("MR_PARALLEL").as_deref(), Some("4"));
        assert_eq!(get("MR_CTX_TOTAL").as_deref(), Some("524288"));
    }

    #[test]
    fn an_unset_parallel_leaves_the_slot_count_to_llama_cpp() {
        // None is the default because --fit measures the device; a value here would override
        // that measurement with arithmetic that cannot see the actual card.
        let j = job();
        assert_eq!(j.parallel, None);
        let env = j.kernel_env();
        assert!(!env.iter().any(|(n, _)| n == "MR_PARALLEL"));
        assert!(!env.iter().any(|(n, _)| n == "MR_CTX_TOTAL"));
    }

    #[test]
    fn an_omitted_parallel_parses_as_none_rather_than_zero_slots() {
        let raw = serde_json::json!({
            "model_repo": "a/b",
            "model_file": "m.gguf",
        });
        let j: ServeJob = serde_json::from_value(raw).unwrap();
        assert_eq!(j.parallel, None);
        assert_eq!(j.kv_type, None);
    }

    #[test]
    fn zero_parallel_is_refused_because_it_is_not_a_server() {
        let bad = ServeJob {
            parallel: Some(0),
            ..job()
        };
        assert!(bad.validate().is_err());
    }

    #[test]
    fn an_unknown_kv_type_is_refused_before_the_weights_are_downloaded() {
        // The cost of finding this out from llama.cpp is a whole weights download and a dead
        // session, so the shape is checked here.
        let bad = ServeJob {
            kv_type: Some("q3_k".into()),
            ..job()
        };
        assert!(bad.validate().is_err());
        let pair = ServeJob {
            kv_type: Some("q8_0:q4_0".into()),
            ..job()
        };
        assert!(pair.validate().is_ok());
    }

    #[test]
    fn the_kernel_sizes_the_pool_before_it_shares_it_out() {
        // The rendered program must actually carry the flags, not just the env: a pool that is
        // never passed is the bug where 128k per session silently becomes 128k in total.
        let script = render_serve_script(&job()).unwrap();
        assert!(
            script.contains("--kv-unified-per-slot"),
            "per-slot cap is missing"
        );
        assert!(script.contains("--parallel"), "the slot count is missing");
    }

    #[test]
    fn the_idle_watchdog_counts_prompt_work_not_only_generated_tokens() {
        // A 128k prefill moves no predicted tokens for minutes. A watchdog that only watched
        // generation would shut the session down in the middle of the one request it was rented
        // for, so the prompt counter and the in-flight count must both be read.
        let kernel = SERVE_KERNEL;
        assert!(
            kernel.contains("llamacpp:prompt_tokens_total"),
            "prompt work is not counted"
        );
        assert!(
            kernel.contains("llamacpp:requests_processing"),
            "in-flight work is not counted"
        );
        assert!(
            !kernel.contains("work_done"),
            "the generation-only watchdog is still there"
        );
    }

    #[test]
    fn a_published_endpoint_is_harvested_from_the_last_line() {
        let log = concat!(
            "downloading x\n",
            "ENDPOINT {\"base_url\":\"https://a.example/v1\",\"endpoint\":\"https://a.example\",",
            "\"health\":\"https://a.example/health\",\"model\":\"m.gguf\",",
            "\"spec\":\"draft-mtp\",\"ctx\":8192}\n"
        );
        let got = harvest_endpoint(log).unwrap();
        assert_eq!(got.base_url, "https://a.example/v1");
        assert_eq!(got.ctx, 8192);
        let newer = format!(
            "{log}ENDPOINT {{\"base_url\":\"https://b.example/v1\",\"endpoint\":\"https://b.example\"}}\n"
        );
        assert_eq!(
            harvest_endpoint(&newer).unwrap().base_url,
            "https://b.example/v1"
        );
    }

    #[test]
    fn a_log_without_a_publication_is_not_an_error() {
        assert_eq!(harvest_endpoint("downloading weights\n"), None);
        assert_eq!(harvest_endpoint(""), None);
        assert_eq!(harvest_endpoint("ENDPOINT not-json"), None);
    }
}
