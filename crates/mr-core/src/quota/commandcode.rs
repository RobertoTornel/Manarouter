use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

pub const API_BASE_ENV: &str = "COMMANDCODE_API_URL";

pub const DEFAULT_API_BASE: &str = "https://api.commandcode.ai";

pub const API_HOST: &str = "api.commandcode.ai";

pub const ORG_ID_KEY: &str = "orgId";

const LEGACY_PROVIDER_ID: &str = "command-code";

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

const FIVE_HOUR_SECONDS: u64 = 5 * 3600;
const WEEKLY_SECONDS: u64 = 7 * 24 * 3600;

const PLAN_LABELS: [(&str, &str); 6] = [
    ("individual-goat", "Command Code · GOAT"),
    ("individual-go", "Command Code · Go"),
    ("individual-pro", "Command Code · Pro"),
    ("individual-max-10x", "Command Code · Max 10×"),
    ("individual-max-20x", "Command Code · Max 20×"),
    ("team-pro", "Command Code · Team Pro"),
];

#[derive(Debug, Clone, Copy, Default)]
pub struct CommandCode;

impl CommandCode {
    pub const ID: &str = "command-code-go";

    pub const DEFAULT_API_BASE: &str = DEFAULT_API_BASE;

    pub const API_HOST: &str = API_HOST;

    pub const ORG_ID_KEY: &str = ORG_ID_KEY;

    pub fn new() -> Self {
        Self
    }
}

pub fn api_base() -> String {
    resolve_api_base(std::env::var(API_BASE_ENV).ok().as_deref())
}

fn resolve_api_base(override_value: Option<&str>) -> String {
    override_value
        .map(str::trim)
        .map(|value| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE)
        .to_owned()
}

pub fn parse_windows(body: &Value) -> Vec<QuotaWindow> {
    let Some(limits) = body.get("windowLimits") else {
        return Vec::new();
    };
    if !limits.is_object() {
        return Vec::new();
    }

    let declared = [
        ("five_hour", "fiveHour", FIVE_HOUR_SECONDS, "5-hour window"),
        ("weekly", "weekly", WEEKLY_SECONDS, "Weekly window"),
    ];

    let mut windows = Vec::new();
    for (key, field, seconds, display_name) in declared {
        let Some(window) = limits.get(field) else {
            continue;
        };
        let cap = number(window.get("cap")).unwrap_or(0.0);
        if cap.is_nan() || cap <= 0.0 {
            continue;
        }
        let used = number(window.get("used")).unwrap_or(0.0);
        let reset = window.get("resetAt").cloned().unwrap_or(Value::Null);
        let quota = UsageQuota::from_usage(used, cap, &reset).with_display_name(display_name);
        windows.push(
            QuotaWindow::from_quota(WindowFamily::from_seconds(seconds), &quota).with_key(key),
        );
    }
    windows
}

fn window_quota(window: &QuotaWindow) -> UsageQuota {
    let reset = window.reset_at;
    let quota = if window.fraction_reported {
        UsageQuota::from_counts(window.used, window.total, reset)
    } else {
        UsageQuota::from_counts_unreported(window.used, window.total, reset)
    };
    match window.unit.clone() {
        Some(unit) => quota.with_unit(unit),
        None => quota,
    }
}

fn credit_budget(body: &Value, period_used: f64, period_end: Option<&Value>) -> Option<UsageQuota> {
    let credits = body.get("credits")?;
    if !credits.is_object() {
        return None;
    }
    let period_used = if period_used.is_finite() && period_used >= 0.0 {
        period_used
    } else {
        0.0
    };
    let remaining = credit_remaining(credits);
    let reset = period_end.cloned().unwrap_or(Value::Null);
    Some(
        UsageQuota::from_usage(period_used, period_used + remaining, &reset)
            .with_display_name("Credits"),
    )
}

fn credit_remaining(credits: &Value) -> f64 {
    ["monthlyCredits", "purchasedCredits", "freeCredits"]
        .iter()
        .map(|key| number(credits.get(*key)).unwrap_or(0.0).max(0.0))
        .sum()
}

fn number(value: Option<&Value>) -> Option<f64> {
    crate::quota::http::to_number(value)
}

fn request(url: String, credential: &str) -> QuotaRequest {
    QuotaRequest::get(url)
        .bearer(credential)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .timeout(FETCH_TIMEOUT)
}

fn url_with(base: &str, path: &str, org: Option<&str>, extra: Option<(&str, &str)>) -> String {
    let mut url = format!("{}{path}", base.trim_end_matches('/'));
    let mut separator = '?';
    if let Some(org) = org {
        url.push(separator);
        separator = '&';
        url.push_str("orgId=");
        url.push_str(&encode_query(org));
    }
    if let Some((key, value)) = extra {
        url.push(separator);
        url.push_str(key);
        url.push('=');
        url.push_str(&encode_query(value));
    }
    url
}

fn encode_query(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char)
            }
            _ => {
                let high = char::from_digit(u32::from(byte >> 4), 16).unwrap_or('0');
                let low = char::from_digit(u32::from(byte & 0x0f), 16).unwrap_or('0');
                encoded.push('%');
                encoded.push(high.to_ascii_uppercase());
                encoded.push(low.to_ascii_uppercase());
            }
        }
    }
    encoded
}

