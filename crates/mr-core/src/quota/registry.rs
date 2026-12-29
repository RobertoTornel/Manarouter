use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::ids::AccountId;
use crate::model::Account;
use crate::quota::http::QuotaHttp;
use crate::quota::types::UsageQuota;

#[derive(Clone, PartialEq, Eq)]
pub struct QuotaCredential(String);

impl QuotaCredential {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for QuotaCredential {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for QuotaCredential {
    fn from(value: &str) -> Self {
        Self(value.to_owned())
    }
}

impl std::fmt::Debug for QuotaCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotaCredential")
            .field("length", &self.0.len())
            .field("value", &"<redacted>")
            .finish()
    }
}

impl Drop for QuotaCredential {
    fn drop(&mut self) {
        use zeroize::Zeroize as _;
        self.0.zeroize();
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaAccount {
    pub id: Option<AccountId>,
    pub label: Option<String>,
    pub identity: Option<String>,
    pub oauth: bool,
    pub extra: BTreeMap<String, Value>,
}

impl QuotaAccount {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_account(account: &Account) -> Self {
        Self {
            id: Some(account.id.clone()),
            label: account.label.clone(),
            identity: account.identity.clone(),
            oauth: account.oauth_ref.is_some(),
            extra: account.extra.clone(),
        }
    }

    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }
}

#[derive(Clone)]
pub struct QuotaFetchContext {
    pub provider_id: String,
    pub dialect: Dialect,
    pub account: QuotaAccount,
    pub base_url: Option<String>,
    pub credential: Option<QuotaCredential>,
    pub dpop_key: Option<serde_json::Value>,
    pub quota_probe: Option<crate::quota::probe::QuotaProbeConfig>,
    pub http: Arc<dyn QuotaHttp>,
}

impl QuotaFetchContext {
    pub fn new(provider_id: impl Into<String>, dialect: Dialect, http: Arc<dyn QuotaHttp>) -> Self {
        Self {
            provider_id: provider_id.into(),
            dialect,
            account: QuotaAccount::new(),
            base_url: None,
            credential: None,
            dpop_key: None,
            quota_probe: None,
            http,
        }
    }

    pub fn with_dpop_key(mut self, key: serde_json::Value) -> Self {
        self.dpop_key = Some(key);
        self
    }

    pub fn with_account(mut self, account: QuotaAccount) -> Self {
        self.account = account;
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    pub fn with_credential(mut self, credential: impl Into<QuotaCredential>) -> Self {
        self.credential = Some(credential.into());
        self
    }

    pub fn with_quota_probe(mut self, quota_probe: crate::quota::probe::QuotaProbeConfig) -> Self {
        self.quota_probe = Some(quota_probe);
        self
    }
}

impl std::fmt::Debug for QuotaFetchContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotaFetchContext")
            .field("provider_id", &self.provider_id)
            .field("dialect", &self.dialect)
            .field("account", &self.account)
            .field("base_url", &self.base_url)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .field("dpop_key", &self.dpop_key.as_ref().map(|_| "<redacted>"))
            .field(
                "quota_probe",
                &self
                    .quota_probe
                    .as_ref()
                    .map(|config| (config.enabled, config.paths.len())),
            )
            .field("http", &self.http)
            .finish()
    }
}

#[async_trait]
pub trait QuotaFetcher: Send + Sync + std::fmt::Debug {
    fn id(&self) -> &'static str;

