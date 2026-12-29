use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::config::{Config, ProxyConfig, ProxyStrategy};
use crate::dialect::{
    AuthKind, Capability, ComboStrategy, Dialect, InputModality, KeyStrategy, MidstreamPolicy,
    ReasoningLevel, WinnerFailMode, WinnerMetric,
};
use crate::error::{Error, Result};
use crate::ids::{AccountId, ClientKeyId, ComboId, Millis, ProviderId};
use crate::model::{
    Account, ClientKey, ComboStep, CompressionMode, CompressionSpec, CooldownScope,
    Http2Preference, KeyLimits, ModelEntry, PricingPlan, Provider,
};
use crate::secret::account_secret_id;
use crate::{SNAPSHOT_MAGIC, SNAPSHOT_VERSION};

const HEADER_LEN: usize = 32;

const MAX_ALIAS_HOPS: usize = 8;

const RANK_ALIAS: u8 = 0;
const RANK_COMBO_ID: u8 = 1;
const RANK_COMBO_NAME: u8 = 2;
const RANK_QUALIFIED: u8 = 3;

const RANK_QUALIFIED_LEVEL: u8 = 5;
const RANK_MAX: u8 = RANK_QUALIFIED_LEVEL;

fn level_suffix(name: &str) -> Option<ReasoningLevel> {
    let (_, suffix) = name.rsplit_once('-')?;
    ReasoningLevel::ALL
        .iter()
        .copied()
        .find(|level| level.as_str().eq_ignore_ascii_case(suffix))
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoutingSnapshot {
    digest: u64,
    built_at: Millis,
    routing_defaults: crate::config::RoutingDefaults,
    providers: Vec<ProviderPlan>,
    combos: Vec<ComboPlan>,
    aliases: Vec<AliasPlan>,
    keys: Vec<KeyPlan>,
    proxies: Vec<ProxyPlan>,
    proxy_strategy: ProxyStrategy,
    index: HashMap<u64, u32>,
    index_entries: Vec<IndexEntry>,
}

impl Default for RoutingSnapshot {
    fn default() -> Self {
        Self {
            digest: 0,
            built_at: Millis::from_millis(0),
            routing_defaults: crate::config::RoutingDefaults::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            aliases: Vec::new(),
            keys: Vec::new(),
            proxies: Vec::new(),
            proxy_strategy: ProxyStrategy::default(),
            index: HashMap::new(),
            index_entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexEntry {
    key: String,
    rank: u8,
    target: IndexTarget,
    next: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
enum IndexTarget {
    Alias { alias: u32 },
    Combo { combo: u32, level: Option<u8> },
    Step {
        provider: u32,
        step: u32,
        level: u8,
        requested: u8,
    },
}

static UNKNOWN_MODEL: std::sync::LazyLock<ModelEntry> = std::sync::LazyLock::new(|| ModelEntry {
    id: String::new(),
    source: crate::model::ModelSource::Manual,
    label: None,
    context_length: None,
    max_output_tokens: None,
    capabilities: Vec::new(),
    input_modalities: Vec::new(),
    reasoning_levels: Vec::new(),
    default_reasoning_level: None,
    reasoning_wire: None,
    input_price_per_mtok: None,
    output_price_per_mtok: None,
    pricing: None,
    pricing_model: None,
    request_overrides: None,
    synced_at: None,
    hidden: false,
});

fn highest_rank(mask: u32) -> u8 {
    ReasoningLevel::ALL
        .into_iter()
        .rev()
        .find(|level| mask & (1u32 << level.rank()) != 0)
        .map(|level| level.rank())
        .unwrap_or(ReasoningLevel::None.rank())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasPlan {
    pub from: String,
    pub to: String,
    pub generated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComboPlan {
    pub id: ComboId,
    pub name: String,
    pub strategy: ComboStrategy,
    pub steps: Vec<StepPlan>,
    pub hedge: HedgePlan,
    pub sticky_success_window_secs: u32,
    pub midstream_policy: MidstreamPolicy,
    pub max_retries: u8,
    pub retry_delay_ms: u64,
    pub affinity: bool,
    pub compression: CompressionSpec,
    pub system_message: Option<String>,
    pub signature: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepPlan {
    pub provider_index: u32,
    pub provider_id: ProviderId,
    pub model: String,
    pub dialect: Dialect,
    pub auth: AuthKind,
    pub base_url: String,
    pub connect_timeout_ms: u64,
    pub ttfb_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub total_timeout_ms: u64,
    pub level: u8,
    pub levels: u32,
    pub default_level: u8,
    pub reasoning_json: [Option<String>; 8],
    pub input_modalities: u32,
    pub pricing: Option<PricingPlan>,
    pub context_length: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub accounts: Option<Vec<AccountId>>,
    pub request_overrides: Option<String>,
}

impl StepPlan {
    #[inline]
    pub fn supports_level(&self, level: ReasoningLevel) -> bool {
        self.levels & (1u32 << level.rank()) != 0
    }

    pub fn levels(&self) -> Vec<ReasoningLevel> {
        ReasoningLevel::ALL
            .into_iter()
            .filter(|level| self.supports_level(*level))
            .collect()
    }

    #[inline]
    pub fn accepts_modality(&self, modality: crate::dialect::InputModality) -> bool {
        self.input_modalities & (1u32 << modality.as_u8()) != 0
    }

    pub fn reasoning_fragment_for(&self, level: ReasoningLevel) -> Option<&str> {
        self.reasoning_json[level.rank() as usize].as_deref()
    }

    pub fn reasoning_fragment(&self) -> Option<&str> {
        ReasoningLevel::from_u8(self.level).and_then(|level| self.reasoning_fragment_for(level))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderPlan {
    pub id: ProviderId,
    pub label: Option<String>,
    pub dialect: Dialect,
    pub base_url: String,
    pub auth: AuthKind,
    pub key_strategy: KeyStrategy,
    pub cooldown_scope: CooldownScope,
    pub accounts: Vec<AccountPlan>,
    pub proxy: Option<String>,
    pub capabilities: Vec<Capability>,
    pub connect_timeout_ms: u64,
    pub ttfb_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub total_timeout_ms: u64,
    pub headers: BTreeMap<String, String>,
    pub route_overrides: BTreeMap<String, String>,
    pub http2: Http2Preference,
    pub prewarm: bool,
    pub kv_pool_tokens: Option<u64>,
    pub max_context: Option<u64>,
    pub max_concurrent: Option<u32>,
    pub price_per_second: Option<f64>,
    pub monthly_cap_usd: Option<f64>,
    pub cold_start_ttfb_timeout_ms: Option<u64>,
    pub rental: bool,
    pub rental_platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve: Option<serde_json::Value>,
    pub steps: Vec<StepPlan>,
    pub hidden_models: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountPlan {
    pub id: AccountId,
    pub label: Option<String>,
    pub secret_ref: Option<String>,
    pub oauth_ref: Option<String>,
    pub priority: i32,
    pub weight: u32,
    pub max_concurrent: u32,
    pub models_allow: Vec<String>,
    pub models_deny: Vec<String>,
    pub plan_models: Option<Vec<String>>,
    pub proxy: Option<String>,
    pub placeholders: std::collections::BTreeMap<String, String>,
    pub credit_cents: Option<u64>,
    pub quota: Vec<crate::model::QuotaWindow>,
    pub billing_plan: Option<crate::model::BillingPlan>,
    pub model_billing: std::collections::BTreeMap<String, crate::model::BillingPlan>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyPlan {
    pub id: ClientKeyId,
    pub label: String,
    pub key_hash: String,
    pub prefix: Option<String>,
    pub allow_models: Vec<String>,
    pub allow_routes: Vec<String>,
    pub limit_requests: u64,
    pub limits: KeyLimits,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyPlan {
    pub id: String,
    pub label: Option<String>,
    pub url: String,
    pub username: Option<String>,
    pub secret_ref: Option<String>,
    pub priority: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HedgePlan {
    pub enabled: bool,
    pub participants: Vec<u16>,
    pub window_ms: u16,
    pub winner_metric: WinnerMetric,
    pub on_winner_fail: WinnerFailMode,
    pub cancel_losers: bool,
    pub loser_grace_ms: u16,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Resolution<'a> {
    Combo {
        plan: &'a ComboPlan,
        level: Option<u8>,
    },
    Direct {
        step: &'a StepPlan,
        level: u8,
        substituted: bool,
    },
    NotFound { reason: std::borrow::Cow<'a, str> },
}

impl<'a> Resolution<'a> {
    fn not_found(reason: String) -> Self {
        Resolution::NotFound {
            reason: reason.into(),
        }
    }
}

#[derive(Clone)]
pub struct SnapshotHandle {
    inner: Arc<ArcSwap<RoutingSnapshot>>,
}

impl SnapshotHandle {
    pub fn new(initial: RoutingSnapshot) -> Self {
        Self {
            inner: Arc::new(ArcSwap::from_pointee(initial)),
        }
    }

    pub fn current(&self) -> Arc<RoutingSnapshot> {
        self.inner.load_full()
    }

    pub fn install(&self, next: RoutingSnapshot) {
        self.inner.store(Arc::new(next));
    }

    pub fn reload_from(&self, path: &Path) -> Result<u64> {
        let next = RoutingSnapshot::load_from(path)?;
        let digest = next.digest();
        self.install(next);
        Ok(digest)
    }
}

impl RoutingSnapshot {
    pub fn compile(config: &Config) -> Result<Self> {
        let built_at = Millis::now();
        let digest = config.routing_digest();

        let proxies: Vec<ProxyPlan> = config
            .proxies
            .iter()
            .filter(|proxy| proxy.enabled)
            .map(proxy_plan)
            .collect();

        let keys: Vec<KeyPlan> = config
            .client_keys
            .iter()
            .filter(|key| key.enabled)
            .map(key_plan)
            .collect();

        let mut providers: Vec<ProviderPlan> = Vec::with_capacity(config.providers.len());
        let mut provider_index: HashMap<&str, u32> = HashMap::with_capacity(config.providers.len());
        let mut disabled_providers: HashSet<&str> = HashSet::new();

        for provider in &config.providers {
            if !provider.enabled {
                disabled_providers.insert(provider.id.as_str());
                continue;
            }
            let index = providers.len() as u32;
            provider_index.insert(provider.id.as_str(), index);

            let mut accounts: Vec<&Account> =
                provider.accounts.iter().filter(|a| a.enabled).collect();
            accounts.sort_by_key(|a| a.priority);
            let accounts = accounts
                .into_iter()
                .map(|a| {
                    let person = config
                        .person_for_account(a)
                        .map(|p| p.proxy.as_str())
                        .filter(|proxy| !proxy.is_empty());
                    account_plan(
                        provider.id.as_str(),
                        a,
                        person,
                        provider.effective_windows(a),
                        &provider.model_plans,
                    )
                })
                .collect();

            let mut plan = ProviderPlan {
                id: provider.id.clone(),
                label: provider.label.clone(),
                dialect: provider.dialect,
                base_url: provider.base_url.clone(),
                auth: provider.auth.clone(),
                key_strategy: provider.key_strategy,
                cooldown_scope: provider.cooldown_scope,
                accounts,
                proxy: provider.proxy.as_deref().map(str::to_owned),
                capabilities: provider.capabilities.clone(),
                connect_timeout_ms: provider.connect_timeout_ms,
                ttfb_timeout_ms: provider.ttfb_timeout_ms,
                idle_timeout_ms: provider.idle_timeout_ms,
                total_timeout_ms: provider.total_timeout_ms,
                headers: provider.headers.clone(),
                route_overrides: provider.route_overrides.clone(),
                http2: provider.http2,
                prewarm: provider.prewarm,
                kv_pool_tokens: provider.kv_pool_tokens,
                max_context: provider.max_context,
                max_concurrent: provider.max_concurrent,
                price_per_second: provider.price_per_second,
                monthly_cap_usd: crate::rental_caps::monthly_cap_usd_from_extra(&provider.extra),
                cold_start_ttfb_timeout_ms: provider.cold_start_ttfb_timeout_ms,
                rental: provider.dialect == crate::dialect::Dialect::ModalVllm
                    || provider.extra.contains_key("serve"),
                rental_platform: provider
                    .extra
                    .get("serve")
                    .and_then(|serve| serve.get("platform"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .or_else(|| {
                        (provider.dialect == crate::dialect::Dialect::ModalVllm)
                            .then(|| "modal".to_owned())
                    }),
                serve: provider.extra.get("serve").cloned(),
                steps: Vec::new(),
                hidden_models: provider
                    .models
                    .iter()
                    .filter(|m| m.hidden)
                    .map(|m| m.id.clone())
                    .collect(),
            };
            let visible: Vec<&ModelEntry> = provider.models.iter().filter(|m| !m.hidden).collect();
            let mut steps = Vec::with_capacity(visible.len());
            for model in &visible {
                steps.push(plan_step(
                    index,
                    &plan,
                    model,
                    config.routing.default_reasoning_level,
                ));
            }
            plan.steps = steps;
            providers.push(plan);
        }

        let entries: HashMap<&str, &crate::model::Provider> = config
            .providers
            .iter()
            .map(|p| (p.id.as_str(), p))
            .collect();

        let mut combos: Vec<ComboPlan> = Vec::with_capacity(config.combos.len());
        for combo in &config.combos {
            if !combo.enabled {
                continue;
            }
            if combo.steps.len() > u16::MAX as usize {
                return Err(Error::Snapshot(format!(
                    "combo {:?} has {} steps, more than the {} a compiled plan can index",
                    combo.name,
                    combo.steps.len(),
                    u16::MAX
                )));
            }

            let mut remap: Vec<Option<u16>> = vec![None; combo.steps.len()];
            let mut steps: Vec<StepPlan> = Vec::with_capacity(combo.steps.len());
            let mut unknown: Vec<String> = Vec::new();
            let mut expander = ComboExpander {
                config,
                entries: &entries,
                providers: &providers,
                provider_index: &provider_index,
                disabled_providers: &disabled_providers,
                default_level: config.routing.default_reasoning_level,
                chain: vec![combo.name.clone()],
            };

            for (authored_index, step) in combo.steps.iter().enumerate() {
                let before = steps.len();
                expander.add_authored(step, &mut steps, &mut unknown)?;
                if steps.len() > before {
                    remap[authored_index] = Some(before as u16);
                }
            }
            if steps.len() > u16::MAX as usize {
                return Err(Error::Snapshot(format!(
                    "combo {:?} expands to {} steps, more than the {} a compiled plan can index",
                    combo.name,
                    steps.len(),
                    u16::MAX
                )));
            }

            if steps.is_empty() {
                if !unknown.is_empty() {
                    return Err(Error::Snapshot(format!(
                        "combo {:?} has no routable steps: every enabled step references an unknown \
                         provider ({})",
                        combo.name,
                        unknown.join(", ")
                    )));
                }
                continue;
            }

            let participants: Vec<u16> = combo
                .hedge
                .resolved_participants(combo.steps.len())
                .into_iter()
                .filter_map(|i| remap.get(i as usize).copied().flatten())
                .collect();
            let on_winner_fail = match &combo.hedge.on_winner_fail {
                WinnerFailMode::StableFallback { step } => {
                    match remap.get(*step as usize).copied().flatten() {
                        Some(remapped) => WinnerFailMode::StableFallback { step: remapped },
                        None => WinnerFailMode::default(),
                    }
                }
                other => other.clone(),
            };
            let hedge = HedgePlan {
                enabled: combo.hedge.enabled && participants.len() >= 2,
                participants,
                window_ms: combo.hedge.window_ms,
                winner_metric: combo.hedge.winner_metric,
                on_winner_fail,
                cancel_losers: combo.hedge.cancel_losers,
                loser_grace_ms: combo.hedge.loser_grace_ms,
            };

            let mut plan = ComboPlan {
                id: combo.id.clone(),
                name: combo.name.clone(),
                strategy: combo.strategy,
                steps,
                hedge,
                sticky_success_window_secs: combo.sticky_success_window_secs,
                midstream_policy: combo.midstream_policy,
                max_retries: combo.max_retries,
                retry_delay_ms: combo.retry_delay_ms,
                affinity: combo.affinity,
                compression: combo.compression.clone(),
                system_message: combo.system_message.clone(),
                signature: 0,
            };
            plan.signature = plan_signature(&plan);
            combos.push(plan);
        }

        let aliases = compile_aliases(config)?;

        let mut index_entries: Vec<IndexEntry> = Vec::new();
        for (i, alias) in aliases.iter().enumerate() {
            index_entries.push(IndexEntry {
                key: alias.from.to_ascii_lowercase(),
                rank: RANK_ALIAS,
                target: IndexTarget::Alias { alias: i as u32 },
                next: None,
            });
        }
        for (i, combo) in combos.iter().enumerate() {
            let combo_index = i as u32;
            if !combo.id.as_str().is_empty() {
                index_entries.push(IndexEntry {
                    key: combo.id.as_str().to_ascii_lowercase(),
                    rank: RANK_COMBO_ID,
                    target: IndexTarget::Combo {
                        combo: combo_index,
                        level: None,
                    },
                    next: None,
                });
            }
            if !combo.name.is_empty() {
                index_entries.push(IndexEntry {
                    key: combo.name.to_ascii_lowercase(),
                    rank: RANK_COMBO_NAME,
                    target: IndexTarget::Combo {
                        combo: combo_index,
                        level: None,
                    },
                    next: None,
                });
                for level in ReasoningLevel::ALL {
                    index_entries.push(IndexEntry {
                        key: format!("{}-{}", combo.name, level.as_str()).to_ascii_lowercase(),
                        rank: RANK_COMBO_NAME,
                        target: IndexTarget::Combo {
                            combo: combo_index,
                            level: Some(level.rank()),
                        },
                        next: None,
                    });
                }
            }
        }
        for (provider_index, provider) in providers.iter().enumerate() {
            for (step_index, step) in provider.steps.iter().enumerate() {
                let level = level_suffix(&step.model)
                    .filter(|level| step.supports_level(*level))
                    .unwrap_or_else(|| {
                        ReasoningLevel::from_u8(step.default_level).unwrap_or(ReasoningLevel::None)
                    });
                index_entries.push(IndexEntry {
                    key: format!("{}/{}", provider.id.as_str(), step.model).to_ascii_lowercase(),
                    rank: RANK_QUALIFIED,
                    target: IndexTarget::Step {
                        provider: provider_index as u32,
                        step: step_index as u32,
                        level: level.rank(),
                        requested: level.rank(),
                    },
                    next: None,
                });
            }
        }
        for (provider_index, provider) in providers.iter().enumerate() {
            for (step_index, step) in provider.steps.iter().enumerate() {
                let prefix = format!("{}/", provider.id.as_str());
                if level_suffix(&step.model).is_some() {
                    continue;
                }
                for level in ReasoningLevel::ALL {
                    let offered = step.supports_level(level);
                    index_entries.push(IndexEntry {
                        key: format!("{prefix}{}-{}", step.model, level.as_str())
                            .to_ascii_lowercase(),
                        rank: RANK_QUALIFIED_LEVEL,
                        target: IndexTarget::Step {
                            provider: provider_index as u32,
                            step: step_index as u32,
                            level: if offered {
                                level.rank()
                            } else {
                                highest_rank(step.levels)
                            },
                            requested: level.rank(),
                        },
                        next: None,
                    });
                }
            }
        }

        let mut snapshot = RoutingSnapshot {
            digest,
            built_at,
            routing_defaults: config.routing.defaults.clone(),
            providers,
            combos,
            aliases,
            keys,
            proxies,
            proxy_strategy: config.proxy_strategy,
            index: HashMap::new(),
            index_entries,
        };
        snapshot.link_entries()?;
        Ok(snapshot)
    }

    pub fn digest(&self) -> u64 {
        self.digest
    }

    pub fn built_at(&self) -> Millis {
        self.built_at
    }

    pub fn routing_defaults(&self) -> &crate::config::RoutingDefaults {
        &self.routing_defaults
    }

    pub fn providers(&self) -> &[ProviderPlan] {
        &self.providers
    }

    pub fn combos(&self) -> &[ComboPlan] {
        &self.combos
    }

    pub fn aliases(&self) -> &[AliasPlan] {
        &self.aliases
    }

    pub fn keys(&self) -> &[KeyPlan] {
        &self.keys
    }

    pub fn proxies(&self) -> &[ProxyPlan] {
        &self.proxies
    }

    pub fn proxy_strategy(&self) -> ProxyStrategy {
        self.proxy_strategy
    }

    pub fn proxy(&self, id: &str) -> Option<&ProxyPlan> {
        self.proxies.iter().find(|proxy| proxy.id == id)
    }

    pub fn lookup(&self, requested: &str) -> Option<&ComboPlan> {
        match self.resolve(requested) {
            Resolution::Combo { plan, .. } => Some(plan),
            _ => None,
        }
    }

    pub fn resolve(&self, requested: &str) -> Resolution<'_> {
        let mut key = requested;
        for _ in 0..=MAX_ALIAS_HOPS {
            match self.lookup_target(key) {
                Some(IndexTarget::Alias { alias }) => match self.aliases.get(*alias as usize) {
                    Some(plan) => key = plan.to.as_str(),
                    None => {
                        return Resolution::not_found(format!(
                            "alias {requested:?} points at a target this snapshot does not carry"
                        ))
                    }
                },
                Some(IndexTarget::Combo { combo, level }) => {
                    return match self.combos.get(*combo as usize) {
                        Some(plan) => Resolution::Combo {
                            plan,
                            level: *level,
                        },
                        None => Resolution::not_found(format!(
                            "combo index {combo} is out of range for this snapshot"
                        )),
                    }
                }
                Some(IndexTarget::Step {
                    provider,
                    step,
                    level,
                    requested: asked,
                }) => {
                    return match self
                        .providers
                        .get(*provider as usize)
                        .and_then(|p| p.steps.get(*step as usize))
                    {
                        Some(plan) => Resolution::Direct {
                            step: plan,
                            level: *level,
                            substituted: level != asked,
                        },
                        None => Resolution::not_found(format!(
                            "the model table moved under {requested:?}; reload the snapshot"
                        )),
                    }
                }
                None => return Resolution::not_found(self.explain_miss(requested)),
            }
        }
        Resolution::not_found(format!(
            "alias {requested:?} does not resolve: its chain is longer than the {MAX_ALIAS_HOPS} \
             hops a compiled snapshot allows"
        ))
    }

    fn explain_miss(&self, requested: &str) -> String {
        match requested.split_once('/') {
            None => format!(
                "no combo, alias or model matches {requested:?}. A name with no provider prefix \
                 must be a combo or an alias; a model is addressed as provider/model, optionally \
                 with a -<level> suffix such as {requested}-high."
            ),
            Some((provider, rest)) => {
                if let Some(hidden) = self.hidden_model_named(provider, rest) {
                    format!(
                        "provider {provider:?} has a model {hidden:?}, but it is hidden: show it in \
                         the provider's model list to route to it"
                    )
                } else if self.providers.iter().any(|p| p.id.as_str() == provider) {
                    format!(
                        "provider {provider:?} exists but does not offer a model matching {rest:?}"
                    )
                } else {
                    format!(
                        "unknown provider {provider:?} in {requested:?}; configured providers are {}",
                        self.provider_ids()
                    )
                }
            }
        }
    }

    fn hidden_model_named(&self, provider: &str, name: &str) -> Option<String> {
        let plan = self.providers.iter().find(|p| p.id.as_str() == provider)?;
        let base = match level_suffix(name) {
            Some(_) => name.rsplit_once('-').map(|(base, _)| base).unwrap_or(name),
            None => name,
        };
        plan.hidden_models
            .iter()
            .find(|hidden| hidden.as_str() == base)
            .cloned()
    }

    fn provider_ids(&self) -> String {
        if self.providers.is_empty() {
            return "none (no provider is enabled)".to_string();
        }
        self.providers
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn encode(&self) -> Result<Vec<u8>> {
        let body = SnapshotBodyRef {
            built_at: self.built_at,
            routing_defaults: SnapshotDefaultsRef {
                image: self.routing_defaults.image.as_deref(),
                audio: self.routing_defaults.audio.as_deref(),
                video: self.routing_defaults.video.as_deref(),
                pdf: self.routing_defaults.pdf.as_deref(),
                file: self.routing_defaults.file.as_deref(),
            },
            providers: &self.providers,
            combos: &self.combos,
            aliases: &self.aliases,
            keys: &self.keys,
            proxies: &self.proxies,
            proxy_strategy: self.proxy_strategy,
            index_entries: &self.index_entries,
        };
        let payload = serde_json::to_vec(&body)
            .map_err(|e| Error::Snapshot(format!("a compiled plan cannot be encoded: {e}")))?;
        if u32::try_from(payload.len()).is_err() {
            return Err(Error::Snapshot(
                "snapshot payload exceeds the 4 GiB the frame can address".into(),
            ));
        }
        Ok(assemble(self.digest, &payload))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let (_version, digest) = verify_header(bytes)?;
        let payload_len = read_u32_at(bytes, 20)? as usize;
        let payload = bytes
            .get(HEADER_LEN..HEADER_LEN + payload_len)
            .ok_or_else(|| {
                Error::Snapshot(
                    "snapshot is truncated: the header declares more payload than is present"
                        .into(),
                )
            })?;

        let body: SnapshotBody = serde_json::from_slice(payload).map_err(|e| {
            Error::Snapshot(format!(
                "snapshot payload is not a valid compiled plan: {e}"
            ))
        })?;

        let mut snapshot = RoutingSnapshot {
            digest,
            built_at: body.built_at,
            routing_defaults: crate::config::RoutingDefaults {
                image: body.routing_defaults.image,
                audio: body.routing_defaults.audio,
                video: body.routing_defaults.video,
                pdf: body.routing_defaults.pdf,
                file: body.routing_defaults.file,
                extra: Default::default(),
            },
            providers: body.providers,
            combos: body.combos,
            aliases: body.aliases,
            keys: body.keys,
            proxies: body.proxies,
            proxy_strategy: body.proxy_strategy,
            index: HashMap::new(),
            index_entries: body.index_entries,
        };
        snapshot.link_entries()?;
        Ok(snapshot)
    }

    pub fn write_to(&self, path: &Path) -> Result<()> {
        let bytes = self.encode()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Error::Snapshot(format!("cannot create {}: {e}", parent.display()))
                })?;
            }
        }
        let temp = temp_sibling(path);
        let result = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            std::fs::rename(&temp, path)
        })();
        match result {
            Ok(()) => Ok(()),
            Err(e) => {
                let _ = std::fs::remove_file(&temp);
                Err(Error::Snapshot(format!(
                    "cannot write snapshot {}: {e}",
                    path.display()
                )))
            }
        }
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::NotFound(format!("no snapshot at {}", path.display()))
            } else {
                Error::Snapshot(format!("cannot read snapshot {}: {e}", path.display()))
            }
        })?;
        Self::decode(&bytes)
    }

    fn lookup_target(&self, requested: &str) -> Option<&IndexTarget> {
        let hash = fnv1a64_lower_ascii(requested.as_bytes());
        let mut cursor = *self.index.get(&hash)?;
        let mut best: Option<&IndexEntry> = None;
        let mut budget = self.index_entries.len() + 1;
        while budget > 0 {
            budget -= 1;
            let entry = match self.index_entries.get(cursor as usize) {
                Some(entry) => entry,
                None => break,
            };
            if entry.key.eq_ignore_ascii_case(requested) {
                let better = match best {
                    Some(current) => entry.rank < current.rank,
                    None => true,
                };
                if better {
                    best = Some(entry);
                }
            }
            match entry.next {
                Some(next) if (next as usize) < self.index_entries.len() => cursor = next,
                _ => break,
            }
        }
        best.map(|entry| &entry.target)
    }

    fn link_entries(&mut self) -> Result<()> {
        self.index.clear();
        for i in 0..self.index_entries.len() {
            let target = self.index_entries[i].target.clone();
            self.validate_target(&target)?;
            if self.index_entries[i].rank > RANK_MAX {
                return Err(Error::Snapshot(format!(
                    "snapshot lookup entry {i} has unknown precedence rank {}",
                    self.index_entries[i].rank
                )));
            }
            let hash = fnv1a64_lower_ascii(self.index_entries[i].key.as_bytes());
            let next = self.index.get(&hash).copied();
            self.index_entries[i].next = next;
            self.index.insert(hash, i as u32);
        }
        Ok(())
    }

    fn validate_target(&self, target: &IndexTarget) -> Result<()> {
        match target {
            IndexTarget::Alias { alias } => {
                if *alias as usize >= self.aliases.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at alias {alias}, but only {} aliases exist",
                        self.aliases.len()
                    )));
                }
            }
            IndexTarget::Combo { combo, .. } => {
                if *combo as usize >= self.combos.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at combo {combo}, but only {} combos exist",
                        self.combos.len()
                    )));
                }
            }
            IndexTarget::Step { provider, step, .. } => {
                let plan = self.providers.get(*provider as usize).ok_or_else(|| {
                    Error::Snapshot(format!(
                        "snapshot lookup entry points at provider {provider}, but only {} providers \
                         exist",
                        self.providers.len()
                    ))
                })?;
                if *step as usize >= plan.steps.len() {
                    return Err(Error::Snapshot(format!(
                        "snapshot lookup entry points at step {step} of provider {provider}, which \
                         has only {} steps",
                        plan.steps.len()
                    )));
                }
            }
        }
        Ok(())
    }
}

