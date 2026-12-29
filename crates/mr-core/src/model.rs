use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dialect::{
    AccountState, AuthKind, Capability, ComboStrategy, Dialect, InputModality, KeyStrategy,
    MidstreamPolicy, ProviderHealth, ReasoningLevel, RouteKind, WindowKind, WinnerFailMode,
    WinnerMetric,
};
use crate::ids::{AccountId, ComboId, Millis, OAuthCredentialId, ProviderId};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(default)]
    pub source: ModelSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<Capability>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<InputModality>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_level: Option<ReasoningLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_wire: Option<BTreeMap<ReasoningLevel, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_price_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_price_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<PricingPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_overrides: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub synced_at: Option<Millis>,
    #[serde(default)]
    pub hidden: bool,
}

impl ModelEntry {
    #[inline]
    pub fn default_level(&self, config_default: ReasoningLevel) -> ReasoningLevel {
        self.default_reasoning_level.unwrap_or(config_default)
    }
}

pub fn highest_level(levels: &[ReasoningLevel]) -> Option<ReasoningLevel> {
    levels.iter().copied().max_by_key(|level| level.rank())
}

pub fn effective_reasoning_levels(
    provider_id: &str,
    dialect: Dialect,
    provider_capabilities: &[Capability],
    model: &ModelEntry,
) -> Vec<ReasoningLevel> {
    let seeded: &[ReasoningLevel] = if model.capabilities.contains(&Capability::Reasoning)
        || provider_capabilities.contains(&Capability::Reasoning)
        || dialect.always_reasons()
    {
        dialect.expressible_reasoning_levels()
    } else {
        &[]
    };
    let candidate: &[ReasoningLevel] = if !model.reasoning_levels.is_empty() {
        &model.reasoning_levels
    } else {
        match crate::catalog::catalog().model_meta(provider_id, &model.id) {
            Some(meta) if !meta.levels.is_empty() => meta.levels,
            _ => seeded,
        }
    };

    let mut levels: Vec<ReasoningLevel> = candidate
        .iter()
        .copied()
        .filter(|level| dialect.supports_reasoning_level(*level))
        .collect();
    levels.sort_unstable_by_key(|level| level.rank());
    levels.dedup();
    levels
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelSource {
    #[default]
    Synced,
    Manual,
    Inferred,
}

impl ModelSource {
    #[inline]
    pub const fn is_overwritable_by_sync(self) -> bool {
        matches!(self, Self::Synced | Self::Inferred)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PricingPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_mtok: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_mtok: Option<f64>,
    #[serde(default)]
    pub source: PricingSource,
}

impl PricingPlan {
    #[inline]
    pub const fn has_any_rate(&self) -> bool {
        self.input_per_mtok.is_some()
            || self.output_per_mtok.is_some()
            || self.cache_read_per_mtok.is_some()
            || self.cache_write_per_mtok.is_some()
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum PricingSource {
    #[default]
    Bundled,
    Synced,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum BillingPlan {
    #[default]
    Free,
    Paid,
}

impl BillingPlan {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Free => "free",
            Self::Paid => "paid",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "free" => Some(Self::Free),
            "paid" | "pro" | "plus" | "team" | "enterprise" | "prepaid" | "pay-as-you-go"
            | "pay_as_you_go" => Some(Self::Paid),
            _ => None,
        }
    }
}
impl<'de> Deserialize<'de> for BillingPlan {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Ok(BillingPlan::parse(&text).unwrap_or(BillingPlan::Free))
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub id: AccountId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oauth_ref: Option<OAuthCredentialId>,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub weight: u32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub max_concurrent: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models_allow: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models_deny: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub billing_plan: Option<BillingPlan>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub model_billing: BTreeMap<String, BillingPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_plan: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "windows")]
    pub quota: Vec<QuotaWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub placeholders: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credit_usd: Option<f64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

fn default_true() -> bool {
    true
}

impl Account {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            id: AccountId::generate(),
            label: Some(label.into()),
            identity: None,
            owner: None,
            secret_ref: None,
            oauth_ref: None,
            priority: 0,
            weight: 0,
            enabled: true,
            max_concurrent: 0,
            models_allow: Vec::new(),
            models_deny: Vec::new(),
            model_plan: None,
            quota: Vec::new(),
            tags: Vec::new(),
            proxy: None,
            placeholders: BTreeMap::new(),
            credit_usd: None,
            billing_plan: None,
            model_billing: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }

    pub fn allows_model(&self, model: &str) -> bool {
        if self.models_deny.iter().any(|m| glob_match(m, model)) {
            return false;
        }
        self.models_allow.is_empty() || self.models_allow.iter().any(|m| glob_match(m, model))
    }

    pub fn allows_model_with_billing(&self, model: &str) -> (bool, Option<BillingPlan>) {
        if !self.allows_model(model) {
            return (false, None);
        }
        (true, Some(self.billing_for_model(model)))
    }

    pub fn billing_for_model(&self, model: &str) -> BillingPlan {
        let exact = self.model_billing.get(model);
        let globbed = self
            .model_billing
            .iter()
            .find(|(pattern, _)| glob_match(pattern, model))
            .map(|(_, plan)| plan);
        exact
            .or(globbed)
            .copied()
            .unwrap_or(self.billing_plan.unwrap_or(BillingPlan::Free))
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        let wanted = tag.trim();
        !wanted.is_empty()
            && self
                .tags
                .iter()
                .any(|own| own.trim().eq_ignore_ascii_case(wanted))
    }

    pub fn configured_state(&self) -> AccountState {
        if self.enabled {
            AccountState::Ready
        } else {
            AccountState::Disabled
        }
    }
}

pub fn account_selector_matches(selector: &str, account: &Account) -> bool {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return false;
    }
    match trimmed.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("tag:") => account.has_tag(&trimmed[4..]),
        _ => account.id.as_str() == trimmed || account.has_tag(trimmed),
    }
}

