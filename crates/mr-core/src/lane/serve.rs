use serde::{Deserialize, Serialize};

pub const LLAMA_TAG: &str = "b13665";
pub const SERVE_DIR: &str = "/kaggle/working/serve";
pub const SERVE_PORT: u16 = 8000;
pub const ENDPOINT_SENTINEL: &str = "ENDPOINT ";
pub const ARG_SEPARATOR: char = '\u{1f}';

pub const SERVE_KERNEL: &str = include_str!("serve_kernel.py");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeJob {
    pub model_repo: String,
    pub model_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_repo: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_file: Option<String>,
    #[serde(default = "default_spec")]
    pub spec_type: String,
    #[serde(default = "default_ndraft")]
    pub spec_draft_n_max: u8,
    #[serde(default = "default_ctx")]
    pub ctx: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_index: Option<u8>,
    #[serde(default = "default_idle_secs")]
    pub idle_secs: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parallel: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_type: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llama_repo: Option<String>,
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
            let kv_types = crate::gpu::engine::engine_by_id("llamacpp")
                .map(|e| e.kv_dtype_values)
                .unwrap_or(&[]);
            let bad = kv
                .split(':')
                .map(str::trim)
                .find(|part| !kv_types.contains(part));
            if let Some(bad) = bad {
                return Err(format!(
                    "kv_type `{bad}` is not a KV cache type; expected one of {kv_types:?}"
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

    pub fn model_url(&self) -> String {
        format!(
            "https://huggingface.co/{}/resolve/main/{}",
            self.model_repo.trim(),
            self.model_file.trim()
        )
    }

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

    pub fn visible_devices(&self) -> Option<String> {
        self.gpu_index.map(|i| i.to_string())
    }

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

fn python_string(value: &str) -> String {
    serde_json::to_string(value).expect("strings serialize to a Python-compatible literal")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServeEndpoint {
    pub base_url: String,
    pub endpoint: String,
    #[serde(default)]
    pub health: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub spec: String,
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

pub fn harvest_endpoint(log: &str) -> Option<ServeEndpoint> {
    let line = log
        .lines()
        .filter_map(|l| l.split_once(ENDPOINT_SENTINEL).map(|(_, rest)| rest.trim()))
        .rfind(|rest| rest.starts_with('{'))?;
    serde_json::from_str(line).ok()
}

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
    prefixed
        .chars()
        .take(SERVE_TITLE_MAX)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

const SERVE_TITLE_MAX: usize = 50;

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
