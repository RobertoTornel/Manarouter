use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};

pub const KEY_URL: &str = "https://openrouter.ai/api/v1/key";
pub const CREDITS_URL: &str = "https://openrouter.ai/api/v1/credits";

pub const SOURCE: &str = OpenRouter::ID;

const USD: &str = "USD";

#[derive(Debug, Clone, Copy, Default)]
pub struct OpenRouter;

impl OpenRouter {
    pub const ID: &str = "openrouter";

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

#[derive(Debug, Clone, PartialEq)]
struct KeyFields {
    limit: Option<f64>,
    limit_remaining: Option<f64>,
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

#[derive(Debug, Clone, Copy, PartialEq)]
struct CreditsFields {
    total_credits: f64,
    total_usage: f64,
}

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

fn parse_credits_response(body: &Value) -> Option<CreditsFields> {
    let inner = body.get("data").unwrap_or(body);
    Some(CreditsFields {
        total_credits: to_number(inner.get("total_credits"))?,
        total_usage: to_number(inner.get("total_usage"))?,
    })
}

fn build_quota(key: Option<&KeyFields>, credits: Option<&CreditsFields>) -> UsageQuota {
    let has_key_limit = key.is_some_and(|fields| fields.limit.is_some());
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

async fn send(ctx: &QuotaFetchContext, url: &str, token: &str) -> Result<Option<QuotaResponse>> {
    let request = QuotaRequest::get(url)
        .bearer(token)
        .header("Accept", "application/json");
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