pub fn glob_match(pattern: &str, value: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => value.starts_with(prefix),
        None => pattern == value,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "default_window_kind")]
    pub kind: WindowKind,
    pub seconds: i64,
    #[serde(default)]
    pub limit_requests: u64,
    #[serde(default)]
    pub limit_tokens: u64,
    #[serde(default)]
    pub limit_input_tokens: u64,
    #[serde(default)]
    pub limit_output_tokens: u64,
    #[serde(
        default,
        skip_serializing_if = "is_zero_u64",
        alias = "limit_cost_cents"
    )]
    pub limit_usd_cents: u64,
    #[serde(default)]
    pub reset_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<crate::account_quota::SpendPool>,
}

fn default_window_kind() -> WindowKind {
    WindowKind::Rolling
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

impl Default for QuotaWindow {
    fn default() -> Self {
        Self {
            name: None,
            kind: WindowKind::Rolling,
            seconds: 3600,
            limit_requests: 0,
            limit_tokens: 0,
            limit_input_tokens: 0,
            limit_output_tokens: 0,
            limit_usd_cents: 0,
            reset_only: false,
            pool: None,
        }
    }
}

impl QuotaWindow {
    pub fn requests_per(seconds: i64, limit: u64) -> Self {
        Self {
            seconds,
            limit_requests: limit,
            ..Self::default()
        }
    }

    pub fn usd_cents_per(seconds: i64, limit_usd_cents: u64) -> Self {
        Self {
            seconds,
            limit_usd_cents,
            ..Self::default()
        }
    }

    #[inline]
    pub const fn is_effective(&self) -> bool {
        self.reset_only
            || self.limit_requests > 0
            || self.limit_tokens > 0
            || self.limit_input_tokens > 0
            || self.limit_output_tokens > 0
            || self.limit_usd_cents > 0
    }

    #[inline]
    pub const fn constrains(&self) -> bool {
        self.limit_requests > 0
            || self.limit_tokens > 0
            || self.limit_input_tokens > 0
            || self.limit_output_tokens > 0
            || self.limit_usd_cents > 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelPlan {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Provider {
    pub id: ProviderId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub dialect: Dialect,
    pub base_url: String,
    #[serde(default)]
    pub auth: AuthKind,
    #[serde(default = "default_capabilities")]
    pub capabilities: Vec<Capability>,
    #[serde(default)]
    pub accounts: Vec<Account>,
    #[serde(default)]
    pub key_strategy: KeyStrategy,
    #[serde(default)]
    pub cooldown_scope: CooldownScope,
    #[serde(default)]
    pub models: Vec<ModelEntry>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub model_plans: Vec<ModelPlan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models_synced_at: Option<Millis>,
    #[serde(default, skip_serializing_if = "Vec::is_empty", alias = "windows")]
    pub quota: Vec<QuotaWindow>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub route_overrides: BTreeMap<String, String>,
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    #[serde(default = "default_ttfb_timeout_ms")]
    pub ttfb_timeout_ms: u64,
    #[serde(default = "default_idle_timeout_ms")]
    pub idle_timeout_ms: u64,
    #[serde(default)]
    pub total_timeout_ms: u64,
    #[serde(default)]
    pub prewarm: bool,
    #[serde(default = "default_http2")]
    pub http2: Http2Preference,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kv_pool_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_context: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_per_second: Option<f64>,
    #[serde(
        default = "default_cold_start_ttfb_timeout_ms",
        skip_serializing_if = "Option::is_none"
    )]
    pub cold_start_ttfb_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[repr(u8)]
pub enum CooldownScope {
    #[default]
    Account = 0,
    Model = 1,
    Provider = 2,
}

impl CooldownScope {
    pub const ALL: [Self; 3] = [Self::Account, Self::Model, Self::Provider];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Account => "account",
            Self::Model => "model",
            Self::Provider => "provider",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "account" => Some(Self::Account),
            "model" => Some(Self::Model),
            "provider" => Some(Self::Provider),
            _ => None,
        }
    }
}

fn default_capabilities() -> Vec<Capability> {
    vec![Capability::Chat, Capability::Models]
}
fn default_connect_timeout_ms() -> u64 {
    10_000
}
fn default_ttfb_timeout_ms() -> u64 {
    90_000
}
fn default_idle_timeout_ms() -> u64 {
    120_000
}

fn default_cold_start_ttfb_timeout_ms() -> Option<u64> {
    None
}
fn default_http2() -> Http2Preference {
    Http2Preference::Auto
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Http2Preference {
    #[default]
    Auto,
    Required,
    Disabled,
}

impl Provider {
    pub fn new(id: impl Into<String>, dialect: Dialect, base_url: impl Into<String>) -> Self {
        let modal_vllm = dialect == Dialect::ModalVllm;
        Self {
            id: ProviderId::from(id.into()),
            label: None,
            dialect,
            base_url: base_url.into(),
            auth: AuthKind::default(),
            capabilities: default_capabilities(),
            accounts: Vec::new(),
            key_strategy: KeyStrategy::default(),
            cooldown_scope: CooldownScope::default(),
            models: Vec::new(),
            model_plans: Vec::new(),
            models_synced_at: None,
            quota: Vec::new(),
            enabled: true,
            headers: BTreeMap::new(),
            route_overrides: BTreeMap::new(),
            connect_timeout_ms: if modal_vllm {
                300_000
            } else {
                default_connect_timeout_ms()
            },
            ttfb_timeout_ms: default_ttfb_timeout_ms(),
            idle_timeout_ms: default_idle_timeout_ms(),
            total_timeout_ms: 0,
            prewarm: false,
            http2: Http2Preference::Auto,
            kv_pool_tokens: None,
            max_context: None,
            max_concurrent: None,
            price_per_second: None,
            cold_start_ttfb_timeout_ms: modal_vllm.then_some(300_000),
            proxy: None,
            note: None,
            extra: BTreeMap::new(),
        }
    }

    pub fn supports(&self, route: RouteKind) -> bool {
        self.capabilities.contains(&Capability::for_route(route))
    }

    pub fn candidate_accounts<'a>(&'a self, model: &str) -> Vec<&'a Account> {
        self.accounts
            .iter()
            .filter(|a| a.enabled && a.allows_model(model))
            .collect()
    }

    pub fn health(&self, state_of: impl Fn(&AccountId) -> AccountState) -> ProviderHealth {
        let total = self.accounts.iter().filter(|a| a.enabled).count();
        let usable = self
            .accounts
            .iter()
            .filter(|a| a.enabled && state_of(&a.id).is_usable())
            .count();
        ProviderHealth::from_counts(total, usable)
    }

    pub fn effective_windows<'a>(&'a self, account: &'a Account) -> &'a [QuotaWindow] {
        if account.quota.is_empty() {
            &self.quota
        } else {
            &account.quota
        }
    }

    pub fn effective_window_count(&self) -> usize {
        let provider_level = self.quota.iter().filter(|w| w.is_effective()).count();
        if self.accounts.iter().any(|a| !a.quota.is_empty()) {
            let per_account: usize = self
                .accounts
                .iter()
                .map(|a| a.quota.iter().filter(|w| w.is_effective()).count())
                .sum();
            per_account + provider_level
        } else {
            provider_level
        }
    }

    pub fn qualified_model(&self, model: &str) -> String {
        format!("{}/{}", self.id, model)
    }

    #[inline]
    pub fn dialect_reasoning_levels(&self) -> &'static [ReasoningLevel] {
        self.dialect.expressible_reasoning_levels()
    }

    #[inline]
    pub fn effective_reasoning_levels(&self, model: &ModelEntry) -> Vec<ReasoningLevel> {
        effective_reasoning_levels(self.id.as_str(), self.dialect, &self.capabilities, model)
    }

    pub fn unsendable_level_reason(&self, level: ReasoningLevel) -> Option<String> {
        if self.dialect.supports_reasoning_level(level) {
            return None;
        }
        let allowed: Vec<&str> = self
            .dialect
            .expressible_reasoning_levels()
            .iter()
            .map(|level| level.as_str())
            .collect();
        Some(format!(
            "the {} dialect cannot send reasoning level {:?}; it can express {}",
            self.dialect.as_str(),
            level.as_str(),
            allowed.join(", "),
        ))
    }

    pub fn reasoning_level_problems(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for model in &self.models {
            for level in &model.reasoning_levels {
                if let Some(reason) = self.unsendable_level_reason(*level) {
                    problems.push(format!(
                        "model {:?} declares reasoning level {:?}, but {reason}",
                        model.id,
                        level.as_str(),
                    ));
                }
            }
            if let Some(default) = model.default_reasoning_level {
                if let Some(reason) = self.unsendable_level_reason(default) {
                    problems.push(format!(
                        "model {:?} defaults to reasoning level {:?}, but {reason}",
                        model.id,
                        default.as_str(),
                    ));
                } else if !model.reasoning_levels.is_empty()
                    && !model.reasoning_levels.contains(&default)
                {
                    let declared: Vec<&str> = model
                        .reasoning_levels
                        .iter()
                        .map(|level| level.as_str())
                        .collect();
                    problems.push(format!(
                        "model {:?} defaults to reasoning level {:?}, but its declared \
                         reasoning_levels do not include it ({})",
                        model.id,
                        default.as_str(),
                        declared.join(", "),
                    ));
                }
            }
            if let Some(wire) = &model.reasoning_wire {
                for level in wire.keys() {
                    if let Some(reason) = self.unsendable_level_reason(*level) {
                        problems.push(format!(
                            "model {:?} overrides the reasoning wire for level {:?}, but {reason}",
                            model.id,
                            level.as_str(),
                        ));
                    }
                }
            }
        }
        problems
    }

    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.id.as_str().is_empty() {
            problems.push("provider id must not be empty".into());
        }
        if self.id.as_str().contains('/') || self.id.as_str().contains(char::is_whitespace) {
            problems.push(format!(
                "provider id {:?} must not contain '/' or whitespace, because it is used as a \
                 model-name prefix",
                self.id.as_str()
            ));
        }
        if !self.base_url.starts_with("http://") && !self.base_url.starts_with("https://") {
            problems.push(format!(
                "base_url {:?} must start with http:// or https://",
                self.base_url
            ));
        }
        if self.enabled {
            if let Some(name) = self.dialect.retirement() {
                problems.push(format!(
                    "provider {:?} is enabled but uses the retired {name} dialect; {name} is no \
                     longer supported by this build. Disable or remove the provider, or move it \
                     to another dialect.",
                    self.id.as_str()
                ));
            }
            if let AuthKind::OAuth { platform } = &self.auth {
                let platform = platform.trim();
                if let Some(name) = Dialect::retirement_by_id(platform) {
                    problems.push(format!(
                        "provider {:?} is enabled but uses the retired {name} OAuth platform \
                         ({platform:?}); {name} is no longer supported by this build. Disable or \
                         remove the provider, or move it to another platform.",
                        self.id.as_str()
                    ));
                }
            }
        }
        if self.accounts.is_empty() {
            problems.push("provider has no accounts, so it can never serve a request".into());
        }
        for a in &self.accounts {
            let has_secret = a.secret_ref.is_some() || a.oauth_ref.is_some();
            if !has_secret && a.enabled && !matches!(self.auth, AuthKind::Bearer) {
                problems.push(format!(
                    "account {:?} has no credential attached, but this provider does not \
                     authenticate with a bearer token; add the account's secret",
                    a.label.as_deref().unwrap_or(a.id.as_str()),
                ));
            }
            for w in &a.quota {
                if w.seconds <= 0 {
                    problems.push(format!(
                        "account {} has a quota window with a non-positive length",
                        a.id
                    ));
                }
            }
            if a.credit_usd
                .is_some_and(|credit| !credit.is_finite() || credit < 0.0)
            {
                problems.push(format!(
                    "account {} declares a credit_usd that is not a finite, non-negative number",
                    a.id
                ));
            }
        }
        let mut plan_ids: std::collections::BTreeMap<&str, usize> =
            std::collections::BTreeMap::new();
        for plan in &self.model_plans {
            if plan.id.trim().is_empty() {
                problems.push("a model plan has an empty id".into());
            }
            match plan_ids.entry(plan.id.as_str()) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert(0);
                }
                std::collections::btree_map::Entry::Occupied(_) => {
                    problems.push(format!("duplicate model plan id {:?}", plan.id));
                }
            }
        }
        for a in &self.accounts {
            if let Some(plan_id) = &a.model_plan {
                if !self.model_plans.iter().any(|plan| &plan.id == plan_id) {
                    problems.push(format!(
                        "account {:?} names model plan {:?}, which this provider does not define",
                        a.label.as_deref().unwrap_or(a.id.as_str()),
                        plan_id,
                    ));
                }
            }
        }
        if self.ttfb_timeout_ms == 0 && self.total_timeout_ms == 0 {
            problems.push(
                "both ttfb_timeout_ms and total_timeout_ms are zero, so a hung upstream would \
                 hold a request forever"
                    .into(),
            );
        }
        if self.dialect == Dialect::ModalVllm {
            if self
                .price_per_second
                .is_some_and(|price| !price.is_finite() || price <= 0.0)
            {
                problems.push("price_per_second must be a finite positive number".into());
            }
            if self
                .cold_start_ttfb_timeout_ms
                .is_some_and(|timeout| timeout == 0)
            {
                problems.push("cold_start_ttfb_timeout_ms must be greater than zero".into());
            }
        }
        for m in &self.models {
            if m.id.is_empty() {
                problems.push("a model entry has an empty id".into());
            }
            if let Some(overrides) = &m.request_overrides {
                if overrides.is_empty() {
                    problems.push(format!(
                        "model {:?} has an empty request_overrides object, which adds nothing \
                         on the wire; remove it or add the fields to merge",
                        m.id
                    ));
                }
                for (key, value) in overrides {
                    if key.trim().is_empty() {
                        problems.push(format!(
                            "model {:?} has a request_overrides key that is empty or whitespace",
                            m.id
                        ));
                    }
                    if value.is_null() {
                        problems.push(format!(
                            "model {:?} sets request_overrides.{key} to null, which merges \
                             nothing; remove the key instead",
                            m.id
                        ));
                    }
                }
            }
        }
        problems.extend(self.reasoning_level_problems());
        problems.extend(self.dialect_capability_mismatches());
        problems.extend(self.oauth_platform_problems());
        problems
    }

    pub fn oauth_platform_problems(&self) -> Vec<String> {
        let AuthKind::OAuth { platform } = &self.auth else {
            return Vec::new();
        };
        if !platform.trim().is_empty() {
            return Vec::new();
        }
        vec![format!(
            "provider {:?} has no OAuth platform, so it has no login to start and can never \
             hold a credential; set auth.platform to one of: {}",
            self.id.as_str(),
            crate::oauth::platforms()
                .iter()
                .map(|p| p.id())
                .collect::<Vec<_>>()
                .join(", ")
        )]
    }

    pub fn dialect_capability_mismatches(&self) -> Vec<String> {
        let mut out = Vec::new();
        let wants = |c: Capability| self.capabilities.contains(&c);
        match self.dialect {
            Dialect::OpenAi | Dialect::MistralVibeApi => {}
            Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli | Dialect::Freecode => {
                for c in Capability::ALL {
                    if wants(c) && !is_text_capability(c) {
                        out.push(format!(
                            "the Anthropic Messages dialect has no {} endpoint",
                            c.as_str()
                        ));
                    }
                }
            }
            Dialect::Codex => {
                for c in Capability::ALL {
                    if wants(c) && !is_text_capability(c) {
                        out.push(format!(
                            "the Codex dialect only serves the Responses API, not {}",
                            c.as_str()
                        ));
                    }
                }
            }
            Dialect::CommandCodeGo => {
                if wants(Capability::Embeddings) {
                    out.push("the Command Code dialect has no embeddings endpoint".to_string());
                }
                push_openai_only_mismatches(&mut out, self);
            }
            Dialect::ModalVllm => {
                for c in [
                    Capability::Responses,
                    Capability::Embeddings,
                    Capability::AudioTranscription,
                    Capability::AudioSpeech,
                    Capability::ImagesGenerations,
                ] {
                    if wants(c) {
                        out.push(format!(
                            "the Modal vLLM dialect only serves OpenAI-compatible chat completions, not {}",
                            c.as_str()
                        ));
                    }
                }
                push_openai_only_mismatches(&mut out, self);
            }
            Dialect::Google
            | Dialect::GoogleAiStudio
            | Dialect::Antigravity
            | Dialect::Copilot
            | Dialect::Cursor => {
                push_openai_only_mismatches(&mut out, self);
            }
            Dialect::Freebuff => {
                if wants(Capability::Embeddings) {
                    out.push("the Freebuff dialect has no embeddings endpoint".to_string());
                }
                if wants(Capability::Models) {
                    out.push(
                        "the Freebuff dialect has no models endpoint: the upstream picker's rows \
                         are hardcoded server-side, so name them by hand"
                            .to_string(),
                    );
                }
                push_openai_only_mismatches(&mut out, self);
            }
        }
        out
    }
}