pub fn verify_header(bytes: &[u8]) -> Result<(u32, u64)> {
    if bytes.len() < SNAPSHOT_MAGIC.len() {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: {} bytes, too few for the {} magic bytes",
            bytes.len(),
            SNAPSHOT_MAGIC.len()
        )));
    }
    if bytes[..SNAPSHOT_MAGIC.len()] != SNAPSHOT_MAGIC {
        return Err(Error::Snapshot(
            "snapshot magic bytes do not match: this is not a compiled routing snapshot".into(),
        ));
    }
    if bytes.len() < HEADER_LEN {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: {} bytes, too few for the {HEADER_LEN}-byte header",
            bytes.len()
        )));
    }

    let version = read_u32_at(bytes, 8)?;
    if version != SNAPSHOT_VERSION {
        return Err(Error::Snapshot(format!(
            "snapshot version {version} is not understood; this binary speaks version \
             {SNAPSHOT_VERSION}"
        )));
    }
    let digest = read_u64_at(bytes, 12)?;
    let payload_len = read_u32_at(bytes, 20)? as usize;
    let expected = HEADER_LEN.checked_add(payload_len).ok_or_else(|| {
        Error::Snapshot("snapshot payload length overflows the address space".into())
    })?;
    if bytes.len() < expected {
        return Err(Error::Snapshot(format!(
            "snapshot is truncated: the header declares a {payload_len}-byte payload ({expected} \
             bytes total) but only {} bytes are present",
            bytes.len()
        )));
    }
    if bytes.len() > expected {
        return Err(Error::Snapshot(format!(
            "snapshot has {} trailing bytes after its {payload_len}-byte payload",
            bytes.len() - expected
        )));
    }

    let stored = read_u64_at(bytes, 24)?;
    let actual = checksum(version, digest, &bytes[HEADER_LEN..expected]);
    if stored != actual {
        return Err(Error::Snapshot(format!(
            "snapshot checksum mismatch: the header claims {stored:#018x} but the payload hashes to \
             {actual:#018x}"
        )));
    }
    Ok((version, digest))
}

