//! Which fetcher answers for which account, and everything a fetcher is handed.
//!
//! The port: OmniRoute's `getUsageForProvider` is a `switch` over ~45 provider ids in
//! `open-sse/services/usage/` (MIT, © 2026 diegosouzapw). A `switch` cannot be extended from
//! another module, so the port replaces it with [`QuotaRegistry`] and one [`QuotaFetcher`] per
//! provider family.
//!
//! # Lookup order
//!
//! Four questions, asked in this order, and within a tier in registration order:
//!
//! 1. [`QuotaTier::Provider`] — a fetcher for one exact provider id (`openrouter`, `codex`, …).
//! 2. [`QuotaTier::Provider`], by **claimed host** — the same tier again, through
//!    [`QuotaFetcher::claims_host`] against the host of the provider's configured base URL.
//! 3. [`QuotaTier::Dialect`] — a fetcher for a whole wire dialect (`anthropic`, `google`, …).
//! 4. [`QuotaTier::Fallback`] — the generic OpenAI-compatible reader, which reads an endpoint the
//!    operator declared on the account.
//!
//! The claimed host sits between the id and the dialect because the only two things the tiers
//! around it read are *chosen by the operator*, and a chosen name is not an identity: an operator
//! may call their Command Code connection `commandcode` (not the `command-code` or
//! `command-code-go` id a fetcher was registered under) and route it over the generic `open-ai`
//! dialect rather than Command Code's own wire dialect. The host the traffic is sent to is the one
//! thing an operator does not get to choose, so a fetcher that recognises its vendor's host is
//! consulted before the dialect tier can hand the account to a reader that knows nothing about the
//! vendor. It sits *after* the exact id because an exact id is a deliberate statement about one
//! specific provider, and an operator who wrote one should not be overruled by a host a proxy
//! happens to share.
//!
//! A look-up for a provider with no dedicated fetcher therefore *stops* at a dialect fetcher if one
//! claims that dialect; only a dialect no fetcher claims reaches the fallback. The first fetcher in
//! the winning tier whose [`QuotaFetcher::supports`] returns `true` wins — a fetcher decides for
//! itself, because "does this account have a quota endpoint declared" is not knowable from a
//! provider id alone.
//!
//! # The Phase C seam
//!
//! A per-provider fetcher becomes live with **one call**:
//!
//! ```ignore
//! use std::sync::Arc;
//! use mr_core::quota::registry::{QuotaRegistry, QuotaTier};
//!
//! let mut registry = QuotaRegistry::with_generic_fallback();
//! registry.register(QuotaTier::Provider, Arc::new(codex::Codex::new()));
//! registry.register(QuotaTier::Provider, Arc::new(claude::Claude::new()));
//! registry.register(QuotaTier::Dialect, Arc::new(openai_compat::OpenAiCompat::new()));
//! ```
//!
//! Nothing else changes: no match arm to add, no constructor to thread through. Phase C's
//! `openai_compat.rs` can replace the built-in placeholder with
//! [`QuotaRegistry::set_fallback`], and the conductor (task E1) builds the registry once and shares
//! it behind an `Arc`.
//!
//! # Secrets
//!
//! [`QuotaFetchContext`] carries the account credential because a fetcher cannot authenticate
//! without it, and [`QuotaCredential`] has a hand-written [`std::fmt::Debug`] that prints a length
//! instead of the value and zeroes its buffer on drop. A `{:?}` of a context — in a log line, an
//! error, a test failure — never contains the credential. Nothing else in this module logs a
//! credential either.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::ids::AccountId;
use crate::model::Account;
use crate::quota::http::{QuotaHttp, QuotaRequest};
use crate::quota::types::UsageQuota;

/// A credential a fetcher may present upstream.
///
/// The wrapper exists for two reasons: [`QuotaCredential::expose`] is the single, greppable place a
/// secret is read, and the [`std::fmt::Debug`] implementation below cannot leak it.
#[derive(Clone, PartialEq, Eq)]
pub struct QuotaCredential(String);