fn is_text_capability(capability: Capability) -> bool {
    match capability {
        Capability::Chat
        | Capability::Responses
        | Capability::Models
        | Capability::Messages
        | Capability::ToolCalling
        | Capability::Reasoning
        | Capability::Vision => true,
        Capability::Embeddings
        | Capability::AudioTranscription
        | Capability::AudioSpeech
        | Capability::ImagesGenerations
        | Capability::AudioTranslation
        | Capability::ImagesEdits
        | Capability::ImagesVariations
        | Capability::Moderations
        | Capability::Video
        | Capability::Realtime
        | Capability::VectorStores
        | Capability::Containers
        | Capability::FineTuning
        | Capability::Evals
        | Capability::Search
        | Capability::Ocr => false,
    }
}

fn is_openai_only_capability(capability: Capability) -> bool {
    match capability {
        Capability::Ocr
        | Capability::AudioTranslation
        | Capability::ImagesEdits
        | Capability::ImagesVariations
        | Capability::Moderations
        | Capability::Video
        | Capability::Realtime
        | Capability::VectorStores
        | Capability::Containers
        | Capability::FineTuning
        | Capability::Evals
        | Capability::Search => true,
        Capability::Chat
        | Capability::Responses
        | Capability::Embeddings
        | Capability::AudioTranscription
        | Capability::AudioSpeech
        | Capability::ImagesGenerations
        | Capability::Models
        | Capability::Messages
        | Capability::ToolCalling
        | Capability::Reasoning
        | Capability::Vision => false,
    }
}