fn assemble(digest: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&SNAPSHOT_MAGIC);
    out.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    out.extend_from_slice(&digest.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&checksum(SNAPSHOT_VERSION, digest, payload).to_le_bytes());
    out.extend_from_slice(payload);
    out
}

fn checksum(version: u32, digest: u64, payload: &[u8]) -> u64 {
    let mut h = crate::ids::Fnv1a64::new();
    h.write(&version.to_le_bytes());
    h.write(&digest.to_le_bytes());
    h.write(payload);
    h.finish()
}

fn fnv1a64_lower_ascii(bytes: &[u8]) -> u64 {
    let mut h = crate::ids::Fnv1a64::new();
    h.write_lower_ascii(bytes);
    h.finish()
}

fn read_u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| Error::Snapshot("snapshot offset overflow".into()))?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        Error::Snapshot(format!(
            "snapshot is truncated: {end} bytes are needed to read a u32 at offset {offset}, but \
             only {} are present",
            bytes.len()
        ))
    })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    let end = offset
        .checked_add(8)
        .ok_or_else(|| Error::Snapshot("snapshot offset overflow".into()))?;
    let slice = bytes.get(offset..end).ok_or_else(|| {
        Error::Snapshot(format!(
            "snapshot is truncated: {end} bytes are needed to read a u64 at offset {offset}, but \
             only {} are present",
            bytes.len()
        ))
    })?;
    Ok(u64::from_le_bytes([
        slice[0], slice[1], slice[2], slice[3], slice[4], slice[5], slice[6], slice[7],
    ]))
}