impl QuotaCredential {
    /// Wrap a credential value.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself. Never log, debug-print or include the result in an error message.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Whether the credential is empty (an account with a reference but no stored secret).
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

/// The account facts a fetcher may use to decide whether it applies.
///
/// Deliberately *not* the whole [`Account`]: vault references are dropped, because a fetcher's job
/// is to read a quota, not to resolve credentials — that is done once, by the caller, and handed
/// over as [`QuotaFetchContext::credential`]. `extra` is carried through because upstreams declare
/// their quota endpoint there.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QuotaAccount {
    /// Stable account identifier, when the caller knows it.
    pub id: Option<AccountId>,
    /// Human label, for example an email.
    pub label: Option<String>,
    /// The account's `identity` (an email, a workspace id) — never a secret.
    pub identity: Option<String>,
    /// True when the account authenticates through an OAuth credential rather than an API key.
    pub oauth: bool,
    /// Provider-specific non-secret fields from the account's configuration.
    pub extra: BTreeMap<String, Value>,
}

impl QuotaAccount {
    /// An account view with nothing known about it yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Copy the non-secret parts of a configured [`Account`].
    pub fn from_account(account: &Account) -> Self {
        Self {
            id: Some(account.id.clone()),
            label: account.label.clone(),
            identity: account.identity.clone(),
            oauth: account.oauth_ref.is_some(),
            extra: account.extra.clone(),
        }
    }

    /// Attach one provider-specific field (the tests' and the conductor's convenience).
    pub fn with_extra(mut self, key: impl Into<String>, value: Value) -> Self {
        self.extra.insert(key.into(), value);
        self
    }
}

/// Everything one quota fetch needs.
///
/// Hand-written [`std::fmt::Debug`], because the derived one would print the credential.
#[derive(Clone)]
pub struct QuotaFetchContext {
    /// The provider this account belongs to, as configured (`openrouter`, `command-code`).
    pub provider_id: String,
    /// The wire dialect the provider speaks.
    pub dialect: Dialect,
    /// The account being read.
    pub account: QuotaAccount,
    /// The upstream's base URL, when the caller knows it. A fetcher may derive an endpoint from it
    /// or ignore it in favour of a hard-coded provider URL.
    pub base_url: Option<String>,
    /// The account's credential, when there is one. Required by some upstreams, unused by others.
    pub credential: Option<QuotaCredential>,
    /// Private proof-of-possession key material (a JWK object or legacy string), when the
    /// provider's quota endpoint requires a signed request. Never rendered by `Debug` and never
    /// included in errors.
    pub dpop_key: Option<serde_json::Value>,
    /// The operator's candidate list for the fallback walk
    /// ([`crate::quota::probe`]), when the caller has one to pass down.
    ///
    /// `None` is not "no probing": it means the built-in default list is used, which is what every
    /// caller that predates this field gets. The account's own `quotaProbe` extras are read by the
    /// walk and win over this, exactly as they do for `quotaEndpoint`.
    pub quota_probe: Option<crate::quota::probe::QuotaProbeConfig>,
    /// The transport. A test injects a fake here and no socket is touched.
    pub http: Arc<dyn QuotaHttp>,
}

impl QuotaFetchContext {
    /// A context for one provider and dialect, with an injected transport.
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

    /// Attach a private proof-of-possession key for providers whose quota read needs one.
    pub fn with_dpop_key(mut self, key: serde_json::Value) -> Self {
        self.dpop_key = Some(key);
        self
    }

    /// Set the account being read.
    pub fn with_account(mut self, account: QuotaAccount) -> Self {
        self.account = account;
        self
    }

    /// Set the upstream base URL.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Set the credential the fetcher should present.
    pub fn with_credential(mut self, credential: impl Into<QuotaCredential>) -> Self {
        self.credential = Some(credential.into());
        self
    }