fn push_openai_only_mismatches(out: &mut Vec<String>, provider: &Provider) {
    for capability in Capability::ALL {
        if provider.capabilities.contains(&capability) && is_openai_only_capability(capability) {
            out.push(format!(
                "the {} dialect has no {} endpoint",
                provider.dialect.as_str(),
                capability.as_str()
            ));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HedgeSpec {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub participants: Vec<u16>,
    #[serde(default = "default_hedge_count")]
    pub count: u8,
    #[serde(default = "default_window_ms")]
    pub window_ms: u16,
    #[serde(default)]
    pub winner_metric: WinnerMetric,
    #[serde(default)]
    pub on_winner_fail: WinnerFailMode,
    #[serde(default = "default_true")]
    pub cancel_losers: bool,
    #[serde(default)]
    pub loser_grace_ms: u16,
}

fn default_hedge_count() -> u8 {
    3
}
fn default_window_ms() -> u16 {
    800
}

impl Default for HedgeSpec {
    fn default() -> Self {
        Self {
            enabled: false,
            participants: Vec::new(),
            count: default_hedge_count(),
            window_ms: default_window_ms(),
            winner_metric: WinnerMetric::default(),
            on_winner_fail: WinnerFailMode::default(),
            cancel_losers: true,
            loser_grace_ms: 0,
        }
    }
}

impl HedgeSpec {
    pub fn implicit_participants(&self, step_count: usize) -> Vec<u16> {
        let n = (self.count as usize).min(step_count);
        (0..n).map(|i| i as u16).collect()
    }

    pub fn resolved_participants(&self, step_count: usize) -> Vec<u16> {
        if self.participants.is_empty() {
            self.implicit_participants(step_count)
        } else {
            self.participants
                .iter()
                .copied()
                .filter(|i| (*i as usize) < step_count)
                .collect()
        }
    }

    pub fn is_effective(&self, step_count: usize) -> bool {
        self.enabled && self.resolved_participants(step_count).len() >= 2
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComboStep {
    #[serde(
        default = "empty_provider_id",
        skip_serializing_if = "provider_is_empty"
    )]
    pub provider: ProviderId,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub combo: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub weight: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<crate::dialect::ReasoningLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl ComboStep {
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: ProviderId::from(provider.into()),
            model: model.into(),
            combo: None,
            accounts: Vec::new(),
            enabled: true,
            weight: 0,
            level: None,
            note: None,
        }
    }

    pub fn from_combo(combo: impl Into<String>) -> Self {
        Self {
            provider: ProviderId::from(String::new()),
            model: String::new(),
            combo: Some(combo.into()),
            accounts: Vec::new(),
            enabled: true,
            weight: 0,
            level: None,
            note: None,
        }
    }

    pub fn is_combo_target(&self) -> bool {
        self.combo.is_some()
    }
}

fn empty_provider_id() -> ProviderId {
    ProviderId::from(String::new())
}

fn provider_is_empty(id: &ProviderId) -> bool {
    id.as_str().is_empty()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Combo {
    pub id: ComboId,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default)]
    pub steps: Vec<ComboStep>,
    #[serde(default)]
    pub strategy: ComboStrategy,
    #[serde(default)]
    pub hedge: HedgeSpec,
    #[serde(default = "default_sticky_success_window_secs")]
    pub sticky_success_window_secs: u32,
    #[serde(default)]
    pub midstream_policy: MidstreamPolicy,
    #[serde(default = "default_combo_max_retries")]
    pub max_retries: u8,
    #[serde(default = "default_retry_delay_ms")]
    pub retry_delay_ms: u64,
    #[serde(default = "default_true")]
    pub affinity: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<u32>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub compression: CompressionSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default)]
    pub sort_order: i32,
}

