use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota, WindowFamily};

pub const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";

pub const CODEX_ORIGINATOR: &str = "codex_cli_rs";

pub const CODEX_CLIENT_VERSION: &str = "0.156.1";

pub const CODEX_USER_AGENT: &str = "codex_cli_rs/0.156.1";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Default)]
pub struct Codex;

impl Codex {
    pub const ID: &str = "codex";

    const PROVIDER_IDS: &[&str] = &["codex", "chatgpt", "openai-codex", "chatgpt-codex"];

    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Codex {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        dialect == Dialect::Codex
            || Self::PROVIDER_IDS
                .iter()
                .any(|known| known.eq_ignore_ascii_case(provider_id))
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(
                    "codex quota: the account has no ChatGPT access token to present".to_owned(),
                )
            })?;

        let mut request = QuotaRequest::get(USAGE_URL)
            .header("Authorization", format!("Bearer {}", credential.expose()))
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .header("User-Agent", CODEX_USER_AGENT)
            .header("originator", CODEX_ORIGINATOR)
            .header("Version", CODEX_CLIENT_VERSION)
            .timeout(REQUEST_TIMEOUT);
        if let Some(workspace) = workspace_id(&ctx.account) {
            request = request.header("chatgpt-account-id", workspace);
        }

        let response = ctx.http.request(request).await?;
        let status = response.status;
        if status == 401 || status == 403 {
            return Err(Error::Config(format!(
                "codex quota: upstream refused the credential (HTTP {status})"
            )));
        }

        let value = match response.json() {
            Ok(value) => value,
            Err(error) => {
                if response.is_success() {
                    return Err(error);
                }
                return Err(Error::Io(io::Error::other(format!(
                    "codex quota: upstream returned HTTP {status} with an unreadable body"
                ))));
            }
        };

        if !response.is_success() && !recognised(&value) {
            return Err(Error::Io(io::Error::other(format!(
                "codex quota: upstream returned HTTP {status}"
            ))));
        }

        let windows = collect_windows(&value);
        let shown: Vec<&Window> = windows.iter().filter(|window| !window.latent).collect();
        let top = shown
            .first()
            .copied()
            .or_else(|| windows.first())
            .ok_or_else(|| {
                Error::NotFound("codex usage payload carried no quota window".to_owned())
            })?;

        let mut quota = UsageQuota::from_usage(top.used_percent, 100.0, &reset_value(top.reset_at))
            .with_source(USAGE_URL);
        if let Some(plan) = plan_type(&value) {
            quota = quota.with_display_name(plan);
        }
        for window in &shown {
            quota = quota.with_detail(window.detail());
        }
        if limit_reached(&value) {
            quota = quota.with_detail(QuotaDetail {
                name: reached_detail_name(&value),
                used: 1.0,
            });
        }
        if let Some(count) = reset_credits(&value) {
            quota = quota.with_detail(QuotaDetail {
                name: "reset_credits_available".to_owned(),
                used: count,
            });
        }

        Ok(quota)
    }
}

struct Window {
    key: String,
    family: Option<WindowFamily>,
    used_percent: f64,
    reset_at: Option<i64>,
    latent: bool,
}

impl Window {
    fn detail(&self) -> QuotaDetail {
        QuotaDetail {
            name: match &self.family {
                Some(family) => format!("{} ({})", self.key, family.label()),
                None => self.key.clone(),
            },
            used: self.used_percent,
        }
    }
}

fn field<'a>(record: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    let object = record.as_object()?;
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find(|value| !value.is_null())
}

fn object<'a>(record: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    field(record, keys).filter(|value| value.is_object())
}

fn number(value: Option<&Value>) -> Option<f64> {
    crate::quota::http::to_number(value)
}

fn additional_entries<'a>(data: &'a Value) -> impl Iterator<Item = &'a Value> + 'a {
    field(data, &["additional_rate_limits", "additionalRateLimits"])
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|entry| entry.is_object())
}

fn descriptors(entry: &Value) -> impl Iterator<Item = &str> {
    [
        "limit_name",
        "limitName",
        "metered_feature",
        "meteredFeature",
        "limit_id",
        "limitId",
        "id",
        "name",
    ]
    .into_iter()
    .filter_map(|key| entry.get(key).and_then(Value::as_str))
    .map(str::trim)
    .filter(|value| !value.is_empty())
}

fn descriptor(entry: &Value) -> Option<String> {
    descriptors(entry).next().map(str::to_owned)
}

fn is_review_descriptor(entry: &Value) -> bool {
    descriptors(entry).any(|value| {
        let normalized = value.to_lowercase().replace(['-', ' '], "_");
        normalized == "review"
            || normalized.contains("code_review")
            || normalized.contains("codex_review")
    })
}

fn review_block(data: &Value) -> Option<&Value> {
    object(data, &["code_review_rate_limit", "codeReviewRateLimit"])
        .or_else(|| additional_entries(data).find(|entry| is_review_descriptor(entry)))
}