fn temp_sibling(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "snapshot".to_string());
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_name = format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

fn account_plan(
    provider_id: &str,
    account: &Account,
    person_proxy: Option<&str>,
    windows: &[crate::model::QuotaWindow],
    provider_plans: &[crate::model::ModelPlan],
) -> AccountPlan {
    let secret_ref = match &account.secret_ref {
        Some(explicit) => Some(explicit.clone()),
        None if account.oauth_ref.is_none() => {
            Some(account_secret_id(provider_id, account.id.as_str()))
        }
        None => None,
    };
    let oauth_ref = account.oauth_ref.as_ref().map(|id| id.as_str().to_string());
    AccountPlan {
        id: account.id.clone(),
        label: account.label.clone(),
        secret_ref,
        oauth_ref,
        priority: account.priority,
        weight: account.weight,
        max_concurrent: account.max_concurrent,
        models_allow: account.models_allow.clone(),
        models_deny: account.models_deny.clone(),
        plan_models: account
            .model_plan
            .as_deref()
            .and_then(|plan_id| provider_plans.iter().find(|p| p.id == plan_id))
            .map(|plan| plan.models.clone()),
        proxy: account
            .proxy
            .clone()
            .or_else(|| person_proxy.map(str::to_owned)),
        placeholders: account
            .placeholders
            .iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect(),
        credit_cents: account.credit_usd.map(cents_from_usd),
        quota: windows
            .iter()
            .filter(|window| window.seconds > 0 && window.constrains())
            .cloned()
            .collect(),
        billing_plan: account.billing_plan,
        model_billing: account.model_billing.clone(),
    }
}

