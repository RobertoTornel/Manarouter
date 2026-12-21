//! OpenRouter credit-pool and per-key USD limit usage.
//!
//! Ported from OmniRoute's `open-sse/services/usage/openrouter.ts`
//! (`buildCreditsQuota`) and `open-sse/services/openrouterQuotaFetcher.ts`
//! (`fetchOpenrouterQuota`, `parseOpenrouterKeyResponse`,
//! `parseOpenrouterCreditsResponse`) — MIT, © 2026 diegosouzapw.
//!
//! OpenRouter exposes two documented monitoring endpoints
//! (<https://openrouter.ai/docs/api/reference/limits>):
//!
//! * `GET /api/v1/key` -> `data.{limit, limit_remaining, limit_reset, usage, usage_daily,
//!   usage_weekly, usage_monthly, is_free_tier, byok_usage, include_byok_in_limit}`.
//!   `limit`/`limit_remaining` are a **per-key USD cap**; `null` means no cap was set.
//! * `GET /api/v1/credits` -> `data.{total_credits, total_usage}`, the account-level pool.
//!
//! **This provider has no 5h/1w/30d window and this file deliberately does not synthesise
//! one.** OpenRouter is credit-based, not subscription-based: the quota is a USD pool
//! (`total_credits - total_usage`) optionally capped flat by a per-key limit. Running it
//! through [`crate::quota::window::WindowFamily`] would invent a rolling family the
//! upstream never reported, which is exactly the lie the module docs warn about — so
//! `WindowFamily` is not referenced here at all. This is the deliberate exception in this
//! file.
//!
//! A *locally tracked* `:free` daily/RPM window is layered on top of this upstream by
//! OmniRoute's `openrouterFreeWindow.ts`; that is client-side bookkeeping, not an upstream
//! API, and is intentionally **not** ported here.
//!
//! Graceful degradation, as upstream: `/credits` is a best-effort secondary signal, so a
//! `/key` failure that is *not* an auth rejection degrades to a credits-only quota rather
//! than discarding a real balance. An auth rejection (401/403) on either endpoint, or two
//! unusable payloads, is an [`Error::Config`]/[`Error::NotFound`] — never a fabricated
//! `Ok(0/0)`, which an operator would read as an exhausted account.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};

/// `GET` the per-key cap and usage counters.
pub const KEY_URL: &str = "https://openrouter.ai/api/v1/key";
/// `GET` the account-level credit pool.
pub const CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";

/// The fetcher id, also stamped onto the `source` field of what it returns.
pub const SOURCE: &str = OpenRouter::ID;

/// How the USD unit is carried: [`UsageQuota::unit`] is what code compares, and the
/// operator-facing `display_name` repeats it so a person reading a quota chip sees dollars.
const USD: &str = "USD";

/// OpenRouter's per-key limit and account credit pool.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouter;

impl OpenRouter {
    /// The fetcher id, and the provider id this fetcher claims.
    pub const ID: &str = "openrouter";

    /// A stateless fetcher; `Arc`-shared by the registry.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for OpenRouter {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == Self::ID
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config("openrouter quota requires an account API key".to_owned())
            })?;
        let token = credential.expose();

        let key = match send(ctx, KEY_URL, token).await? {
            Some(response) if is_auth_rejection(&response) => {
                return Err(auth_rejected("openrouter", &response));
            }
            Some(response) if response.is_success() => response
                .json()
                .ok()
                .and_then(|body| parse_key_response(&body)),
            // A transient/key-endpoint failure degrades to the credits-only read below.
            _ => None,
        };

        let credits = match send(ctx, CREDITS_URL, token).await? {
            Some(response) if is_auth_rejection(&response) => {
                return Err(auth_rejected("openrouter", &response));
            }
            Some(response) if response.is_success() => response
                .json()
                .ok()
                .and_then(|body| parse_credits_response(&body)),
            _ => None,
        };

        if key.is_none() && credits.is_none() {
            return Err(Error::NotFound(
                "openrouter returned neither a usable /key nor /credits payload".to_owned(),
            ));
        }

        Ok(build_quota(key.as_ref(), credits.as_ref()))
    }
}

/// The `/key` fields this fetcher reads. `limit` stays `Option` because `null` is the
/// meaningful "no per-key cap was set" state, not a zero.
#[derive(Debug, Clone, PartialEq)]
struct KeyFields {
    limit: Option<f64>,
    limit_remaining: Option<f64>,
    /// Raw, so [`UsageQuota::from_usage`] can apply the shared reset parser: `null` means
    /// the cap never resets and stays `None`.
    limit_reset: Value,
    usage: f64,
    usage_daily: f64,
    usage_weekly: f64,
    usage_monthly: f64,
    is_free_tier: bool,
    byok_usage: Option<f64>,
    include_byok_in_limit: bool,
}

impl KeyFields {
    /// The per-bucket counters upstream parses but never turns into windows. Carried as
    /// detail rows so the numbers reach the panel without inventing a window family.
    fn details(&self) -> Vec<QuotaDetail> {
        let mut details = vec![
            QuotaDetail {
                name: "usage".to_owned(),
                used: self.usage,
            },
            QuotaDetail {
                name: "usage_daily".to_owned(),
                used: self.usage_daily,
            },
            QuotaDetail {
                name: "usage_weekly".to_owned(),
                used: self.usage_weekly,
            },
            QuotaDetail {
                name: "usage_monthly".to_owned(),
                used: self.usage_monthly,
            },
        ];
        if let Some(byok) = self.byok_usage {
            details.push(QuotaDetail {
                name: "byok_usage".to_owned(),
                used: byok,
            });
        }
        details
    }
}