fn collect_windows(data: &Value) -> Vec<Window> {
    let mut windows = Vec::new();

    if let Some(rate_limit) = object(data, &["rate_limit", "rateLimit"]) {
        push_window(
            &mut windows,
            "session",
            &["primary_window", "primaryWindow"],
            rate_limit,
        );
        push_window(
            &mut windows,
            "weekly",
            &["secondary_window", "secondaryWindow"],
            rate_limit,
        );
    }

    for entry in additional_entries(data) {
        if is_review_descriptor(entry) {
            continue;
        }
        let Some(rate_limit) = object(entry, &["rate_limit", "rateLimit"]) else {
            continue;
        };
        let name = descriptor(entry).unwrap_or_else(|| "additional".to_owned());
        push_window(
            &mut windows,
            name.clone(),
            &["primary_window", "primaryWindow"],
            rate_limit,
        );
        push_window(
            &mut windows,
            format!("{name}_weekly"),
            &["secondary_window", "secondaryWindow"],
            rate_limit,
        );
    }

    if let Some(review) = review_block(data) {
        push_window(
            &mut windows,
            "code_review",
            &["primary_window", "primaryWindow"],
            review,
        );
        push_window(
            &mut windows,
            "code_review_weekly",
            &["secondary_window", "secondaryWindow"],
            review,
        );
    }

    windows
}

fn push_window(out: &mut Vec<Window>, key: impl Into<String>, names: &[&str], record: &Value) {
    let Some(window) = object(record, names) else {
        return;
    };
    let Some(used_percent) = number(field(window, &["used_percent", "usedPercent"])) else {
        return;
    };
    let limit_seconds = number(field(
        window,
        &[
            "limit_window_seconds",
            "limitWindowSeconds",
            "window_seconds",
            "windowSeconds",
        ],
    ))
    .filter(|seconds| *seconds > 0.0);

    out.push(Window {
        key: key.into(),
        family: limit_seconds.map(|seconds| WindowFamily::from_seconds(seconds as u64)),
        used_percent: used_percent.clamp(0.0, 100.0),
        reset_at: window_reset_at(window),
        latent: is_latent(window),
    });
}

fn window_reset_at(window: &Value) -> Option<i64> {
    if let Some(seconds) = number(field(window, &["reset_at", "resetAt"])).filter(|v| *v > 0.0) {
        let millis = if seconds < 1e12 {
            seconds * 1000.0
        } else {
            seconds
        };
        let millis = millis as i64;
        return (millis > 0).then_some(millis);
    }
    let after = number(field(window, &["reset_after_seconds", "resetAfterSeconds"]))
        .filter(|v| *v > 0.0)?;
    Some(now_millis().saturating_add((after * 1000.0) as i64))
}

fn is_latent(window: &Value) -> bool {
    let used = number(field(window, &["used_percent", "usedPercent"]));
    let limit = number(field(
        window,
        &[
            "limit_window_seconds",
            "limitWindowSeconds",
            "window_seconds",
            "windowSeconds",
        ],
    ));
    let after = number(field(window, &["reset_after_seconds", "resetAfterSeconds"]));
    matches!(
        (used, limit, after),
        (Some(used), Some(limit), Some(after)) if used == 0.0 && limit > 0.0 && after >= limit
    )
}

fn recognised(data: &Value) -> bool {
    object(data, &["rate_limit", "rateLimit"]).is_some()
        || object(data, &["code_review_rate_limit", "codeReviewRateLimit"]).is_some()
        || additional_entries(data).next().is_some()
}

fn plan_type(data: &Value) -> Option<String> {
    field(data, &["plan_type", "planType"])
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|plan| !plan.is_empty())
        .map(str::to_owned)
}

fn limit_reached(data: &Value) -> bool {
    object(data, &["rate_limit", "rateLimit"])
        .and_then(|rate_limit| field(rate_limit, &["limit_reached", "limitReached"]))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

fn reached_type(data: &Value) -> Option<String> {
    let value = field(data, &["rate_limit_reached_type", "rateLimitReachedType"])?;
    let text = match value {
        Value::String(text) => text.as_str(),
        other => field(other, &["type"]).and_then(Value::as_str)?,
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn reached_detail_name(data: &Value) -> String {
    match reached_type(data) {
        Some(kind) => format!("limit_reached ({kind})"),
        None => "limit_reached".to_owned(),
    }
}

fn reset_credits(data: &Value) -> Option<f64> {
    let credits = object(data, &["rate_limit_reset_credits", "rateLimitResetCredits"])?;
    number(field(credits, &["available_count", "availableCount"]))
}

fn reset_value(reset_at: Option<i64>) -> Value {
    reset_at.map_or(Value::Null, |millis| json!(millis))
}

fn workspace_id(account: &QuotaAccount) -> Option<&str> {
    [
        "chatgpt_account_id",
        "chatgptAccountId",
        "workspace_id",
        "workspaceId",
        "account_id",
    ]
    .into_iter()
    .find_map(|key| account.extra.get(key).and_then(Value::as_str))
    .map(str::trim)
    .filter(|value| !value.is_empty())
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}
