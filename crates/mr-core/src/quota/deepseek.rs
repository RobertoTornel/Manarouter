use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};

pub const BALANCE_URL: &str = "https://api.deepseek.com/user/balance";

pub const SOURCE: &str = DeepSeek::ID;

#[derive(Debug, Clone, Copy, Default)]
pub struct DeepSeek;

impl DeepSeek {
    pub const ID: &str = "deepseek";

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

#[derive(Debug, Clone, PartialEq)]
struct BalanceInfo {
    currency: String,
    total: f64,
    granted: f64,
    topped_up: f64,
}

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
            granted: money(entry, "granted_balance", currency)?,
            topped_up: money(entry, "topped_up_balance", currency)?,
        });
    }
    Ok(balances)
}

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
    Error::NotFound(format!(
        "deepseek balance field {field} is not a number for {currency}"
    ))
}

fn build_quota(body: &Value, balances: &[BalanceInfo]) -> UsageQuota {
    let available = body
        .get("is_available")
        .or_else(|| body.get("isAvailable"))
        .and_then(Value::as_bool);
    let has_positive_balance = balances.iter().any(|balance| balance.total > 0.0);
    let limit_reached = available == Some(false) || !has_positive_balance;

    let mut quota = UsageQuota::unlimited()
        .with_source(SOURCE)
        .with_display_name(if limit_reached {
            "DeepSeek (Insufficient Balance)"
        } else {
            "DeepSeek"
        });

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