    /// Set the operator's candidate list for the fallback walk.
    ///
    /// The control plane passes its `quotaProbe` config section here. Without this call the walk
    /// uses [`crate::quota::probe::QuotaProbeConfig::default`], which is the same list a
    /// configuration file gets when it does not mention the section at all.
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
                // Only the shape: a candidate path may carry a token in its query string, and this
                // `Debug` goes into logs and error contexts.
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

/// One provider family's quota reader.
///
/// Implementations live one per file in Phase C (`codex.rs`, `claude.rs`, `openai_compat.rs`, …).
/// The trait is object-safe (via `async_trait`), so the registry stores `Arc<dyn QuotaFetcher>`.
#[async_trait]
pub trait QuotaFetcher: Send + Sync + std::fmt::Debug {
    /// A stable identifier, used in logs and in the `source` field of the quota it produces.
    fn id(&self) -> &'static str;

    /// Whether this fetcher should serve `account`.
    ///
    /// Usually an exact provider-id match; a dialect fetcher checks `dialect`; the fallback returns
    /// `true` for anything, which is safe because it is only consulted after the provider tier (by
    /// id and by claimed host) and the dialect tier have both had their say.
    /// `account` is available so a fetcher can recognise an operator-declared endpoint.
    fn supports(&self, dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool;

    /// Whether this fetcher recognises a provider by the host its configured base URL points at.
    ///
    /// `supports` answers "am I the reader written for this provider" from a provider id and a wire
    /// dialect, and the operator chooses both. Nothing stops an operator from calling their Command
    /// Code connection `commandcode` — an id no fetcher was registered under — and routing it over
    /// the generic `open-ai` dialect, and a reader that only ever looks at those two names then
    /// misses a provider that *does* report quota, which is how a working integration disappears
    /// from the panel. The vendor's host is not operator-chosen, so a fetcher that knows its
    /// vendor's host says so here and is consulted for a provider no exact id claimed (see the
    /// module docs for where that sits in the precedence order).
    ///
    /// `host` is already parsed and normalised by the registry: the scheme, any userinfo, the port,
    /// the path and the query are gone, IPv6 brackets are stripped, and the value is lower-cased,
    /// with any trailing dots removed ([`base_url_host`]). Match it **exactly**, or through an
    /// explicit rule the implementation documents in words: a suffix test against the whole value
    /// lets a stranger's hostname (`api.commandcode.ai.example.test`) claim the vendor.
    ///
    /// The default is `false`, so a fetcher opts in and every existing reader keeps the precedence
    /// it had before this method existed.
    fn claims_host(&self, _host: &str) -> bool {
        false
    }

    /// Read the quota, or fail.
    ///
    /// An unreachable or unrecognised upstream is an `Err`, never a fabricated `Ok(UsageQuota)`:
    /// a made-up `0/0` renders as an exhausted account and an operator would act on it.
    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota>;
}

/// Which tier a fetcher is registered in — that is, how specific its claim is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum QuotaTier {
    /// Claims one exact provider id.
    Provider,
    /// Claims a whole wire dialect.
    Dialect,
    /// Claims anything left over (the generic OpenAI-compatible reader).
    Fallback,
}

/// The host named by a configured base URL, or `None` when the value names no host.
///
/// This is what hands [`QuotaFetcher::claims_host`] its argument. It exists because the host is the
/// one part of a provider's configuration an operator does not invent: the provider id and the
/// dialect are chosen, and a fetcher that guards on those alone misses a vendor whose operator
/// picked a different name.
///
/// The parse is deliberately tolerant, because a base URL in a config file is typed by a person: the
/// scheme is optional (`api.commandcode.ai/v1` is as good as `https://api.commandcode.ai/v1`), and
/// userinfo, port, path, query and fragment are all dropped.
///
/// It is stricter than it looks about what comes back, and that is the point: the result is the
/// *host* and nothing else, lower-cased, with IPv6 brackets stripped (`[2001:db8::1]:20900` gives
/// `2001:db8::1`) and trailing dots removed (an FQDN root dot is not part of the name, so
/// `api.commandcode.ai.` and `api.commandcode.ai` are the same host). Nothing here does suffix or
/// wildcard matching — a claim is an equality test against this value, so `commandcode.ai.example.test`
/// and every other lookalike is simply a different host.
///
/// `None` for an empty or whitespace-only value and for a value with no host part at all (`https://`,
/// `https:///v1`). A malformed authority that still has characters in it (`a:b`) is returned as-is
/// rather than guessed at: it cannot equal a real host, so it claims nothing, which is the honest
/// outcome for a base URL that is not a URL.
pub fn base_url_host(base_url: &str) -> Option<String> {
    let trimmed = base_url.trim();
    // Look for `://` rather than splitting on the first `:`, so a bare `api.example.test:8443` is not
    // read as a URL whose scheme is `api.example.test`.
    let rest = match trimmed.find("://") {
        Some(index) => &trimmed[index + 3..],
        None => trimmed,
    };
    // The authority ends at the first `/`, `?` or `#`; the rest is the request, not the host.
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    // `user:password@host`: everything up to the last `@` is userinfo, and userinfo may itself carry
    // an `@` in a password, hence the last one.
    let authority = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    // An IPv6 literal keeps its own colons, so it is read between its brackets; every other form has
    // at most one colon and it introduces a port.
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

/// Provider id (and vendor host) → fetcher, with the precedence described in the module docs.
///
/// [`QuotaRegistry::with_generic_fallback`] (and therefore [`QuotaRegistry::default`]) starts with
/// the built-in [`GenericOpenAiCompat`] in the fallback tier, so a registry is usable before Phase C
/// registers anything. [`QuotaRegistry::empty`] has no fetchers at all, which is what a test that
/// wants to prove a lookup misses should build.
#[derive(Debug)]
pub struct QuotaRegistry {
    provider: Vec<Arc<dyn QuotaFetcher>>,
    dialect: Vec<Arc<dyn QuotaFetcher>>,
    fallback: Vec<Arc<dyn QuotaFetcher>>,
}

impl QuotaRegistry {
    /// A registry with no fetchers: every look-up misses.
    pub fn empty() -> Self {
        Self {
            provider: Vec::new(),
            dialect: Vec::new(),
            fallback: Vec::new(),
        }
    }

    /// A registry holding only the built-in generic fallback, ready for Phase C to extend.
    pub fn with_generic_fallback() -> Self {
        let mut registry = Self::empty();
        registry.register(QuotaTier::Fallback, Arc::new(GenericOpenAiCompat::new()));
        registry
    }

    /// Register one fetcher in one tier — **the single call Phase C's per-provider files need**.
    ///
    /// Registering a second fetcher with the same [`QuotaFetcher::id`] in the same tier is allowed
    /// (a test may want it) but logs a warning: both are asked, in order, so the earlier one wins
    /// for any account it claims.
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

    /// [`QuotaRegistry::register`] with [`QuotaTier::Provider`].
    pub fn register_provider(&mut self, fetcher: Arc<dyn QuotaFetcher>) {
        self.register(QuotaTier::Provider, fetcher);
    }

    /// [`QuotaRegistry::register`] with [`QuotaTier::Dialect`].
    pub fn register_dialect(&mut self, fetcher: Arc<dyn QuotaFetcher>) {
        self.register(QuotaTier::Dialect, fetcher);
    }

    /// Replace the whole fallback tier with one fetcher.
    ///
    /// This is how Phase C's fuller `openai_compat.rs` takes over from
    /// [`GenericOpenAiCompat`] without leaving the placeholder in the tier ahead of it.
    pub fn set_fallback(&mut self, fetcher: Arc<dyn QuotaFetcher>) {
        self.fallback = vec![fetcher];
    }

    /// The fetchers registered in one tier, in registration order.
    pub fn tier(&self, tier: QuotaTier) -> &[Arc<dyn QuotaFetcher>] {
        match tier {
            QuotaTier::Provider => &self.provider,
            QuotaTier::Dialect => &self.dialect,
            QuotaTier::Fallback => &self.fallback,
        }
    }

    fn tier_mut(&mut self, tier: QuotaTier) -> &mut Vec<Arc<dyn QuotaFetcher>> {
        match tier {
            QuotaTier::Provider => &mut self.provider,
            QuotaTier::Dialect => &mut self.dialect,
            QuotaTier::Fallback => &mut self.fallback,
        }
    }

    /// The fetcher that should serve this account.
    ///
    /// Precedence, and why it is that order (the module docs say the same thing at length):
    ///
    /// 1. an **exact provider id** in [`QuotaTier::Provider`] — an id an operator wrote on purpose
    ///    outranks everything else, so a proxy that happens to share a vendor's host cannot steal
    ///    the account from the reader that id names;
    /// 2. a **claimed host** in [`QuotaTier::Provider`] — [`QuotaFetcher::claims_host`] against
    ///    [`base_url_host`] of `base_url`, which is how a vendor is recognised when the operator
    ///    chose a different id and a generic dialect;
    /// 3. the **[`QuotaTier::Dialect`]** fetchers;
    /// 4. the **[`QuotaTier::Fallback`]** reader, which claims anything left.
    ///
    /// `base_url` is the provider's configured base URL, the one the relay sends inference to. Pass
    /// `None` when the caller genuinely has no base URL (a test, or a look-up that only asks about
    /// ids): a look-up with no base URL can only be answered by the other three steps, which is
    /// exactly the pre-host-claim behaviour. A base URL that is empty, `://`-mangled or otherwise
    /// hostless is treated as `None` rather than as an error — the panel must still be able to ask
    /// "would anyone claim this provider" about a configuration that is broken for other reasons.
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
        for tier in [QuotaTier::Dialect, QuotaTier::Fallback] {
            for fetcher in self.tier(tier) {
                if fetcher.supports(dialect, provider_id, account) {
                    return Some(Arc::clone(fetcher));
                }
            }
        }
        None
    }

    /// Every registered fetcher id, for diagnostics and the panel.
    pub fn ids(&self) -> Vec<&'static str> {
        [QuotaTier::Provider, QuotaTier::Dialect, QuotaTier::Fallback]
            .into_iter()
            .flat_map(|tier| self.tier(tier).iter().map(|fetcher| fetcher.id()))
            .collect()
    }

