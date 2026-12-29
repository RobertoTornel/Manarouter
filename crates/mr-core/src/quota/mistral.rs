use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::published::mistral;
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher, QUOTA_ENDPOINT_KEY};
use crate::quota::types::UsageQuota;

pub const ID: &str = "mistral-vibe-api";

pub const PROBE_PATHS_KEY: &str = "quotaProbeMistralPaths";

pub const API_ORIGIN: &str = mistral::API;

pub const USAGE_PATHS: &[&str] = &[
    "/v1/billing/subscription",
    "/v1/billing/budget",
    "/v1/usage",
    "/v1/usage/current",
    "/v1/quotas",
    "/v1/limits",
    "/v1/billing/usage",
    "/v1/credits",
];

pub const SUBSCRIPTION_PATH: &str = "/v1/billing/subscription";
pub const BUDGET_PATH: &str = "/v1/billing/budget";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Default)]
pub struct Mistral;

impl Mistral {
    pub fn new() -> Self {
        Self
    }
}

fn candidate_paths(account: &QuotaAccount) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    if let Some(Value::Array(declared)) = account.extra.get(PROBE_PATHS_KEY) {
        for value in declared {
            if let Some(path) = value.as_str() {
                let path = path.trim();
                if path.is_empty() {
                    continue;
                }
                if path.starts_with("https://api.mistral.ai/") {
                    paths.push(path.to_owned());
                } else if path.starts_with('/') {
                    paths.push(format!("{}{}", API_ORIGIN, path));
                }
            }
        }
    }
    if paths.is_empty() {
        paths.extend(USAGE_PATHS.iter().map(|path| format!("{API_ORIGIN}{path}")));
    }
    paths
}

fn number(value: &Value) -> Option<f64> {
    crate::quota::http::to_number(Some(value))
}

fn field_number(record: &Value, keys: &[&str]) -> Option<f64> {
    let object = record.as_object()?;
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find_map(number)
}

fn field_string<'a>(record: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let object = record.as_object()?;
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find_map(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

struct Reading {
    used: Option<f64>,
    total: Option<f64>,
    remaining: Option<f64>,
    windows: Vec<(String, f64)>,
    reported_percent: Option<f64>,
    reset: Value,
    display_name: Option<String>,
}

fn reading_from(body: &Value) -> Option<Reading> {
    let root = body
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(body);

    let reported_percent = field_number(
        root,
        &[
            "usage_percent",
            "percent_used",
            "used_percent",
            "usage_percentage",
            "percent",
        ],
    )
    .filter(|percent| *percent >= 0.0 && *percent <= 100.0);

    let used = field_number(
        root,
        &["used", "used_tokens", "usage", "total_used", "spend"],
    );
    let total = field_number(root, &["total", "limit", "total_granted", "quota"]);
    let remaining = field_number(root, &["remaining", "remaining_credits", "balance"]);

    let mut windows: Vec<(String, f64)> = Vec::new();
    let buckets = root
        .get("rate_limits")
        .or_else(|| root.get("windows"))
        .and_then(Value::as_object);
    if let Some(buckets) = buckets {
        for (key, value) in buckets {
            let name = match key.as_str() {
                "day" | "daily" => "daily".to_owned(),
                "week" | "weekly" => "weekly".to_owned(),
                "month" | "monthly" => "monthly".to_owned(),
                other => other.to_owned(),
            };
            let percent = value
                .get("used_percent")
                .or_else(|| value.get("usage_percent"))
                .and_then(number)
                .filter(|percent| *percent >= 0.0 && *percent <= 100.0);
            if let Some(percent) = percent {
                windows.push((name, percent));
            }
        }
    }

    let reset = root
        .get("reset_at")
        .or_else(|| root.get("resetAt"))
        .or_else(|| root.get("resets_at"))
        .or_else(|| root.get("resets_in_seconds"))
        .or_else(|| root.get("billing_period_end"))
        .or_else(|| root.get("billingPeriodEnd"))
        .cloned()
        .unwrap_or(Value::Null);

    let display_name =
        field_string(root, &["plan_name", "plan_type", "plan", "tier"]).map(str::to_owned);

    if used.is_none()
        && total.is_none()
        && remaining.is_none()
        && reported_percent.is_none()
        && windows.is_empty()
    {
        return None;
    }
    Some(Reading {
        used,
        total,
        remaining,
        windows,
        reported_percent,
        reset,
        display_name,
    })
}

fn quota_from(reading: &Reading) -> Option<UsageQuota> {
    if let Some(percent) = reading.reported_percent {
        let mut quota = UsageQuota::from_usage(percent.clamp(0.0, 100.0), 100.0, &reading.reset)
            .with_source(ID);
        if let Some(name) = &reading.display_name {
            quota = quota.with_display_name(name.clone());
        }
        for (name, percent) in &reading.windows {
            quota = quota.with_detail(crate::quota::types::QuotaDetail {
                name: name.to_string(),
                used: *percent,
            });
        }
        return Some(quota);
    }

    let used = reading.used;
    let total = reading.total;
    let remaining = reading.remaining;
    match (used, total, remaining) {
        (Some(used), Some(total), _) => {
            let mut quota = UsageQuota::from_usage(used, total, &reading.reset).with_source(ID);
            if let Some(name) = &reading.display_name {
                quota = quota.with_display_name(name.clone());
            }
            Some(quota)
        }
        (Some(used), None, Some(remaining)) => {
            let mut quota =
                UsageQuota::from_usage(used, used + remaining, &reading.reset).with_source(ID);
            if let Some(name) = &reading.display_name {
                quota = quota.with_display_name(name.clone());
            }
            Some(quota)
        }
        _ => {
            let mut quota = UsageQuota::from_usage_unreported(
                used.unwrap_or(0.0),
                total.unwrap_or(0.0),
                &reading.reset,
            )
            .with_source(ID);
            if let Some(name) = &reading.display_name {
                quota = quota.with_display_name(name.clone());
            }
            if let Some(remaining) = remaining {
                quota = quota.with_detail(crate::quota::types::QuotaDetail {
                    name: "remaining".to_owned(),
                    used: remaining,
                });
            }
            for (name, percent) in &reading.windows {
                quota = quota.with_detail(crate::quota::types::QuotaDetail {
                    name: name.to_string(),
                    used: *percent,
                });
            }
            Some(quota)
        }
    }
}

fn mistral_oidc_tenant_key() -> &'static str {
    "oidc_tenant"
}

