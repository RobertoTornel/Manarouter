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

/// The llama.cpp release the kernel downloads. Pinned: a floating tag would let an upstream change
/// alter what an operator's deployment runs without any local edit.
pub const LLAMA_TAG: &str = "b12948";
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
            extra_args: vec![],
        }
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