    /// Look up and fetch in one step, mapping "nothing claims this account" onto
    /// [`Error::NotFound`].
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

/// The registry the control plane uses: every built-in provider fetcher, in one place.
///
/// This is task C6's wiring. It is kept **separate** from [`QuotaRegistry::with_generic_fallback`]
/// (and therefore from `Default`) on purpose: that constructor is documented as the minimal,
/// placeholder-only seam that a test or an early caller can rely on, and folding the twelve Phase C
/// fetchers into it would make every `QuotaRegistry::default()` pull the whole provider list in.
/// A caller that wants the live registry asks for it explicitly:
///
/// ```ignore
/// let registry = Arc::new(mr_core::quota::registry::default_registry());
/// ```
///
/// All provider fetchers go in [`QuotaTier::Provider`], keyed by their exact `id`. No two of them
/// share one, which matters because [`QuotaRegistry::register`] only warns on a duplicate and lets
/// the earlier registration win.
///
/// That same tier also carries the **host claims**: a reader whose vendor is recognisable by the host
/// of the base URL overrides [`QuotaFetcher::claims_host`] and is consulted for a provider whose
/// configured id and dialect match nothing (`CommandCode` claiming `api.commandcode.ai` is the case
/// that made this necessary). A host claim must live in the provider tier, because that is the only
/// tier `lookup` asks it in: a dialect-tier claim would be a claim about a wire shape, which is what
/// `supports` already is.
///
/// The generic reader is installed with [`QuotaRegistry::set_fallback`], not registered *after* the
/// placeholder: [`GenericOpenAiCompat`] and [`openai_compat::OpenAiCompat`] both claim the id
/// `openai-compatible`, and `set_fallback` replaces the tier wholesale so the placeholder is gone
/// rather than sitting ahead of the fuller reader.
///
/// Each implemented provider reader is registered once; the operator-declared generic reader
/// remains the final fallback. `qwen-cloud-token-plan` is the quota reader's id and its exact
/// configured provider id, matching OmniRoute's personal Token Plan connection type.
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
    // Provider tier: one exact-provider fetcher per Phase C file that exports one. The order is
    // fixed so `ids()` (panel diagnostics) is stable; lookup does not depend on it.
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
    // Fallback tier: the fuller openai_compat reader replaces the built-in placeholder outright.
    registry.set_fallback(Arc::new(OpenAiCompat::new()));
    registry
}

