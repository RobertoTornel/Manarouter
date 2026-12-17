//! DeepSeek prepaid balance.
//!
//! Ported from OmniRoute's `open-sse/services/usage/deepseek.ts` (`getDeepseekUsage`) and
//! `open-sse/services/deepseekQuotaFetcher.ts` (`fetchDeepseekQuota`,
//! `parseDeepseekQuotaResponse`, `parseAllBalanceInfos`) — MIT, © 2026 diegosouzapw.
//!
//! `GET https://api.deepseek.com/user/balance` answers:
//!
//! ```json
//! {
//!   "is_available": true,
//!   "balance_infos": [
//!     { "currency": "USD", "total_balance": "10.00",
//!       "granted_balance": "0.00", "topped_up_balance": "10.00" }
//!   ]
//! }
//! ```
//!
//! The money values are **decimal strings**, and a parse failure is deliberately **not** a
//! silent `0` here (upstream's `toNumber(value, 0)` would be): a `0` balance renders as "out
//! of credit", which is a real operational claim, so an unreadable amount is an
//! [`Error::NotFound`] instead.
//!
//! # Why this is `unlimited`, not `0/0`
//!
//! DeepSeek is a **prepaid balance, not a windowed quota**: there is no cap the balance is
//! a fraction of, and no reset. The `used: 0 / total: 0` shape is the deliberate
//! "no cap applies" sentinel, which is exactly what [`UsageQuota::unlimited`] records
//! (`unlimited: true`, `fraction_reported: false`) — so this file uses that constructor and
//! **not** `from_usage`, whose normalisation would otherwise turn a real "no cap" into an
//! exhausted-looking `0/0`. For the same reason no [`crate::quota::window::WindowFamily`]
//! is ever derived here: there is no duration to classify.
//!
//! The ported [`UsageQuota`] has no per-entry map and no `currency` field (OmniRoute's type
//! carries both), so each upstream `balance_infos` entry becomes one `credits_<ccy>`
//! [`QuotaDetail`] row — the only numeric carrier the Rust shape has — and the "which
//! currency" answer lives in that row's name.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};

/// The balance endpoint, from `DEEPSEEK_CONFIG.baseUrl + balancePath`.
pub const BALANCE_URL: &str = "https://api.deepseek.com/user/balance";

/// The fetcher id, also stamped onto the `source` field of what it returns.
pub const SOURCE: &str = DeepSeek::ID;

/// DeepSeek's prepaid balance.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeepSeek;

impl DeepSeek {
    /// The fetcher id, and the provider id this fetcher claims.
    pub const ID: &str = "deepseek";

    /// A stateless fetcher; `Arc`-shared by the registry.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for DeepSeek {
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
                Error::Config("deepseek quota requires an account API key".to_owned())
            })?;

        let request = QuotaRequest::get(BALANCE_URL)
            .bearer(credential.expose())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json");
        let response: QuotaResponse = ctx.http.request(request).await?;

        if matches!(response.status, 401 | 403) {
            return Err(Error::Config(format!(
                "deepseek rejected the account credential (HTTP {})",
                response.status
            )));
        }
        if !response.is_success() {
            return Err(Error::NotFound(format!(
                "deepseek balance API error (HTTP {})",
                response.status
            )));
        }

        let body = response.json()?;
        let balances = parse_balances(&body)?;
        Ok(build_quota(&body, &balances))
    }
}

/// One parsed `balance_infos` entry.
#[derive(Debug, Clone, PartialEq)]
struct BalanceInfo {
    currency: String,
    total: f64,
    granted: f64,
    topped_up: f64,
}

/// Parse every `balance_infos` entry, failing rather than zeroing an unreadable amount.
fn parse_balances(body: &Value) -> Result<Vec<BalanceInfo>> {
    let infos = body
        .get("balance_infos")
        .and_then(Value::as_array)
        .filter(|infos| !infos.is_empty())
        .ok_or_else(|| Error::NotFound("deepseek returned no balance_infos entries".to_owned()))?;

    let mut balances = Vec::with_capacity(infos.len());
    for entry in infos {
        let currency = entry
            .get("currency")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|currency| !currency.is_empty())
            .ok_or_else(|| {
                Error::NotFound("deepseek balance_infos entry has no currency".to_owned())
            })?;
        balances.push(BalanceInfo {
            currency: currency.to_owned(),
            total: money(entry, "total_balance", currency)?,
            // `granted_balance`/`topped_up_balance` are optional in the payload; absent
            // means "not reported", which the detail rows leave at zero.
            granted: money(entry, "granted_balance", currency)?,
            topped_up: money(entry, "topped_up_balance", currency)?,
        });
    }
    Ok(balances)
}

/// One decimal-string money field. A missing `granted_balance`/`topped_up_balance` is fine
/// (the caller defaults it); a *present but unparsable* one is not.
// Not the shared `http::to_number`: DeepSeek must *fail* on a present-but-unparsable balance
// field, not silently treat it as absent, and absent fields default to `0.0` here.
fn money(entry: &Value, field: &str, currency: &str) -> Result<f64> {
    match entry.get(field) {
        None | Some(Value::Null) => Ok(0.0),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .ok_or_else(|| unreadable(field, currency)),
        Some(Value::String(text)) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .ok_or_else(|| unreadable(field, currency)),
        Some(_) => Err(unreadable(field, currency)),
    }
}

fn unreadable(field: &str, currency: &str) -> Error {
    // The value itself is never echoed: a balance is not a secret, but the rule keeps the
    // error text stable and free of operator data.
    Error::NotFound(format!(
        "deepseek balance field {field} is not a number for {currency}"
    ))
}

/// `parseDeepseekQuotaResponse` + `getDeepseekUsage`, flattened onto one [`UsageQuota`].
fn build_quota(body: &Value, balances: &[BalanceInfo]) -> UsageQuota {
    // `is_available ?? isAvailable`, and only a literal `false` is an insufficiency claim:
    // an absent field is not evidence of a problem.
    let available = body
        .get("is_available")
        .or_else(|| body.get("isAvailable"))
        .and_then(Value::as_bool);
    let has_positive_balance = balances.iter().any(|balance| balance.total > 0.0);
    let limit_reached = available == Some(false) || !has_positive_balance;

    let mut quota = UsageQuota::unlimited()
        .with_source(SOURCE)
        .with_display_name(if limit_reached {
            // Upstream's plan label for this exact state.
            "DeepSeek (Insufficient Balance)"
        } else {
            "DeepSeek"
        });

    // A single-currency balance names its unit; a multi-currency one has no single unit to
    // state, so `unit` stays absent and no consumer can compare the aggregate to dollars.
    let currencies: std::collections::BTreeSet<String> = balances
        .iter()
        .map(|balance| balance.currency.to_uppercase())
        .collect();
    if currencies.len() == 1 {
        quota = quota.with_unit(currencies.into_iter().next().unwrap_or_default());
    }
    for balance in balances {
        let currency = balance.currency.to_lowercase();
        quota = quota
            .with_detail(QuotaDetail {
                // The per-currency key upstream uses, e.g. `credits_usd`.
                name: format!("credits_{currency}"),
                used: balance.total,
            })
            .with_detail(QuotaDetail {
                name: format!("credits_{currency}_granted"),
                used: balance.granted,
            })
            .with_detail(QuotaDetail {
                name: format!("credits_{currency}_topped_up"),
                used: balance.topped_up,
            });
    }
    quota
}