fn cents_from_usd(usd: f64) -> u64 {
    (usd * 100.0).round().max(0.0) as u64
}

fn proxy_plan(proxy: &ProxyConfig) -> ProxyPlan {
    ProxyPlan {
        id: proxy.id.clone(),
        label: proxy.label.clone(),
        url: proxy.url.clone(),
        username: proxy.username.clone(),
        secret_ref: proxy.secret_ref.clone(),
        priority: proxy.priority,
    }
}

fn key_plan(key: &ClientKey) -> KeyPlan {
    KeyPlan {
        id: key.id.clone(),
        label: key.label.clone(),
        key_hash: key.key_hash.clone(),
        prefix: key.prefix.clone(),
        allow_models: key.allow_models.clone(),
        allow_routes: key.allow_routes.clone(),
        limit_requests: key.limit_requests,
        limits: key.limits,
    }
}

struct ComboExpander<'a> {
    config: &'a Config,
    entries: &'a HashMap<&'a str, &'a Provider>,
    providers: &'a [ProviderPlan],
    provider_index: &'a HashMap<&'a str, u32>,
    disabled_providers: &'a HashSet<&'a str>,
    default_level: ReasoningLevel,
    chain: Vec<String>,
}

impl ComboExpander<'_> {
    fn add_authored(
        &mut self,
        step: &ComboStep,
        out: &mut Vec<StepPlan>,
        unknown: &mut Vec<String>,
    ) -> Result<bool> {
        if !step.enabled {
            return Ok(false);
        }
        if let Some(target) = &step.combo {
            return self.add_combo_target(target, out, unknown);
        }
        match self.provider_index.get(step.provider.as_str()) {
            Some(&provider) => {
                let plan = &self.providers[provider as usize];
                let entry = self
                    .entries
                    .get(step.provider.as_str())
                    .and_then(|source| {
                        source
                            .models
                            .iter()
                            .find(|m| m.id.eq_ignore_ascii_case(&step.model))
                    })
                    .unwrap_or(&UNKNOWN_MODEL);
                let mut planned = plan_step(
                    provider,
                    plan,
                    entry,
                    step.level.unwrap_or(self.default_level),
                );
                if planned.model.is_empty() {
                    planned.model = step.model.clone();
                }
                planned.accounts = self.resolve_accounts(step, plan);
                out.push(planned);
                Ok(true)
            }
            None => {
                if !self.disabled_providers.contains(step.provider.as_str()) {
                    unknown.push(step.provider.as_str().to_string());
                }
                Ok(false)
            }
        }
    }

    fn resolve_accounts(&self, step: &ComboStep, plan: &ProviderPlan) -> Option<Vec<AccountId>> {
        if step.accounts.is_empty() {
            return None;
        }
        let authored = self.entries.get(step.provider.as_str()).copied();
        let mut selected = Vec::new();
        for account in &plan.accounts {
            let source = authored.and_then(|provider| {
                provider
                    .accounts
                    .iter()
                    .find(|candidate| candidate.id == account.id)
            });
            let named = step.accounts.iter().any(|selector| match source {
                Some(source) => crate::model::account_selector_matches(selector, source),
                None => account.id.as_str() == selector.trim(),
            });
            if named {
                selected.push(account.id.clone());
            }
        }
        Some(selected)
    }

    fn add_combo_target(
        &mut self,
        target: &str,
        out: &mut Vec<StepPlan>,
        unknown: &mut Vec<String>,
    ) -> Result<bool> {
        let Some(nested) = self.config.combo(target) else {
            return Err(Error::Snapshot(format!(
                "combo step routes to unknown combo {target:?}"
            )));
        };
        if !nested.enabled {
            return Ok(false);
        }
        if self.chain.iter().any(|name| name == &nested.name) {
            let mut chain = self.chain.clone();
            chain.push(nested.name.clone());
            return Err(Error::Snapshot(format!(
                "combo routing loop: {}",
                chain.join(" -> ")
            )));
        }
        self.chain.push(nested.name.clone());
        let before = out.len();
        for step in &nested.steps {
            self.add_authored(step, out, unknown)?;
        }
        self.chain.pop();
        Ok(out.len() > before)
    }
}