fn credential(ctx: &QuotaFetchContext) -> Result<&str> {
    ctx.credential
        .as_ref()
        .map(|credential| credential.expose())
        .filter(|credential| !credential.is_empty())
        .ok_or_else(|| {
            Error::Config(
                "mistral-vibe-api quota: the account has no platform API key to present".to_owned(),
            )
        })
}

#[async_trait]
impl QuotaFetcher for Mistral {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        dialect == Dialect::MistralVibeApi
            || provider_id.eq_ignore_ascii_case(ID)
            || provider_id.eq_ignore_ascii_case("mistral-vibe")
    }

    fn claims_host(&self, host: &str) -> bool {
        host == "api.mistral.ai"
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        match ctx.account.extra.get(QUOTA_ENDPOINT_KEY) {
            Some(Value::Object(declared)) => {
                if let Some(url) = declared
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                {
                    return self.fetch_declared(ctx, url).await;
                }
            }
            Some(Value::String(url)) => {
                let url = url.trim();
                if !url.is_empty() {
                    return self.fetch_declared(ctx, url).await;
                }
            }
            _ => {}
        }

        let credential = credential(ctx)?;
        let subscription = self
            .try_vendor_path(ctx, credential, &format!("{API_ORIGIN}{SUBSCRIPTION_PATH}"))
            .await;
        if matches!(&subscription, Err(error) if is_credential_error(error)) {
            return Err(Error::Config(
                "mistral-vibe-api quota: the platform refused the credential (check the sign-in key)"
                    .to_owned(),
            ));
        }
        let budget = self
            .try_vendor_path(ctx, credential, &format!("{API_ORIGIN}{BUDGET_PATH}"))
            .await;
        if let Some(quota) = combine_vendor(
            subscription.ok().flatten().as_ref(),
            budget.ok().flatten().as_ref(),
        ) {
            return Ok(quota);
        }

        let paths = candidate_paths(&ctx.account);
        let mut last_error: Option<Error> = None;
        for url in &paths {
            let request = QuotaRequest::get(url)
                .bearer(credential)
                .header("Accept", "application/json")
                .header("User-Agent", mistral::USER_AGENT)
                .timeout(REQUEST_TIMEOUT);
            let response = match ctx.http.request(request).await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if !response.is_success() {
                last_error = Some(Error::InvalidState(format!(
                    "mistral-vibe-api quota: candidate endpoint answered HTTP {}",
                    response.status
                )));
                continue;
            }
            let body = match response.json() {
                Ok(body) => body,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            if let Some(reading) = reading_from(&body) {
                if let Some(quota) = quota_from(&reading) {
                    return Ok(quota);
                }
            }
            last_error = Some(Error::NotFound(
                "mistral-vibe-api quota: candidate endpoint answered JSON with no quota facts"
                    .to_owned(),
            ));
        }
        Err(last_error.unwrap_or_else(|| {
            Error::NotFound(
                "mistral-vibe-api quota: the platform serves no usage surface this build can read"
                    .to_owned(),
            )
        }))
    }
}