fn default_combo_max_retries() -> u8 {
    1
}
fn default_sticky_success_window_secs() -> u32 {
    1_800
}
fn default_retry_delay_ms() -> u64 {
    2_000
}

impl Combo {
    pub fn new(name: impl Into<String>, first: ComboStep) -> Self {
        Self {
            id: ComboId::generate(),
            name: name.into(),
            label: None,
            steps: vec![first],
            strategy: ComboStrategy::default(),
            hedge: HedgeSpec::default(),
            sticky_success_window_secs: default_sticky_success_window_secs(),
            midstream_policy: MidstreamPolicy::default(),
            max_retries: default_combo_max_retries(),
            retry_delay_ms: default_retry_delay_ms(),
            affinity: true,
            context_length: None,
            hidden: false,
            enabled: true,
            compression: CompressionSpec::default(),
            system_message: None,
            note: None,
            sort_order: 0,
        }
    }

    pub fn has_routable_step(&self) -> bool {
        self.enabled && self.steps.iter().any(|s| s.enabled)
    }

    pub fn effective_hedge(&self) -> HedgeSpec {
        let mut h = self.hedge.clone();
        if !h.is_effective(self.steps.len()) {
            h.enabled = false;
        }
        h
    }

    pub fn validate(&self, known_providers: &[ProviderId]) -> Vec<String> {
        let mut problems = Vec::new();
        if self.name.trim().is_empty() {
            problems.push(
                "combo name must not be empty, because it is the model id clients call".to_string(),
            );
        }
        if self.name.contains(char::is_whitespace) {
            problems.push(format!(
                "combo name {:?} contains whitespace; most clients will not send it as a model id \
                 without quoting",
                self.name
            ));
        }
        if self.steps.is_empty() {
            problems.push("combo has no steps".to_string());
        }
        if !self.steps.iter().any(|s| s.enabled) {
            problems.push("combo has no enabled steps".to_string());
        }
        for (i, s) in self.steps.iter().enumerate() {
            if let Some(target) = &s.combo {
                if target.trim().is_empty() {
                    problems.push(format!("step {i} has an empty combo target"));
                }
                continue;
            }
            if !known_providers.contains(&s.provider) {
                problems.push(format!(
                    "step {i} references unknown provider {:?}",
                    s.provider.as_str()
                ));
            }
            if s.model.trim().is_empty() {
                problems.push(format!("step {i} has an empty model id"));
            }
        }
        if self.retry_delay_ms > 60_000 {
            problems.push(format!(
                "retry_delay_ms is {}ms, which will look like a hang to most clients",
                self.retry_delay_ms
            ));
        }
        if self.max_retries > 10 {
            problems.push(format!(
                "max_retries is {}, which risks amplifying an upstream outage",
                self.max_retries
            ));
        }
        if let WinnerFailMode::StableFallback { step } = &self.hedge.on_winner_fail {
            if (*step as usize) >= self.steps.len() {
                problems.push(format!(
                    "hedge.on_winner_fail names stable step {step}, but the combo only has {} steps",
                    self.steps.len()
                ));
            } else if !self.steps[*step as usize].enabled {
                problems.push(format!(
                    "hedge.on_winner_fail names stable step {step}, which is disabled"
                ));
            }
        }
        if self.hedge.enabled {
            let participants = self.hedge.resolved_participants(self.steps.len());
            if participants.len() < 2 {
                problems.push(
                    "hedge is enabled but fewer than two participants resolve, so no race would \
                     happen"
                        .to_string(),
                );
            }
            for p in &participants {
                match self.steps.get(*p as usize) {
                    None => problems.push(format!(
                        "hedge participant {p} is out of range (combo has {} steps)",
                        self.steps.len()
                    )),
                    Some(s) if !s.enabled => problems.push(format!(
                        "hedge participant {p} names a disabled step, so it can never win"
                    )),
                    Some(_) => {}
                }
            }
            if self.hedge.window_ms == 0 {
                problems.push(
                    "hedge window_ms is zero, which makes the window an instant and removes the \
                     priority protection it exists to provide"
                        .to_string(),
                );
            }
        }
        problems
    }