async fn whoami_org(
    ctx: &QuotaFetchContext,
    base: &str,
    credential: &str,
) -> Result<Option<String>> {
    let url = url_with(base, "/alpha/whoami", None, None);
    let response = ctx.http.request(request(url, credential)).await?;
    if matches!(response.status, 401 | 403) {
        return Err(Error::InvalidState(format!(
            "provider {:?} rejected the Command Code API key (HTTP {}) while reading /alpha/whoami",
            ctx.provider_id, response.status
        )));
    }
    if !response.is_success() {
        return Ok(None);
    }
    let Ok(body) = response.json() else {
        return Ok(None);
    };
    Ok(body
        .get("org")
        .and_then(|org| org.get("id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_owned))
}

struct Period {
    plan_id: Option<String>,
    since: Option<String>,
    end: Option<Value>,
}

async fn subscriptions(
    ctx: &QuotaFetchContext,
    base: &str,
    credential: &str,
    org: Option<&str>,
) -> Option<Period> {
    let url = url_with(base, "/alpha/billing/subscriptions", org, None);
    let response = ctx.http.request(request(url, credential)).await.ok()?;
    if !response.is_success() {
        return None;
    }
    let body = response.json().ok()?;
    let data = body.get("data")?;
    Some(Period {
        plan_id: data
            .get("planId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned),
        since: data
            .get("currentPeriodStart")
            .and_then(Value::as_str)
            .map(str::to_owned),
        end: data.get("currentPeriodEnd").cloned(),
    })
}

async fn usage_summary(
    ctx: &QuotaFetchContext,
    base: &str,
    credential: &str,
    org: Option<&str>,
    since: Option<&str>,
) -> f64 {
    let url = url_with(
        base,
        "/alpha/usage/summary",
        org,
        since.map(|since| ("since", since)),
    );
    let Ok(response) = ctx.http.request(request(url, credential)).await else {
        return 0.0;
    };
    if !response.is_success() {
        return 0.0;
    }
    let Ok(body) = response.json() else {
        return 0.0;
    };
    let cost = number(body.get("totalCost")).filter(|cost| *cost >= 0.0);
    cost.or_else(|| number(body.get("totalMonthlyCredits")).filter(|cost| *cost >= 0.0))
        .unwrap_or(0.0)
}

fn humanize_plan_id(plan_id: &str) -> String {
    if let Some((_, label)) = PLAN_LABELS.iter().find(|(id, _)| *id == plan_id) {
        return (*label).to_owned();
    }
    let stripped = plan_id
        .strip_prefix("individual-")
        .map(str::to_owned)
        .unwrap_or_else(|| plan_id.to_owned());
    let stripped = match stripped.strip_prefix("team-") {
        Some(rest) => format!("Team {rest}"),
        None => stripped,
    };
    let title = stripped
        .split('-')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if title.is_empty() {
        format!("Command Code · {plan_id}")
    } else {
        format!("Command Code · {title}")
    }
}

#[async_trait]
impl QuotaFetcher for CommandCode {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == Self::ID || provider_id == LEGACY_PROVIDER_ID || provider_id == "commandcode"
    }

    fn claims_host(&self, host: &str) -> bool {
        host == API_HOST
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "provider {:?} has no Command Code credential to read usage with",
                    ctx.provider_id
                ))
            })?;
        let credential = credential.expose();
        let base = api_base();

        let declared_org = ctx
            .account
            .extra
            .get(ORG_ID_KEY)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|org| !org.is_empty())
            .map(str::to_owned);
        let org = match declared_org {
            Some(org) => Some(org),
            None => whoami_org(ctx, &base, credential).await?,
        };

        let url = url_with(&base, "/alpha/billing/credits", org.as_deref(), None);
        let response = ctx.http.request(request(url, credential)).await?;
        if matches!(response.status, 401 | 403) {
            return Err(Error::InvalidState(format!(
                "provider {:?} rejected the Command Code API key (HTTP {}) at /alpha/billing/credits",
                ctx.provider_id, response.status
            )));
        }
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "provider {:?} answered {} at /alpha/billing/credits",
                ctx.provider_id, response.status
            )));
        }
        let body = response.json()?;

        let period = subscriptions(ctx, &base, credential, org.as_deref()).await;
        let period_used = usage_summary(
            ctx,
            &base,
            credential,
            org.as_deref(),
            period.as_ref().and_then(|period| period.since.as_deref()),
        )
        .await;

        let windows = parse_windows(&body);
        let credits = credit_budget(
            &body,
            period_used,
            period.as_ref().and_then(|period| period.end.as_ref()),
        );
        if windows.is_empty() && credits.is_none() {
            return Err(Error::NotFound(format!(
                "provider {:?}: /alpha/billing/credits reported neither a credit pool nor a window \
                 with a positive cap",
                ctx.provider_id
            )));
        }

        let mut details: Vec<QuotaDetail> = windows
            .iter()
            .map(|window| QuotaDetail {
                name: window.key.clone().unwrap_or_else(|| window.family.label()),
                used: window.used,
            })
            .collect();
        if let Some(credits) = &credits {
            details.push(QuotaDetail {
                name: "credits".to_owned(),
                used: credits.used,
            });
        }

        let headline = credits.unwrap_or_else(|| window_quota(&windows[0]));
        let mut quota = headline.with_source(Self::ID);
        if let Some(plan_id) = period.as_ref().and_then(|period| period.plan_id.as_deref()) {
            quota = quota.with_display_name(humanize_plan_id(plan_id));
        }
        for detail in details {
            quota = quota.with_detail(detail);
        }
        Ok(quota)
    }
}