/// The account field that declares where an operator-configured quota lives. Mirrors OmniRoute's
/// `providerSpecificData.quotaEndpoint`.
pub const QUOTA_ENDPOINT_KEY: &str = "quotaEndpoint";

/// The built-in OpenAI-compatible fallback: reads an endpoint the operator declared.
///
/// Deliberately small, and it is the *seam's* placeholder: it accepts `quotaEndpoint` as a URL
/// string or as an object `{ "url", "auth", "headers" }`, `GET`s it with the account credential,
/// and reads the two counts from the conventional key names (top level, or under `data`). Phase C's
/// `openai_compat.rs` ports OmniRoute's fuller version — operator-declared dot-paths for
/// `used`/`total`/`resetAt`, currency and plan labels — and installs itself with
/// [`QuotaRegistry::set_fallback`] or [`QuotaRegistry::register`].
///
/// It never invents a number: if either count is missing from the payload, the fetch fails with
/// [`Error::NotFound`] rather than reporting `0/0`, because `0/0` renders as an exhausted account.
#[derive(Debug, Clone, Copy, Default)]
pub struct GenericOpenAiCompat;

impl GenericOpenAiCompat {
    /// The fetcher id, also stamped onto the `source` field of what it returns.
    pub const ID: &str = "openai-compatible";