    fn supports(&self, dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool;

    fn claims_host(&self, _host: &str) -> bool {
        false
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaTier {
    Provider,
    Fallback,
}

pub fn base_url_host(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    let rest = match trimmed.find("://") {
        Some(index) => &trimmed[index + 3..],
        None => trimmed,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let authority = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    let host = match authority.strip_prefix('[') {
        Some(rest) => rest.split(']').next().unwrap_or(""),
        None => match authority.split_once(':') {
            Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
            _ => authority,
        },
    };
    let host = host.trim_matches('.').to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

#[derive(Debug)]
pub struct QuotaRegistry {
    provider: Vec<Arc<dyn QuotaFetcher>>,
    fallback: Vec<Arc<dyn QuotaFetcher>>,
}

impl QuotaRegistry {
    pub fn empty() -> Self {
        Self {
            provider: Vec::new(),
            fallback: Vec::new(),
        }
    }

    pub fn with_generic_fallback() -> Self {
        let mut registry = Self::empty();
        registry.set_fallback(Arc::new(crate::quota::openai_compat::OpenAiCompat::new()));
        registry
    }

    pub fn register(&mut self, tier: QuotaTier, fetcher: Arc<dyn QuotaFetcher>) {
        let id = fetcher.id();
        if self.tier(tier).iter().any(|existing| existing.id() == id) {
            tracing::warn!(
                fetcher = id,
                ?tier,
                "a quota fetcher with this id is already registered in this tier; the earlier one wins"
            );
        }
        self.tier_mut(tier).push(fetcher);
    }

    pub fn register_provider(&mut self, fetcher: Arc<dyn QuotaFetcher>) {
        self.register(QuotaTier::Provider, fetcher);
    }

    pub fn set_fallback(&mut self, fetcher: Arc<dyn QuotaFetcher>) {
        self.fallback = vec![fetcher];
    }

    pub fn tier(&self, tier: QuotaTier) -> &[Arc<dyn QuotaFetcher>] {
        match tier {
            QuotaTier::Provider => &self.provider,
            QuotaTier::Fallback => &self.fallback,
        }
    }

    fn tier_mut(&mut self, tier: QuotaTier) -> &mut Vec<Arc<dyn QuotaFetcher>> {
        match tier {
            QuotaTier::Provider => &mut self.provider,
            QuotaTier::Fallback => &mut self.fallback,
        }
    }

    pub fn lookup(
        &self,
        dialect: Dialect,
        provider_id: &str,
        base_url: Option<&str>,
        account: &QuotaAccount,
    ) -> Option<Arc<dyn QuotaFetcher>> {
        for fetcher in self.tier(QuotaTier::Provider) {
            if fetcher.supports(dialect, provider_id, account) {
                return Some(Arc::clone(fetcher));
            }
        }
        if let Some(host) = base_url.and_then(base_url_host) {
            for fetcher in self.tier(QuotaTier::Provider) {
                if fetcher.claims_host(&host) {
                    return Some(Arc::clone(fetcher));
                }
            }
        }
        for fetcher in self.tier(QuotaTier::Fallback) {
            if fetcher.supports(dialect, provider_id, account) {
                return Some(Arc::clone(fetcher));
            }
        }
        None
    }

    pub fn ids(&self) -> Vec<&'static str> {
        [QuotaTier::Provider, QuotaTier::Fallback]
            .into_iter()
            .flat_map(|tier| self.tier(tier).iter().map(|fetcher| fetcher.id()))
            .collect()
    }

    pub async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let Some(fetcher) = self.lookup(
            ctx.dialect,
            &ctx.provider_id,
            ctx.base_url.as_deref(),
            &ctx.account,
        ) else {
            return Err(Error::NotFound(format!(
                "no quota fetcher is registered for provider {:?} (dialect {:?})",
                ctx.provider_id, ctx.dialect
            )));
        };
        tracing::debug!(
            fetcher = fetcher.id(),
            provider = %ctx.provider_id,
            "fetching provider quota"
        );
        fetcher.fetch(ctx).await
    }
}

impl Default for QuotaRegistry {
    fn default() -> Self {
        Self::with_generic_fallback()
    }
}

pub fn default_registry() -> QuotaRegistry {
    use crate::quota::claude::Claude;
    use crate::quota::codex::Codex;
    use crate::quota::commandcode::CommandCode;
    use crate::quota::cursor::Cursor;
    use crate::quota::deepseek::DeepSeek;
    use crate::quota::freecode::Freecode;
    use crate::quota::github::GitHub;
    use crate::quota::glm::Glm;
    use crate::quota::grok::Grok;
    use crate::quota::minimax::MiniMax;
    use crate::quota::mistral::Mistral;
    use crate::quota::modal::Modal;
    use crate::quota::moonshot::Moonshot;
    use crate::quota::openai_compat::OpenAiCompat;
    use crate::quota::opencode::OpenCodeGo;
    use crate::quota::openrouter::OpenRouter;
    use crate::quota::qwen::Qwen;

    let mut registry = QuotaRegistry::empty();
    registry.register_provider(Arc::new(Claude::new()));
    registry.register_provider(Arc::new(Codex::new()));
    registry.register_provider(Arc::new(CommandCode::new()));
    registry.register_provider(Arc::new(Cursor::new()));
    registry.register_provider(Arc::new(DeepSeek::new()));
    registry.register_provider(Arc::new(Freecode::new()));
    registry.register_provider(Arc::new(GitHub::new()));
    registry.register_provider(Arc::new(Glm::new()));
    registry.register_provider(Arc::new(Grok::new()));
    registry.register_provider(Arc::new(MiniMax::new()));
    registry.register_provider(Arc::new(Mistral::new()));
    registry.register_provider(Arc::new(Modal::new()));
    registry.register_provider(Arc::new(Moonshot::new()));
    registry.register_provider(Arc::new(OpenCodeGo::new()));
    registry.register_provider(Arc::new(OpenRouter::new()));
    registry.register_provider(Arc::new(Qwen::new()));
    registry.set_fallback(Arc::new(OpenAiCompat::new()));
    registry
}

pub const QUOTA_ENDPOINT_KEY: &str = "quotaEndpoint";
