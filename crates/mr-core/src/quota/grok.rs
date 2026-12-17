//! xAI / Grok weekly credit pool, read through the OAuth connection.
//!
//! Ported from OmniRoute's `open-sse/services/usage/xaiOauth.ts`,
//! `open-sse/services/xaiOauthQuotaFetcher.ts` and the shared billing helper in
//! `open-sse/services/grokQuotaFetcher.ts` (MIT, © 2026 diegosouzapw).
//!
//! ```text
//! GET https://cli-chat-proxy.grok.com/v1/billing?format=credits
//! Authorization: Bearer <OAuth accessToken>
//! { "config": { "creditUsagePercent": 42.5, "currentPeriod": { "type": "WEEKLY", "end": "..." } } }
//! ```
//!
//! `creditUsagePercent` is **percent used** (0–100), matching grok.com's own Usage panel, so it
//! maps to `used` against `total = 100` — not to a remaining percentage. The window is the shared
//! weekly pool (`GROK_WINDOW_WEEKLY` upstream), hence [`WindowFamily::Weekly1w`] and the `weekly`
//! key.
//!
//! # Two deliberate limits
//!
//! * **Plain `xai` is never claimed.** With a plain API key there is no quota endpoint at all —
//!   upstream self-tracks token totals in its own store instead of asking xAI. This fetcher
//!   therefore claims only the OAuth ids `xai-oauth` and `xao`; claiming `xai` would make [the
//!   registry] send an API key to a billing endpoint that would answer 401.
//! * **No local credentials file.** The `grok-cli` / `grok-web` path reads OIDC tokens from
//!   `~/.grok/auth.json` (`GROK_AUTH_PATH` override upstream). That file read is intentionally not
//!   implemented here: a quota fetcher must not read a user's home directory, and keeping it out
//!   means no test can ever be tempted to touch it. The OAuth access token handed to
//!   [`Grok::fetch`] as the account credential is the only authentication used.
//!
//! # Reset instant
//!
//! Upstream never pins whether `currentPeriod.end` is seconds or milliseconds, and it is serialised
//! as either a number or an ISO-8601 string depending on the deployment. Rather than guessing, the
//! value is passed straight to [`UsageQuota::from_usage`], whose [`crate::quota::types::parse_reset_time`]
//! applies the documented `< 1e12 ⇒ seconds` rule to numbers and parses RFC 3339 / HTTP-date
//! strings. That is the heuristic this file relies on; a shape it cannot parse yields `reset_at =
//! None` rather than an invented instant.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{UsageQuota, WindowFamily};

/// Fetcher id, stamped onto [`UsageQuota::source`].
pub const ID: &str = "xai-oauth";

/// Provider ids this fetcher answers for. Public alias `xao` included, plain `xai` deliberately not.
pub const XAI_OAUTH_PROVIDER_IDS: [&str; 2] = ["xai-oauth", "xao"];

/// The shared weekly credit-pool endpoint.
pub const BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";

/// The upstream's key for the single window (`GROK_WINDOW_WEEKLY`).
pub const WINDOW_KEY: &str = "weekly";

/// The family a Grok pool belongs to: one week.
pub const WINDOW_FAMILY: WindowFamily = WindowFamily::Weekly1w;

/// The xAI OAuth (Grok) weekly-quota fetcher.
#[derive(Debug, Clone, Copy, Default)]
pub struct Grok;

impl Grok {
    /// A fetcher with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// Map a billing payload to the single weekly quota.
///
/// Pure, so it is tested against captured JSON with no socket. A payload with no
/// `config.creditUsagePercent` is [`Error::NotFound`]: reporting zero-used would tell an operator a
/// quota is full when the upstream never said so.
pub fn parse_billing(body: &Value) -> Result<UsageQuota> {
    let config = body
        .get("config")
        .ok_or_else(|| Error::NotFound("grok billing response has no `config` object".into()))?;

    let percent = to_number(
        config
            .get("creditUsagePercent")
            .or_else(|| config.get("credit_usage_percent")),
    )
    .ok_or_else(|| {
        Error::NotFound(
            "grok billing response has no numeric `creditUsagePercent`; refusing to report 0 used"
                .into(),
        )
    })?;
    if !percent.is_finite() {
        return Err(Error::InvalidState(
            "grok billing response has a non-finite `creditUsagePercent`".into(),
        ));
    }

    // `creditUsagePercent` is percent used. Clamp into 0..=100 and round to a whole percent,
    // exactly as the shared billing helper does before it presents the weekly pool.
    let used = percent.clamp(0.0, 100.0).round();

    // Either form: a number in seconds or milliseconds, or an ISO-8601 string.
    let reset = config
        .get("currentPeriod")
        .and_then(|period| period.get("end"))
        .or_else(|| config.get("billingPeriodEnd"))
        .cloned()
        .unwrap_or(Value::Null);

    Ok(UsageQuota::from_usage(used, 100.0, &reset)
        .with_source(ID)
        .with_display_name("Grok weekly credits"))
}

#[async_trait]
impl QuotaFetcher for Grok {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        // Plain `xai` is self-tracked upstream: there is no billing endpoint for an API key.
        XAI_OAUTH_PROVIDER_IDS.contains(&provider_id)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "provider {:?} has no OAuth access token; the Grok billing endpoint needs one \
                     (there is no API-key quota endpoint)",
                    ctx.provider_id
                ))
            })?;

        let request = QuotaRequest::get(BILLING_URL)
            .bearer(credential.expose())
            .header("Accept", "application/json");
        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "grok billing endpoint returned HTTP {}",
                response.status
            )));
        }
        parse_billing(&response.json()?)
    }
}