fn is_credential_error(error: &Error) -> bool {
    matches!(error, Error::Config(_))
}

impl Mistral {
    async fn try_vendor_path(
        &self,
        ctx: &QuotaFetchContext,
        credential: &str,
        url: &str,
    ) -> Result<Option<Value>> {
        let mut request = QuotaRequest::get(url)
            .bearer(credential)
            .header("Accept", "application/json")
            .header("User-Agent", mistral::USER_AGENT)
            .timeout(REQUEST_TIMEOUT);
        if let Some(tenant) = ctx.account.extra.get(mistral_oidc_tenant_key()) {
            let org = tenant.get("organization_id").and_then(Value::as_str);
            let ws = tenant.get("workspace_id").and_then(Value::as_str);
            if let Some(org) = org {
                request = request.header("x-external-organization-id", org);
            }
            if let Some(ws) = ws {
                request = request.header("x-external-workspace-id", ws);
            }
        }
        let response = ctx.http.request(request).await?;
        match response.status {
            401 => Err(Error::Config(
                "mistral-vibe-api quota: the billing surface refused the credential (HTTP 401)"
                    .to_owned(),
            )),
            402..=404 => Ok(None),
            status if !(200..300).contains(&status) => Err(Error::InvalidState(format!(
                "mistral-vibe-api quota: the billing surface answered HTTP {status}"
            ))),
            _ => Ok(response.json().ok()),
        }
    }
}

fn combine_vendor(subscription: Option<&Value>, budget: Option<&Value>) -> Option<UsageQuota> {
    let payload = budget?;
    let vibe = payload.get("vibe_budget");
    let api = payload.get("api_budget");
    let plan = subscription
        .and_then(|sub| {
            sub.get("plan_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            vibe.and_then(|value| value.as_object())
                .and_then(|map| map.get("plan_name"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });

    let percent_of = |row: Option<&Value>| {
        row.and_then(|value| value.get("usage_percentage"))
            .and_then(number)
            .filter(|percent| *percent >= 0.0)
    };
    let vibe_percent = percent_of(vibe);
    let api_percent = percent_of(api);

    let (spend_row, percent) = match (vibe_percent, api_percent) {
        (Some(percent), _) => (vibe?, percent),
        (None, Some(api_percent)) => (api?, api_percent),
        (None, None) => return None,
    };
    let initial = spend_row.get("initial_budget").and_then(number);
    let total = initial.filter(|total| *total > 0.0).unwrap_or(100.0);
    let used = if initial.is_some() {
        percent / 100.0 * total
    } else {
        percent
    };
    let reset = spend_row
        .get("reset_at")
        .or_else(|| spend_row.get("payg_enabled"))
        .cloned()
        .unwrap_or(Value::Null);
    let mut quota = UsageQuota::from_usage(used, total, &reset).with_source(SUBSCRIPTION_PATH);
    if let Some(plan) = plan {
        quota = quota.with_display_name(plan);
    }
    let payg = spend_row
        .get("payg_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if payg {
        quota = quota.with_detail(crate::quota::types::QuotaDetail {
            name: "pay_as_you_go_enabled".to_owned(),
            used: 1.0,
        });
    }
    if let Some(vibe_percent) = vibe_percent {
        quota = quota.with_detail(crate::quota::types::QuotaDetail {
            name: "vibe_budget".to_owned(),
            used: vibe_percent,
        });
    }
    if let Some(api_percent) = api_percent {
        quota = quota.with_detail(crate::quota::types::QuotaDetail {
            name: "api_budget".to_owned(),
            used: api_percent,
        });
    }
    Some(quota)
}

impl Mistral {
    async fn fetch_declared(&self, ctx: &QuotaFetchContext, url: &str) -> Result<UsageQuota> {
        let credential = credential(ctx)?;
        let request = QuotaRequest::get(url)
            .bearer(credential)
            .header("Accept", "application/json")
            .header("User-Agent", mistral::USER_AGENT)
            .timeout(REQUEST_TIMEOUT);
        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "mistral-vibe-api quota: declared endpoint answered HTTP {}",
                response.status
            )));
        }
        let body = response.json()?;
        reading_from(&body)
            .as_ref()
            .and_then(quota_from)
            .ok_or_else(|| {
                Error::NotFound(
                    "mistral-vibe-api quota: declared endpoint answered JSON with no quota facts"
                        .to_owned(),
                )
            })
    }
}