fn plan_step(
    index: u32,
    provider: &ProviderPlan,
    model: &ModelEntry,
    default_reasoning_level: ReasoningLevel,
) -> StepPlan {
    let levels = effective_levels(model, provider);
    let modalities = effective_modalities(model);
    let default_level = if levels == 0 {
        ReasoningLevel::None
    } else {
        let configured = model.default_level(default_reasoning_level);
        if levels & (1u32 << configured.rank()) != 0 {
            configured
        } else {
            ReasoningLevel::from_u8(highest_rank(levels)).unwrap_or(ReasoningLevel::None)
        }
    };
    StepPlan {
        provider_index: index,
        provider_id: provider.id.clone(),
        model: model.id.clone(),
        dialect: provider.dialect,
        auth: provider.auth.clone(),
        base_url: provider.base_url.clone(),
        connect_timeout_ms: provider.connect_timeout_ms,
        ttfb_timeout_ms: provider.ttfb_timeout_ms,
        idle_timeout_ms: provider.idle_timeout_ms,
        total_timeout_ms: provider.total_timeout_ms,
        level: default_level.rank(),
        levels,
        default_level: default_level.rank(),
        reasoning_json: reasoning_fragments(provider.dialect, model, levels),
        input_modalities: modalities,
        pricing: model.pricing.clone(),
        max_output_tokens: model.max_output_tokens.or_else(|| {
            crate::catalog::catalog().model_max_output_tokens(provider.id.as_str(), &model.id)
        }),
        accounts: None,
        request_overrides: model
            .request_overrides
            .as_ref()
            .and_then(|map| serde_json::to_string(&map).ok()),
        context_length: provider
            .max_context
            .and_then(|context| u32::try_from(context).ok())
            .or(model.context_length)
            .or_else(|| {
                crate::catalog::catalog().model_context_length(provider.id.as_str(), &model.id)
            }),
    }
}

