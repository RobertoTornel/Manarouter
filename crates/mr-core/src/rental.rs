use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::error::{Error, Result};
use crate::gpu::arch::ArchFacts;
use crate::gpu::engine::Engine;
use crate::gpu::sizing::SizingResult;

pub const RENTAL_EXTRA_KEY: &str = "rental";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeploymentShape<'a> {
    pub account_id: &'a str,
    pub repo: &'a str,
    pub mode: RentalMode,
    pub gpu: &'a str,
    pub gpu_count: u32,
}

impl<'a> DeploymentShape<'a> {
    pub fn of(deployment: &'a RentalDeployment) -> Self {
        Self {
            account_id: &deployment.account,
            repo: &deployment.repo,
            mode: deployment.mode,
            gpu: &deployment.gpu,
            gpu_count: deployment.gpu_count,
        }
    }

    fn suffix(&self) -> String {
        let mut suffix = format!("-{}", self.mode.as_str());
        let card = slugify(self.gpu);
        if !card.is_empty() {
            suffix.push('-');
            suffix.push_str(&card);
        }
        if self.gpu_count > 1 {
            suffix.push_str(&format!("-x{}", self.gpu_count));
        }
        suffix
    }
}

pub fn modal_app_name(shape: DeploymentShape<'_>) -> String {
    format!("manarouter-{}", app_slug(shape))
}

pub const APP_NAME_PREFIX: &str = "manarouter-";

pub const APP_NAME_MAX: usize = 63;