/// The `/credits` fields this fetcher reads.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CreditsFields {
    total_credits: f64,
    total_usage: f64,
}

/// `parseOpenrouterKeyResponse`: `None` for a payload with no recognisable `data` object.
fn parse_key_response(body: &Value) -> Option<KeyFields> {
    let inner = body.get("data").unwrap_or(body);
    if !inner.is_object() || inner.as_object().is_none_or(|fields| fields.is_empty()) {
        return None;
    }
    Some(KeyFields {
        limit: to_number(inner.get("limit")),
        limit_remaining: to_number(inner.get("limit_remaining")),
        limit_reset: inner.get("limit_reset").cloned().unwrap_or(Value::Null),
        usage: to_number(inner.get("usage")).unwrap_or(0.0),
        usage_daily: to_number(inner.get("usage_daily")).unwrap_or(0.0),
        usage_weekly: to_number(inner.get("usage_weekly")).unwrap_or(0.0),
        usage_monthly: to_number(inner.get("usage_monthly")).unwrap_or(0.0),
        is_free_tier: inner.get("is_free_tier") == Some(&Value::Bool(true)),
        byok_usage: to_number(inner.get("byok_usage")),
        include_byok_in_limit: inner.get("include_byok_in_limit") == Some(&Value::Bool(true)),
    })
}

/// `parseOpenrouterCreditsResponse`: absent or non-numeric fields stay `None` so a
/// half-populated payload cannot masquerade as `$0`.
fn parse_credits_response(body: &Value) -> Option<CreditsFields> {
    let inner = body.get("data").unwrap_or(body);
    Some(CreditsFields {
        total_credits: to_number(inner.get("total_credits"))?,
        total_usage: to_number(inner.get("total_usage"))?,
    })
}

/// `buildCreditsQuota` + `buildQuotaFromParts`, flattened onto one [`UsageQuota`].
///
/// `key`/`credits` are the two payloads, either of which may be absent. The caller has
/// already rejected the case where both are absent.
fn build_quota(key: Option<&KeyFields>, credits: Option<&CreditsFields>) -> UsageQuota {
    let has_key_limit = key.is_some_and(|fields| fields.limit.is_some());
    // `creditBalance` upstream: a per-key remaining beats the account pool.
    let credit_balance = key
        .and_then(|fields| fields.limit_remaining)
        .or_else(|| credits.map(|credits| credits.total_credits - credits.total_usage));
    let has_positive_pool =
        credit_balance.is_some_and(|balance| balance.is_finite() && balance > 0.0);
    let total_credits = credits
        .map(|credits| credits.total_credits)
        .filter(|total| total.is_finite() && *total > 0.0);

    if has_key_limit {
        let fields = key.expect("has_key_limit implies a key payload");
        let limit = fields.limit.expect("has_key_limit implies a limit");
        // `limit - (limitRemaining ?? limit)` exactly as `buildCreditsQuota`.
        let remaining = fields.limit_remaining.unwrap_or(limit);
        let used = limit - remaining;
        let mut quota = UsageQuota::from_usage(used, limit, &fields.limit_reset)
            .with_source(SOURCE)
            .with_display_name(format!("OpenRouter Key Limit ({USD})"))
            .with_unit(USD);
        for detail in fields.details() {
            quota = quota.with_detail(detail);
        }
        return quota;
    }

    // A known account pool stays measurable after its balance runs out.
    let mut quota = if !has_positive_pool && total_credits.is_none() {
        UsageQuota::unlimited()
            .with_source(SOURCE)
            .with_display_name(format!("OpenRouter Credits ({USD}, no limit)"))
            .with_unit(USD)
    } else {
        let balance = credit_balance.unwrap_or_default();
        let total = total_credits.unwrap_or(balance);
        let used = (total - balance).max(0.0);
        let reset = key
            .map(|fields| fields.limit_reset.clone())
            .unwrap_or(Value::Null);
        // When `total` falls back to the bare balance there is no pool total to divide by;
        // the fraction is still derived from the balance itself (100% of what is known).
        UsageQuota::from_usage(used, total, &reset)
            .with_source(SOURCE)
            .with_display_name(format!("OpenRouter Credits ({USD})"))
            .with_unit(USD)
    };
    if let Some(fields) = key {
        for detail in fields.details() {
            quota = quota.with_detail(detail);
        }
    }
    quota
}

/// One authenticated `GET` with `Accept: application/json`.
async fn send(ctx: &QuotaFetchContext, url: &str, token: &str) -> Result<Option<QuotaResponse>> {
    let request = QuotaRequest::get(url)
        .bearer(token)
        .header("Accept", "application/json");
    // A transient failure degrades to the other endpoint instead of discarding its
    // payload; anything else (a credential that cannot form a header) is surfaced.
    match ctx.http.request(request).await {
        Ok(response) => Ok(Some(response)),
        Err(Error::Io(_)) => Ok(None),
        Err(error) => Err(error),
    }
}

fn is_auth_rejection(response: &QuotaResponse) -> bool {
    matches!(response.status, 401 | 403)
}

fn auth_rejected(provider: &str, response: &QuotaResponse) -> Error {
    // The status only: a response body is upstream text, but the credential never enters it.
    Error::Config(format!(
        "{provider} rejected the account credential (HTTP {})",
        response.status
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_depleted_account_pool_still_has_a_limit() {
        let quota = build_quota(
            None,
            Some(&CreditsFields {
                total_credits: 25.0,
                total_usage: 26.0,
            }),
        );
        assert!(!quota.unlimited);
        assert_eq!(quota.total, 25.0);
        assert_eq!(quota.remaining, 0.0);
    }
}