fn effective_levels(model: &ModelEntry, provider: &ProviderPlan) -> u32 {
    crate::model::effective_reasoning_levels(
        provider.id.as_str(),
        provider.dialect,
        &provider.capabilities,
        model,
    )
    .iter()
    .fold(0u32, |mask, level| mask | (1u32 << level.rank()))
}

fn effective_modalities(model: &ModelEntry) -> u32 {
    let declared = |modalities: &[InputModality]| {
        modalities
            .iter()
            .fold(1u32 << InputModality::Text.as_u8(), |mask, modality| {
                mask | (1u32 << modality.as_u8())
            })
    };
    if !model.input_modalities.is_empty() {
        return declared(&model.input_modalities);
    }
    InputModality::ALL
        .iter()
        .fold(0u32, |mask, modality| mask | (1u32 << modality.as_u8()))
}

fn reasoning_fragments(dialect: Dialect, model: &ModelEntry, levels: u32) -> [Option<String>; 8] {
    let mut out: [Option<String>; 8] = Default::default();
    for level in ReasoningLevel::ALL {
        if levels & (1u32 << level.rank()) == 0 {
            continue;
        }
        let mut fragment = match model
            .reasoning_wire
            .as_ref()
            .and_then(|map| map.get(&level))
        {
            Some(value) if value.is_null() => None,
            Some(value) => Some(value.clone()),
            None => dialect_reasoning_fragment(dialect, level),
        };
        if let Some(value) = fragment.as_mut() {
            if !fit_thinking_budget(dialect, value, model.max_output_tokens) {
                fragment = None;
            } else {
                state_thinking_output_cap(dialect, value, model);
            }
        }
        out[level.rank() as usize] = fragment.and_then(|value| serde_json::to_string(&value).ok());
    }
    out
}

fn state_thinking_output_cap(
    dialect: Dialect,
    fragment: &mut serde_json::Value,
    model: &ModelEntry,
) {
    if !matches!(
        dialect,
        Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio
    ) {
        return;
    }
    let Some(ceiling) = model.max_output_tokens else {
        return;
    };
    if !mentions_thinking_budget(fragment) {
        return;
    }
    let generation = match fragment.get_mut("generationConfig") {
        Some(generation) => Some(generation),
        None => fragment
            .get_mut("request")
            .and_then(|envelope| envelope.get_mut("generationConfig")),
    };
    if let Some(serde_json::Value::Object(generation)) = generation {
        if !generation.contains_key("maxOutputTokens") {
            generation.insert("maxOutputTokens".into(), serde_json::Value::from(ceiling));
        }
    }
}
fn dialect_reasoning_fragment(
    dialect: Dialect,
    level: ReasoningLevel,
) -> Option<serde_json::Value> {
    if level == ReasoningLevel::None {
        return None;
    }
    if dialect == Dialect::Cursor || dialect == Dialect::Freebuff {
        return None;
    }
    let effort = effort_spelling(dialect, level);
    Some(match dialect {
        Dialect::OpenAi
        | Dialect::MistralVibeApi
        | Dialect::Copilot
        | Dialect::CommandCodeGo
        | Dialect::Cursor
        | Dialect::Freebuff => {
            serde_json::json!({ "reasoning_effort": effort })
        }
        Dialect::Codex => {
            serde_json::json!({ "reasoning": { "effort": effort, "summary": "auto" } })
        }
        Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli | Dialect::Freecode => serde_json::json!({
            "thinking": { "type": "enabled", "budget_tokens": thinking_budget(level) }
        }),
        Dialect::GoogleAiStudio => serde_json::json!({
            "generationConfig": {
                "thinkingConfig": {
                    "thinkingLevel": if level.rank() >= ReasoningLevel::High.rank() { "high" } else { "low" },
                }
            }
        }),
        Dialect::ModalVllm => serde_json::json!({
            "reasoning_effort": effort,
            "thinking_token_budget": thinking_budget(level),
        }),
        Dialect::Google | Dialect::Antigravity => {
            let generation = serde_json::json!({
                "generationConfig": {
                    "thinkingConfig": {
                        "thinkingLevel": if level.rank() >= ReasoningLevel::High.rank() { "high" } else { "low" },
                        "thinkingBudget": thinking_budget(level),
                    }
                }
            });
            if dialect == Dialect::Antigravity {
                serde_json::json!({ "request": generation })
            } else {
                generation
            }
        }
    })
}

fn effort_spelling(dialect: Dialect, level: ReasoningLevel) -> &'static str {
    match dialect {
        Dialect::OpenAi
        | Dialect::MistralVibeApi
        | Dialect::Copilot
        | Dialect::CommandCodeGo
        | Dialect::Codex
        | Dialect::ModalVllm => match level {
            ReasoningLevel::Minimal => "minimal",
            ReasoningLevel::Low => "low",
            ReasoningLevel::Medium => "medium",
            ReasoningLevel::High => "high",
            ReasoningLevel::XHigh | ReasoningLevel::Ultra | ReasoningLevel::Max => "xhigh",
            ReasoningLevel::None => "none",
        },
        _ => level.as_str(),
    }
}

const fn thinking_budget(level: ReasoningLevel) -> u32 {
    match level {
        ReasoningLevel::None => 0,
        ReasoningLevel::Minimal | ReasoningLevel::Low => 1024,
        ReasoningLevel::Medium => 10240,
        ReasoningLevel::High
        | ReasoningLevel::XHigh
        | ReasoningLevel::Ultra
        | ReasoningLevel::Max => 131_072,
    }
}

pub const THINKING_HEADROOM_TOKENS: u32 = 4096;

pub const MIN_THINKING_BUDGET: u32 = 1024;

const BUDGET_KEYS: [&str; 5] = [
    "budget_tokens",
    "budgetTokens",
    "thinking_budget",
    "thinkingBudget",
    "thinking_token_budget",
];

fn mentions_thinking_budget(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, inner)| {
            BUDGET_KEYS.contains(&key.as_str()) || mentions_thinking_budget(inner)
        }),
        serde_json::Value::Array(items) => items.iter().any(mentions_thinking_budget),
        _ => false,
    }
}