    pub fn signature(&self) -> u64 {
        let mut h = crate::ids::Fnv1a64::new();
        h.write_str(&self.name);
        h.write_u8(self.strategy as u8);
        h.write_u8(self.hedge.enabled as u8);
        h.write_u64(u64::from(self.sticky_success_window_secs));
        h.write_u64(u64::from(self.hedge.window_ms));
        h.write_u64(self.hedge.count as u64);
        h.write_u8(self.midstream_policy as u8);
        h.write_u64(u64::from(self.max_retries));
        h.write_u64(self.retry_delay_ms);
        for s in &self.steps {
            h.write_str(s.provider.as_str());
            h.write_str(&s.model);
            h.write_u8(s.enabled as u8);
            h.write_u8(s.level.map_or(0, |l| l.rank().saturating_add(1)));
            h.write_str(s.combo.as_deref().unwrap_or(""));
            h.write_u64(s.accounts.len() as u64);
            for selector in &s.accounts {
                h.write_str(selector);
            }
        }
        h.write_u64(self.hedge.participants.len() as u64);
        for &p in &self.hedge.participants {
            h.write_u64(p as u64);
        }
        h.finish()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompressionSpec {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mode: CompressionMode,
    #[serde(default = "default_min_compress_bytes")]
    pub min_bytes: usize,
    #[serde(default = "default_true")]
    pub never_grow: bool,
    #[serde(default = "default_true")]
    pub never_empty: bool,
}

fn default_min_compress_bytes() -> usize {
    4096
}

impl Default for CompressionSpec {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: CompressionMode::Rtk,
            min_bytes: default_min_compress_bytes(),
            never_grow: true,
            never_empty: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompressionMode {
    #[default]
    Rtk,
    SystemPrompt,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alias {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub generated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClientKey {
    pub id: crate::ids::ClientKeyId,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    pub key_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_routes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_combos: Vec<String>,
    #[serde(default)]
    pub limit_requests: u64,
    #[serde(default, skip_serializing_if = "KeyLimits::is_empty")]
    pub limits: KeyLimits,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeyLimits {
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rps: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rpm: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rpd: u64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub rpw: u64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub per_ip: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_5h: Option<KeyLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly_1w: Option<KeyLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monthly_30d: Option<KeyLimit>,
}

impl KeyLimits {
    #[inline]
    pub const fn has_rate_limits(&self) -> bool {
        self.rps > 0 || self.rpm > 0 || self.rpd > 0 || self.rpw > 0
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        !self.has_rate_limits()
            && !self.per_ip
            && self.session_5h.is_none()
            && self.weekly_1w.is_none()
            && self.monthly_30d.is_none()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct KeyLimit {
    #[serde(default)]
    pub tokens: u64,
    #[serde(default)]
    pub requests: u64,
}

impl KeyLimit {
    #[inline]
    pub const fn is_inert(&self) -> bool {
        self.tokens == 0 && self.requests == 0
    }
}

impl ClientKey {
    pub fn permits(&self, model: &str, route: RouteKind) -> bool {
        let model_ok = self.allow_models.is_empty()
            || self.allow_models.iter().any(|m| glob_match(m, model));
        if !model_ok {
            return false;
        }
        self.allow_routes.is_empty()
            || self
                .allow_routes
                .iter()
                .any(|r| r == "*" || r == route.as_str())
    }
}