pub fn app_slug(shape: DeploymentShape<'_>) -> String {
    let name = shape.repo.rsplit('/').next().unwrap_or(shape.repo);
    let head = format!("rental-{}-{}", slugify(shape.account_id), slugify(name));
    let suffix = shape.suffix();
    let room = APP_NAME_MAX.saturating_sub(APP_NAME_PREFIX.len() + suffix.len());
    let mut slug = head;
    if slug.len() > room {
        slug.truncate(room);
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.push_str(&suffix);
    slug
}

pub const MODAL_HOSTNAME_LABEL_MAX: usize = 63;

pub fn modal_base_url(workspace: &str, shape: DeploymentShape<'_>) -> Option<String> {
    let workspace = slugify(workspace);
    let account = slugify(shape.account_id);
    let name = slugify(shape.repo.rsplit('/').next().unwrap_or(shape.repo));
    let card = slugify(shape.gpu);
    if workspace.is_empty() || account.is_empty() || name.is_empty() || card.is_empty() {
        return None;
    }
    let app = modal_app_name(shape).replace('.', "-");
    let label = format!("{workspace}--{app}-serve");
    if label.len() > MODAL_HOSTNAME_LABEL_MAX {
        return None;
    }
    Some(format!("https://{label}.modal.run"))
}

fn slugify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

pub const MULTI_ACCOUNT_RENTAL_URL_TEMPLATE: &str = "https://{workspace}--{app}-serve.modal.run";

pub const RENTAL_URL_PLACEHOLDERS: [&str; 2] = ["workspace", "app"];

pub fn derived_provider_base_url(
    deployment: &RentalDeployment,
    accounts: &[RentalAccount],
) -> Option<String> {
    let selected = deployment.selected_accounts();

    let enabled: Vec<&DeploymentAccountRef> =
        selected.iter().filter(|entry| entry.enabled).collect();

    if enabled.is_empty() {
        return None;
    }

    if enabled.len() > 1 {

        return Some(MULTI_ACCOUNT_RENTAL_URL_TEMPLATE.to_owned());
    }

    let account_id = &enabled[0].id;

    let workspace = accounts
        .iter()
        .find(|account| &account.id == account_id)
        .and_then(|account| account.workspace.as_deref())
        .map(str::trim)
        .filter(|workspace| !workspace.is_empty())?;

    let shape = DeploymentShape {
        account_id,

        repo: &deployment.repo,

        mode: deployment.mode,

        gpu: &deployment.gpu,

        gpu_count: deployment.gpu_count,
    };

    modal_base_url(workspace, shape)
}

pub fn rental_account_placeholders(
    workspace: &str,
    shape: DeploymentShape<'_>,
) -> Option<BTreeMap<String, String>> {
    let workspace = slugify(workspace);
    let app = modal_app_name(shape).replace('.', "-");
    if workspace.is_empty() || app.is_empty() {
        return None;
    }
    let label = format!("{workspace}--{app}-serve");
    if label.len() > MODAL_HOSTNAME_LABEL_MAX {
        return None;
    }
    Some(BTreeMap::from([
        ("workspace".to_owned(), workspace),
        ("app".to_owned(), app),
    ]))
}

pub const RENTAL_ALIAS_PREFIX: &str = "modal-gpu/";

pub const LIVE_GENERATED_ALIAS_PREFIXES: [&str; 3] = [RENTAL_ALIAS_PREFIX, "kaggle/", "modal/"];

pub fn generated_alias_is_live(from: &str) -> bool {
    let lowered = from.trim().to_ascii_lowercase();
    LIVE_GENERATED_ALIAS_PREFIXES
        .iter()
        .any(|prefix| lowered.starts_with(prefix))
}

pub fn serve_alias_name(platform: &str, model: &str) -> Option<String> {
    let platform = platform.trim().to_ascii_lowercase();
    let model = slugify(model);
    if platform.is_empty() || model.is_empty() {
        return None;
    }
    Some(format!("{platform}/{model}"))
}

pub fn rental_call_name(deployment: &RentalDeployment) -> String {
    let (org, model) = match deployment.repo.split_once('/') {
        Some((org, model)) => (org.to_ascii_lowercase(), model.to_string()),
        None => (String::new(), deployment.repo.clone()),
    };
    let mode = match deployment.mode {
        RentalMode::Streaming => "streaming",
        RentalMode::Batch => "batching",
    };
    format!(
        "{RENTAL_ALIAS_PREFIX}{}/{}/{}/{}/{}",
        slugify(&deployment.gpu),
        mode,
        org,
        model,
        deployment.weight_quant.to_ascii_lowercase()
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RentalPlatform {
    Modal,
    Kaggle,
    Colab,
    #[serde(untagged)]
    Custom(String),
}

impl RentalPlatform {
    pub fn as_str(&self) -> String {
        match self {
            Self::Modal => "modal".to_string(),
            Self::Kaggle => "kaggle".to_string(),
            Self::Colab => "colab".to_string(),
            Self::Custom(name) => format!("custom:{name}"),
        }
    }

    pub fn parse(s: &str) -> Self {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        match lower.as_str() {
            "modal" => Self::Modal,
            "kaggle" => Self::Kaggle,
            "colab" => Self::Colab,
            _ => match lower.strip_prefix("custom:") {
                Some(rest) => Self::Custom(rest.to_string()),
                None => Self::Custom(trimmed.to_string()),
            },
        }
    }

    pub const KNOWN: [&'static str; 3] = ["modal", "kaggle", "colab"];
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RentalPlan {
    Free,
    Paid,
    #[default]
    Unknown,
}

impl RentalPlan {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Paid => "paid",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "free" => Some(Self::Free),
            "paid" => Some(Self::Paid),
            "unknown" => Some(Self::Unknown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FreePlan {
    Available,
    Unavailable,
    #[default]
    Unknown,
}

impl FreePlan {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unavailable => "unavailable",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FactSource {
    Documented,
    Observed,
    Unverified,
}

impl FactSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Documented => "documented",
            Self::Observed => "observed",
            Self::Unverified => "unverified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RentalAccount {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default = "default_platform")]
    pub platform: RentalPlatform,
    #[serde(default)]
    pub plan: RentalPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_containers: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_platform() -> RentalPlatform {
    RentalPlatform::Modal
}

pub fn accounts_in_priority_order(accounts: &[RentalAccount]) -> Vec<RentalAccount> {
    let mut ordered: Vec<RentalAccount> = accounts.to_vec();
    ordered.sort_by_key(|account| account.priority.unwrap_or(u32::MAX));
    ordered
}

impl RentalAccount {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: String::new(),
            platform: RentalPlatform::Modal,
            plan: RentalPlan::Unknown,
            workspace: None,
            secret_ref: None,
            api_secret_ref: None,
            hf_secret_ref: None,
            max_concurrent_containers: None,
            priority: None,
            quota_usd: None,
            note: None,
            extra: Map::new(),
        }
    }

    pub fn has_credential(&self) -> bool {
        self.secret_ref
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn effective_plan(&self) -> RentalPlan {
        self.plan
    }

    pub fn plan_is_known(&self) -> bool {
        self.plan != RentalPlan::Unknown
    }

    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.id.trim().is_empty() {
            out.push("rental account id is empty".to_string());
        }
        if !self.has_credential() {
            out.push(format!(
                "rental account {} has no secret_ref: it cannot deploy anything",
                self.id
            ));
        }
        if let Some(n) = self.max_concurrent_containers {
            if n == 0 {
                out.push(format!(
                    "rental account {} allows zero concurrent containers",
                    self.id
                ));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RentalMode {
    #[default]
    #[serde(alias = "interactive")]
    Streaming,
    Batch,
}

impl RentalMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Batch => "batch",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "streaming" | "interactive" => Some(Self::Streaming),
            "batch" => Some(Self::Batch),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BatchFill {
    #[default]
    Full,
    Timeout,
}

impl BatchFill {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Timeout => "timeout",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "full" | "wait" | "wait-until-full" => Some(Self::Full),
            "timeout" | "timed" | "timeout-partial" => Some(Self::Timeout),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchShape {
    pub size: u32,
    #[serde(default)]
    pub fill: BatchFill,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u32>,
}

impl BatchShape {
    pub const fn full(size: u32) -> Self {
        Self {
            size,
            fill: BatchFill::Full,
            timeout_secs: None,
        }
    }

    pub const fn with_timeout(size: u32, timeout_secs: u32) -> Self {
        Self {
            size,
            fill: BatchFill::Timeout,
            timeout_secs: Some(timeout_secs),
        }
    }

    pub fn problems(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.size == 0 {
            out.push((
                "batch.size".to_string(),
                "a batch must hold at least one request".to_string(),
            ));
        }
        match self.fill {
            BatchFill::Full => {
                if self.timeout_secs.is_some() {
                    out.push((
                        "batch.timeout_secs".to_string(),
                        "a batch that waits until it is full has no timeout to record; set \
                         `batch.fill` to `timeout` to ship a short batch"
                            .to_string(),
                    ));
                }
            }
            BatchFill::Timeout => match self.timeout_secs {
                None | Some(0) => out.push((
                    "batch.timeout_secs".to_string(),
                    "a batch that ships early needs a positive `batch.timeout_secs`".to_string(),
                )),
                Some(secs) if secs > 3600 => out.push((
                    "batch.timeout_secs".to_string(),
                    format!(
                        "`batch.timeout_secs` is {secs}; a batch that waits over an hour is \
                             `batch.fill: full`"
                    ),
                )),
                Some(_) => {}
            },
        }
        out
    }
}

pub use crate::gpu::requantize::RequantizePlan;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HuggingFaceToken {
    pub id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn hf_token_vault_id(token_id: &str) -> String {
    format!("hf:{token_id}")
}

impl HuggingFaceToken {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: String::new(),
            secret_ref: None,
            note: None,
            extra: Map::new(),
        }
    }

    pub fn has_secret(&self) -> bool {
        self.secret_ref
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }

    pub fn problems(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.id.trim().is_empty() {
            out.push("HuggingFace token id is empty".to_string());
        }
        if !self.has_secret() {
            out.push(format!(
                "HuggingFace token {} has no secret_ref: it cannot authenticate a fetch",
                self.id
            ));
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RentalDeployment {
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accounts: Option<Vec<DeploymentAccountRef>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hf_secret_name: Option<String>,
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    pub gpu: String,
    #[serde(default = "default_gpu_count")]
    pub gpu_count: u32,
    pub weight_quant: String,
    pub kv_cache_dtype: String,
    #[serde(
        default = "crate::gpu::engine::default_engine",
        skip_serializing_if = "crate::gpu::engine::default_engine_is_vllm"
    )]
    pub engine: Engine,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gpu_utilization: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_model_len: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_num_seqs: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shutdown_cooldown_secs: Option<u32>,
    #[serde(default)]
    pub mode: RentalMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch: Option<BatchShape>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requantize: Option<RequantizePlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<ArchFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sizing: Option<Box<SizingResult>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub startup_flags: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_gpu_count() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeploymentAccountRef {
    pub id: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
}

fn default_true() -> bool {
    true
}

impl DeploymentAccountRef {
    pub fn enabled(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            enabled: true,
            app_name: None,
        }
    }
}

impl RentalDeployment {
    pub fn selected_accounts(&self) -> Vec<DeploymentAccountRef> {
        match &self.accounts {
            Some(list) if !list.is_empty() => list.clone(),
            _ => vec![DeploymentAccountRef::enabled(self.account.clone())],
        }
    }

    pub fn enabled_accounts(&self) -> Vec<String> {
        self.selected_accounts()
            .into_iter()
            .filter(|a| a.enabled)
            .map(|a| a.id)
            .collect()
    }
}

impl RentalDeployment {
    pub fn new(
        account: impl Into<String>,
        repo: impl Into<String>,
        gpu: impl Into<String>,
    ) -> Self {
        Self {
            account: account.into(),
            accounts: None,
            hf_token: None,
            hf_secret_name: None,
            repo: repo.into(),
            revision: None,
            gpu: gpu.into(),
            gpu_count: 1,
            weight_quant: "none".to_string(),
            kv_cache_dtype: "auto".to_string(),
            engine: Engine::Vllm,
            model_file: None,
            gpu_utilization: None,
            command_override: None,
            max_model_len: None,
            max_num_seqs: None,
            shutdown_cooldown_secs: None,
            mode: RentalMode::Streaming,
            batch: None,
            bundle_id: None,
            requantize: None,
            architecture: None,
            sizing: None,
            startup_flags: Vec::new(),
            extra: Map::new(),
        }
    }

    pub fn is_multi_gpu(&self) -> bool {
        self.gpu_count > 1
    }

    pub fn total_vram_bytes(&self) -> Option<u64> {
        let gpu = crate::gpu::catalog::gpu_by_id(&self.gpu)?;
        let count = u64::from(self.gpu_count.max(1));
        gpu.vram_bytes?.checked_mul(count)
    }

    pub fn price_usd_per_hour(&self) -> Option<f64> {
        let gpu = crate::gpu::catalog::gpu_by_id(&self.gpu)?;
        let count = f64::from(self.gpu_count.max(1));
        Some(gpu.price_usd_per_hour * count)
    }

    pub fn problems(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if self.account.trim().is_empty() {
            out.push((
                "account".to_string(),
                "a rental deployment must name the account that pays for it".to_string(),
            ));
        }
        if self.repo.trim().is_empty() {
            out.push((
                "repo".to_string(),
                "a rental deployment must name a HuggingFace repo".to_string(),
            ));
        }
        if crate::gpu::catalog::gpu_by_id(&self.gpu).is_none() {
            out.push((
                "gpu".to_string(),
                format!("unknown GPU id {:?}; see GET /api/gpu/catalog", self.gpu),
            ));
        }
        if self.gpu_count == 0 {
            out.push((
                "gpu_count".to_string(),
                "gpu_count must be at least 1".to_string(),
            ));
        }
        if crate::gpu::catalog::quant_method_by_id(&self.weight_quant).is_none() {
            out.push((
                "weight_quant".to_string(),
                format!(
                    "unknown quantisation {:?}; see the `quants` array in GET /api/gpu/catalog",
                    self.weight_quant
                ),
            ));
        }
        if crate::gpu::catalog::kv_cache_dtype_by_id(&self.kv_cache_dtype).is_none() {
            out.push((
                "kv_cache_dtype".to_string(),
                format!(
                    "unknown KV cache dtype {:?}; see the `kv_dtypes` array in GET /api/gpu/catalog",
                    self.kv_cache_dtype
                ),
            ));
        }
        if matches!(self.engine, Engine::LlamaCpp)
            && self
                .model_file
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
        {
            out.push((
                "model_file".to_string(),
                "llama.cpp serves one model file: a `model_file` (a relative path to a `.gguf` file) \
                 inside the repository is required for this engine"
                    .to_string(),
            ));
        }
        if let Some(util) = self.gpu_utilization {
            if !(0.1..=1.0).contains(&util) {
                out.push((
                    "gpu_utilization".to_string(),
                    "gpu_utilization must be between 0.1 and 1.0 (a fraction of GPU memory); \
                     values below 0.1 are too small to serve anything and values above 1.0 are \
                     not memory a card has"
                        .to_string(),
                ));
            }
        }
        if let Some(override_cmd) = self.command_override.as_deref() {
            if override_cmd.trim().is_empty() {
                out.push((
                    "command_override".to_string(),
                    "command_override is set but empty; omit it to use the generated command"
                        .to_string(),
                ));
            }
        }
        if let Some(len) = self.max_model_len {
            if len == 0 {
                out.push((
                    "max_model_len".to_string(),
                    "max_model_len must be greater than zero".to_string(),
                ));
            }
        }
        if let Some(seqs) = self.max_num_seqs {
            if seqs == 0 {
                out.push((
                    "max_num_seqs".to_string(),
                    "max_num_seqs must be at least 1; omit it to let vLLM choose".to_string(),
                ));
            }
        }
        if let Some(cooldown) = self.shutdown_cooldown_secs {
            let range = crate::gpu::catalog::modal_scaledown_window();
            if cooldown < range.min_seconds || cooldown > range.max_seconds {
                out.push((
                    "shutdown_cooldown_secs".to_string(),
                    format!(
                        "scaledown_window must be between {} and {} seconds; Modal rejects \
                         anything outside that range",
                        range.min_seconds, range.max_seconds
                    ),
                ));
            }
        }
        match (self.mode, self.batch) {
            (RentalMode::Streaming, Some(_)) => out.push((
                "batch".to_string(),
                "a streaming deployment has no batch to fill; drop `batch`, or set `mode: batch`"
                    .to_string(),
            )),
            (RentalMode::Batch, None) => out.push((
                "batch".to_string(),
                "a batch deployment must record `batch.size` and whether it waits for a full \
                 batch (`batch.fill`: `full`) or ships a short one (`timeout`)"
                    .to_string(),
            )),
            (RentalMode::Batch, Some(batch)) => {
                out.extend(batch.problems());
                if let (Some(seqs), true) = (self.max_num_seqs, batch.size > 0) {
                    if batch.size > seqs {
                        out.push((
                            "batch.size".to_string(),
                            format!(
                                "a batch of {} cannot be scheduled by a server limited to \
                                 `max_num_seqs` {seqs}; raise `max_num_seqs` or lower the batch \
                                 size",
                                batch.size
                            ),
                        ));
                    }
                }
            }
            (RentalMode::Streaming, None) => {}
        }
        out
    }

    pub fn hardware_problems(&self) -> Vec<(String, String)> {
        let mut out = Vec::new();
        if let Some(gpu) = crate::gpu::catalog::gpu_by_id(&self.gpu) {
            let method = crate::gpu::catalog::quant_method_by_id(&self.weight_quant);
            let verdict = match method {
                Some(method) => crate::gpu::catalog::resolve_quant_for(gpu, method.id),
                None => None,
            };
            if let Some(verdict) = verdict {
                if !verdict.runnable() {
                    out.push((
                        "weight_quant".to_string(),
                        format!(
                            "{}: {} on {} — {}",
                            verdict.support.as_str(),
                            method
                                .map(|m| m.label)
                                .unwrap_or(self.weight_quant.as_str()),
                            gpu.label,
                            verdict.reason
                        ),
                    ));
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RentalDeploymentView {
    pub provider_id: String,
    pub enabled: bool,
    pub deployment: RentalDeployment,
}

pub fn parse_deployment(
    provider_id: &str,
    extra: &BTreeMap<String, Value>,
) -> Result<Option<RentalDeployment>> {
    let Some(raw) = extra.get(RENTAL_EXTRA_KEY) else {
        return Ok(None);
    };
    if raw.is_null() {
        return Ok(None);
    }
    let parsed: RentalDeployment = serde_json::from_value(raw.clone()).map_err(|e| {
        Error::Config(format!(
            "provider {provider_id} has a malformed `{RENTAL_EXTRA_KEY}` object: {e}"
        ))
    })?;
    Ok(Some(parsed))
}

impl RentalDeployment {
    pub fn to_extra_value(&self) -> Result<Value> {
        serde_json::to_value(self).map_err(|e| {
            Error::Config(format!(
                "could not serialise rental deployment for {}: {e}",
                self.repo
            ))
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RentalSchedule {
    #[default]
    Sequential,
    Batched { max_live: u32 },
}

impl RentalSchedule {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sequential => "sequential",
            Self::Batched { .. } => "batched",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower == "sequential" {
            return Some(Self::Sequential);
        }
        if lower == "batched" {
            return None;
        }
        if let Some(rest) = lower.strip_prefix("batched:") {
            return rest
                .trim()
                .parse::<u32>()
                .ok()
                .map(|n| Self::Batched { max_live: n });
        }
        None
    }

    pub fn batched(max_live: u32) -> Self {
        Self::Batched { max_live }
    }

    pub const fn max_live(self) -> u32 {
        match self {
            Self::Sequential => 1,
            Self::Batched { max_live } => max_live,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RentalWave {
    pub deployments: Vec<usize>,
    pub cards: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaunchPlan {
    pub schedule: RentalSchedule,
    pub waves: Vec<RentalWave>,
    #[serde(default)]
    pub problems: Vec<(String, String)>,
}

pub fn plan_launch(
    schedule: RentalSchedule,
    deployments: &[RentalDeployment],
    accounts: &[RentalAccount],
) -> LaunchPlan {
    let max_live = schedule.max_live();

    if max_live == 0 {
        return LaunchPlan {
            schedule,
            waves: Vec::new(),
            problems: vec![(
                "schedule".to_string(),
                "batch size of 0 is not valid; a schedule with zero live cards can never deploy anything"
                    .to_owned(),
            )],
        };
    }

    let mut problems: Vec<(String, String)> = Vec::new();
    let mut waves: Vec<RentalWave> = Vec::new();
    let mut current_wave: Vec<usize> = Vec::new();
    let mut current_cards: u32 = 0;

    for (i, dep) in deployments.iter().enumerate() {
        let cards = dep.gpu_count;
        if cards > max_live {
            problems.push((
                "gpu_count".to_string(),
                format!(
                    "deployment {} (repo {}) requests {} card(s) but the schedule allows at most {} live card(s) simultaneously",
                    i, dep.repo, cards, max_live
                ),
            ));
            continue;
        }
        if current_cards.saturating_add(cards) > max_live {
            waves.push(RentalWave {
                deployments: std::mem::take(&mut current_wave),
                cards: current_cards,
            });
            current_cards = 0;
        }
        current_wave.push(i);
        current_cards += cards;
    }
    if !current_wave.is_empty() {
        waves.push(RentalWave {
            deployments: current_wave,
            cards: current_cards,
        });
    }

    for wave in &waves {
        let mut account_counts: std::collections::HashMap<&str, usize> =
            std::collections::HashMap::new();
        for &idx in &wave.deployments {
            let acc = &deployments[idx].account;
            *account_counts.entry(acc.as_str()).or_default() += 1;
        }
        for (acc_id, count) in &account_counts {
            if let Some(account) = accounts.iter().find(|a| &a.id == acc_id) {
                if let Some(ceiling) = account.max_concurrent_containers {
                    if *count as u32 > ceiling {
                        problems.push((
                            "account".to_string(),
                            format!(
                                "account {} has {} deployment(s) in this wave but its max_concurrent_containers is {} (reported, not enforced)",
                                acc_id, count, ceiling
                            ),
                        ));
                    }
                }
            }
        }
    }

    LaunchPlan {
        schedule,
        waves,
        problems,
    }
}