    /// A fallback reader with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// How the fallback authenticates to the declared endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    /// `Authorization: Bearer <credential>` — the default.
    Bearer,
    /// `x-api-key: <credential>`.
    ApiKey,
    /// No credential header at all.
    None,
}

/// The parsed `quotaEndpoint` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointSpec {
    url: String,
    auth: AuthMode,
    headers: Vec<(String, String)>,
}

/// Keys the fallback reads a consumed amount from.
const USED_KEYS: [&str; 4] = ["used", "used_tokens", "usage", "total_used"];
/// Keys the fallback reads a limit from.
const TOTAL_KEYS: [&str; 4] = ["total", "limit", "total_granted", "quota"];
/// Keys the fallback reads a reset instant from. Both spellings, because upstreams send both.
const RESET_KEYS: [&str; 6] = [
    "reset_at",
    "resetAt",
    "resets_at",
    "resetsAt",
    "renew_at",
    "renewAt",
];

impl EndpointSpec {
    /// Parse `quotaEndpoint`, or report that it is malformed. `Ok(None)` means it is not declared.
    ///
    /// Error messages never echo the declaration: a URL can carry a token in its query string.
    fn from_extra(extra: &BTreeMap<String, Value>) -> Result<Option<Self>> {
        let Some(declared) = extra.get(QUOTA_ENDPOINT_KEY) else {
            return Ok(None);
        };
        match declared {
            Value::String(url) => {
                let url = url.trim();
                if url.is_empty() {
                    return Err(Error::Config(format!(
                        "the account's `{QUOTA_ENDPOINT_KEY}` is an empty url"
                    )));
                }
                Ok(Some(Self {
                    url: url.to_owned(),
                    auth: AuthMode::Bearer,
                    headers: Vec::new(),
                }))
            }
            Value::Object(map) => {
                let url = map
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| {
                        Error::Config(format!(
                            "the account's `{QUOTA_ENDPOINT_KEY}` object needs a non-empty `url` string"
                        ))
                    })?;
                let auth = match map.get("auth").and_then(Value::as_str) {
                    None | Some("bearer") => AuthMode::Bearer,
                    Some("x-api-key") => AuthMode::ApiKey,
                    Some("none") => AuthMode::None,
                    Some(_) => {
                        return Err(Error::Config(format!(
                            "the account's `{QUOTA_ENDPOINT_KEY}` has an unknown `auth` (use `bearer`, `x-api-key` or `none`)"
                        )))
                    }
                };
                let headers = match map.get("headers") {
                    None => Vec::new(),
                    Some(Value::Object(headers)) => headers
                        .iter()
                        .map(|(name, value)| {
                            value
                                .as_str()
                                .map(|value| (name.clone(), value.to_owned()))
                        })
                        .collect::<Option<Vec<_>>>()
                        .ok_or_else(|| {
                            Error::Config(format!(
                                "the account's `{QUOTA_ENDPOINT_KEY}` has a `headers` entry that is not a string"
                            ))
                        })?,
                    Some(_) => {
                        return Err(Error::Config(format!(
                            "the account's `{QUOTA_ENDPOINT_KEY}` `headers` must be an object"
                        )))
                    }
                };
                Ok(Some(Self {
                    url: url.to_owned(),
                    auth,
                    headers,
                }))
            }
            _ => Err(Error::Config(format!(
                "the account's `{QUOTA_ENDPOINT_KEY}` must be a url string or an object with a `url`"
            ))),
        }
    }
}