fn lower_thinking_budgets(value: &mut serde_json::Value, cap: u32) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map.iter_mut() {
                if BUDGET_KEYS.contains(&key.as_str()) {
                    if let Some(number) = inner.as_u64() {
                        if number > u64::from(cap) {
                            *inner = serde_json::Value::from(cap);
                        }
                        continue;
                    }
                }
                lower_thinking_budgets(inner, cap);
            }
        }
        serde_json::Value::Array(items) => {
            for item in items.iter_mut() {
                lower_thinking_budgets(item, cap);
            }
        }
        _ => {}
    }
}

pub const fn accepts_zero_thinking_budget(dialect: Dialect) -> bool {
    matches!(dialect, Dialect::ModalVllm)
}

pub const fn dialect_budget_ceiling(dialect: Dialect) -> Option<u32> {
    match dialect {
        Dialect::GoogleAiStudio => Some(65_535),
        _ => None,
    }
}

pub fn fit_thinking_budget(
    dialect: Dialect,
    fragment: &mut serde_json::Value,
    ceiling: Option<u32>,
) -> bool {
    if !mentions_thinking_budget(fragment) {
        return true;
    }
    let model_cap = ceiling.map(|ceiling| ceiling.saturating_sub(THINKING_HEADROOM_TOKENS));
    let Some(cap) = model_cap
        .into_iter()
        .chain(dialect_budget_ceiling(dialect))
        .min()
    else {
        return true;
    };
    if cap < MIN_THINKING_BUDGET {
        if accepts_zero_thinking_budget(dialect) {
            lower_thinking_budgets(fragment, 0);
            return true;
        }
        return false;
    }
    lower_thinking_budgets(fragment, cap);
    true
}

fn plan_signature(plan: &ComboPlan) -> u64 {
    let mut h = crate::ids::Fnv1a64::new();
    h.write_str(plan.id.as_str());
    h.write_str(&plan.name);
    h.write_u8(plan.strategy as u8);
    h.write_u8(plan.midstream_policy as u8);
    h.write_u8(plan.max_retries);
    h.write_u64(plan.retry_delay_ms);
    h.write_u8(plan.affinity as u8);
    h.write_u64(u64::from(plan.sticky_success_window_secs));
    h.write_u8(plan.compression.enabled as u8);
    h.write_u8(match plan.compression.mode {
        CompressionMode::Rtk => 0,
        CompressionMode::SystemPrompt => 1,
    });
    h.write_u64(plan.compression.min_bytes as u64);
    h.write_str(plan.system_message.as_deref().unwrap_or(""));
    h.write_u8(plan.hedge.enabled as u8);
    h.write_u64(u64::from(plan.hedge.window_ms));
    h.write_u64(u64::from(plan.hedge.loser_grace_ms));
    h.write_u8(plan.hedge.cancel_losers as u8);
    h.write_str(plan.hedge.winner_metric.as_str());
    match &plan.hedge.on_winner_fail {
        WinnerFailMode::RerunExcluding { max_rounds } => {
            h.write_u8(0);
            h.write_u8(*max_rounds);
        }
        WinnerFailMode::PickHighestPassed => h.write_u8(1),
        WinnerFailMode::PickHighestPassedDifferentProvider => h.write_u8(2),
        WinnerFailMode::StableFallback { step } => {
            h.write_u8(3);
            h.write_u64(u64::from(*step));
        }
    }
    h.write_u64(plan.hedge.participants.len() as u64);
    for &participant in &plan.hedge.participants {
        h.write_u64(u64::from(participant));
    }
    h.write_u64(plan.steps.len() as u64);
    for step in &plan.steps {
        h.write_u64(u64::from(step.provider_index));
        h.write_str(step.provider_id.as_str());
        h.write_str(&step.model);
        h.write_u8(step.dialect as u8);
        h.write_str(&step.base_url);
        h.write_u64(step.connect_timeout_ms);
        h.write_u64(step.ttfb_timeout_ms);
        h.write_u64(step.idle_timeout_ms);
        h.write_u64(step.total_timeout_ms);
    }
    h.finish()
}

fn compile_aliases(config: &Config) -> Result<Vec<AliasPlan>> {
    let mut authored: Vec<(String, String, bool)> = Vec::with_capacity(config.aliases.len());
    let mut seen: HashSet<String> = HashSet::new();
    for alias in &config.aliases {
        if alias.generated {
            if !crate::rental::generated_alias_is_live(&alias.from) {
                continue;
            }
        }
        let from = alias.from.trim();
        let to = alias.to.trim();
        if from.is_empty() || to.is_empty() {
            continue;
        }
        if !seen.insert(from.to_ascii_lowercase()) {
            continue;
        }
        authored.push((from.to_string(), to.to_string(), alias.generated));
    }

    let lookup: HashMap<String, String> = authored
        .iter()
        .map(|(from, to, _)| (from.to_ascii_lowercase(), to.clone()))
        .collect();

    let mut out = Vec::with_capacity(authored.len());
    for (from, to, generated) in authored {
        let mut target = to;
        let mut visited: HashSet<String> = HashSet::new();
        visited.insert(from.to_ascii_lowercase());
        loop {
            let folded = target.to_ascii_lowercase();
            if !visited.insert(folded.clone()) {
                return Err(Error::Snapshot(format!(
                    "alias {from:?} forms a cycle: {from:?} -> ... -> {target:?} -> ... back to an \
                     earlier alias"
                )));
            }
            match lookup.get(&folded) {
                Some(next) => target = next.clone(),
                None => break,
            }
        }
        out.push(AliasPlan {
            from,
            to: target,
            generated,
        });
    }
    Ok(out)
}

#[derive(Serialize)]
struct SnapshotBodyRef<'a> {
    built_at: Millis,
    routing_defaults: SnapshotDefaultsRef<'a>,
    providers: &'a [ProviderPlan],
    combos: &'a [ComboPlan],
    aliases: &'a [AliasPlan],
    keys: &'a [KeyPlan],
    proxies: &'a [ProxyPlan],
    proxy_strategy: ProxyStrategy,
    index_entries: &'a [IndexEntry],
}

#[derive(Serialize)]
struct SnapshotDefaultsRef<'a> {
    image: Option<&'a str>,
    audio: Option<&'a str>,
    video: Option<&'a str>,
    pdf: Option<&'a str>,
    file: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SnapshotBody {
    built_at: Millis,
    routing_defaults: SnapshotDefaults,
    providers: Vec<ProviderPlan>,
    combos: Vec<ComboPlan>,
    aliases: Vec<AliasPlan>,
    keys: Vec<KeyPlan>,
    proxies: Vec<ProxyPlan>,
    proxy_strategy: ProxyStrategy,
    index_entries: Vec<IndexEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
struct SnapshotDefaults {
    image: Option<String>,
    audio: Option<String>,
    video: Option<String>,
    pdf: Option<String>,
    file: Option<String>,
}