#[async_trait]
impl QuotaFetcher for GenericOpenAiCompat {
    fn id(&self) -> &'static str {
        Self::ID
    }

    /// Always true: the fallback is the last tier, so claiming everything is what makes a provider
    /// with no dedicated fetcher still report honestly (it fails with a clear reason instead of
    /// silently reporting nothing).
    fn supports(&self, _dialect: Dialect, _provider_id: &str, _account: &QuotaAccount) -> bool {
        true
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let Some(spec) = EndpointSpec::from_extra(&ctx.account.extra)? else {
            return Err(Error::NotFound(format!(
                "provider {:?} has no dedicated quota fetcher and the account declares no `{QUOTA_ENDPOINT_KEY}`",
                ctx.provider_id
            )));
        };

        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty());
        let mut request = QuotaRequest::get(spec.url.clone());
        match spec.auth {
            AuthMode::Bearer => match credential {
                Some(credential) => request = request.bearer(credential.expose()),
                None => {
                    return Err(Error::Config(format!(
                        "the `{QUOTA_ENDPOINT_KEY}` for provider {:?} expects a bearer credential and the account has none",
                        ctx.provider_id
                    )))
                }
            },
            AuthMode::ApiKey => match credential {
                Some(credential) => {
                    request = request.header("x-api-key", credential.expose());
                }
                None => {
                    return Err(Error::Config(format!(
                        "the `{QUOTA_ENDPOINT_KEY}` for provider {:?} expects an API key and the account has none",
                        ctx.provider_id
                    )))
                }
            },
            AuthMode::None => {}
        }
        for (name, value) in &spec.headers {
            request = request.header(name.clone(), value.clone());
        }

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "provider {:?} answered {} at its quota endpoint",
                ctx.provider_id, response.status
            )));
        }
        let body = response.json()?;
        // `data` is the conventional envelope; anything else is read from the top level.
        let scope = match body.get("data") {
            Some(data @ Value::Object(_)) => data,
            _ => &body,
        };

        let used = number_at(scope, &USED_KEYS).ok_or_else(|| {
            Error::NotFound(format!(
                "the quota endpoint for provider {:?} reported no amount used (looked for {})",
                ctx.provider_id,
                USED_KEYS.join(", ")
            ))
        })?;
        let total = number_at(scope, &TOTAL_KEYS).ok_or_else(|| {
            Error::NotFound(format!(
                "the quota endpoint for provider {:?} reported no limit (looked for {})",
                ctx.provider_id,
                TOTAL_KEYS.join(", ")
            ))
        })?;
        let reset = RESET_KEYS
            .iter()
            .find_map(|key| scope.get(*key))
            .cloned()
            .unwrap_or(Value::Null);

        Ok(UsageQuota::from_usage(used, total, &reset).with_source(Self::ID))
    }
}

/// The first key present with a finite numeric value (a JSON number or a numeric string).
fn number_at(scope: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| match scope.get(*key)? {
        Value::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    })
}
