use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, QuotaWindow, UsageQuota, WindowFamily};

pub const ID: &str = "minimax";

pub const SESSION_KEY: &str = "session (5h)";
pub const WEEKLY_KEY: &str = "weekly (7d)";

pub const MINIMAX_USAGE_URLS: [&str; 2] = [
    "https://www.minimax.io/v1/token_plan/remains",
    "https://api.minimax.io/v1/api/openplatform/coding_plan/remains",
];

pub const MINIMAX_CN_USAGE_URLS: [&str; 2] = [
    "https://www.minimaxi.com/v1/api/openplatform/coding_plan/remains",
    "https://api.minimaxi.com/v1/api/openplatform/coding_plan/remains",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct MiniMax;

impl MiniMax {
    pub fn new() -> Self {
        Self
    }
}

pub fn usage_urls(provider_id: &str) -> Option<&'static [&'static str]> {
    match provider_id {
        "minimax" => Some(&MINIMAX_USAGE_URLS),
        "minimax-cn" => Some(&MINIMAX_CN_USAGE_URLS),
        _ => None,
    }
}

fn field<'a>(obj: &'a Value, snake: &str, camel: &str) -> Option<&'a Value> {
    obj.get(snake).or_else(|| obj.get(camel))
}

pub fn is_text_quota_model(model_name: &str) -> bool {
    let normalized = model_name.trim().to_ascii_lowercase();
    normalized.starts_with("minimax-m")
        || normalized.starts_with("coding-plan")
        || normalized == "general"
}

fn looks_like_auth_failure(message: &str) -> bool {
    const NEEDLES: [&str; 6] = [
        "token plan",
        "coding plan",
        "invalid api key",
        "invalid key",
        "unauthorized",
        "inactive",
    ];
    let normalized = message.to_ascii_lowercase();
    NEEDLES.iter().any(|needle| normalized.contains(needle))
}

pub fn session_total(model: &Value) -> f64 {
    to_number(field(
        model,
        "current_interval_total_count",
        "currentIntervalTotalCount",
    ))
    .unwrap_or(0.0)
    .max(0.0)
}

pub fn weekly_total(model: &Value) -> f64 {
    to_number(field(
        model,
        "current_weekly_total_count",
        "currentWeeklyTotalCount",
    ))
    .unwrap_or(0.0)
    .max(0.0)
}

fn representative<'a>(models: &[&'a Value], total: impl Fn(&Value) -> f64) -> Option<&'a Value> {
    let with_quota: Vec<&'a Value> = models
        .iter()
        .copied()
        .filter(|model| total(model) > 0.0)
        .collect();
    let pool = if with_quota.is_empty() {
        models.to_vec()
    } else {
        with_quota
    };
    let mut best: Option<&'a Value> = None;
    for model in pool {
        if best.is_none_or(|current| total(model) > total(current)) {
            best = Some(model);
        }
    }
    best
}

fn reset_at(
    model: &Value,
    captured_at_ms: i64,
    remains_keys: (&str, &str),
    end_keys: (&str, &str),
) -> Option<i64> {
    let remains_ms = to_number(field(model, remains_keys.0, remains_keys.1)).unwrap_or(0.0);
    if remains_ms > 0.0 {
        return Some(captured_at_ms.saturating_add(remains_ms as i64));
    }
    field(model, end_keys.0, end_keys.1).and_then(parse_reset_time)
}

fn build_window(
    models: &[&Value],
    total: impl Fn(&Value) -> f64,
    usage_count_keys: (&str, &str),
    percent_keys: (&str, &str),
    reset_keys: ((&str, &str), (&str, &str)),
    captured_at_ms: i64,
    count_means_remaining: bool,
) -> Option<UsageQuota> {
    let model = representative(models, &total)?;
    let reset = reset_at(model, captured_at_ms, reset_keys.0, reset_keys.1);
    let total_value = total(model);

    if total_value > 0.0 {
        let count = to_number(field(model, usage_count_keys.0, usage_count_keys.1))
            .unwrap_or(0.0)
            .max(0.0);
        let used = if count_means_remaining {
            (total_value - count).max(0.0)
        } else {
            count
        };
        return Some(UsageQuota::from_counts(used, total_value, reset));
    }

    let remaining = field(model, percent_keys.0, percent_keys.1)
        .filter(|value| !value.is_null())
        .and_then(|value| to_number(Some(value)))?;
    let clamped = remaining.clamp(0.0, 100.0);
    Some(UsageQuota::from_counts(100.0 - clamped, 100.0, reset))
}

fn text_models(body: &Value) -> Vec<&Value> {
    body.get("model_remains")
        .or_else(|| body.get("modelRemains"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| {
                    let name = field(row, "model_name", "modelName")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    is_text_quota_model(name)
                })
                .collect()
        })
        .unwrap_or_default()
}

fn clean_plan_title(raw: &str) -> String {
    let mut text = raw.trim().to_string();
    if text
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("minimax "))
    {
        text = text.get(8..).unwrap_or_default().to_string();
    }
    let lowered = text.to_ascii_lowercase();
    if let Some(index) = lowered.find("coding plan") {
        text.replace_range(index..index + "coding plan".len(), " ");
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn plan_label(body: &Value, models: &[&Value]) -> String {
    let raw = ["current_subscribe_title", "plan_name", "plan"]
        .iter()
        .chain(["current_plan_title", "combo_title"].iter())
        .find_map(|key| {
            body.get(*key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .map(clean_plan_title)
        .filter(|value| !value.is_empty());

    raw.or_else(|| infer_plan_label(models))
        .unwrap_or_else(|| "Coding Plan".to_string())
}

fn infer_plan_label(models: &[&Value]) -> Option<String> {
    let max_session_total = models
        .iter()
        .map(|model| session_total(model))
        .fold(0.0_f64, f64::max);
    if max_session_total >= 15_000.0 {
        Some("Max".to_string())
    } else if max_session_total >= 4_500.0 {
        Some("Plus".to_string())
    } else if max_session_total >= 1_500.0 {
        Some("Starter".to_string())
    } else {
        None
    }
}

pub fn parse_windows(
    body: &Value,
    captured_at_ms: i64,
    count_means_remaining: bool,
) -> Vec<(String, UsageQuota)> {
    let models = text_models(body);
    let mut windows = Vec::new();

    if let Some(session) = build_window(
        &models,
        session_total,
        ("current_interval_usage_count", "currentIntervalUsageCount"),
        (
            "current_interval_remaining_percent",
            "currentIntervalRemainingPercent",
        ),
        (("remains_time", "remainsTime"), ("end_time", "endTime")),
        captured_at_ms,
        count_means_remaining,
    ) {
        windows.push((SESSION_KEY.to_string(), session));
    }

    if let Some(weekly) = build_window(
        &models,
        weekly_total,
        ("current_weekly_usage_count", "currentWeeklyUsageCount"),
        (
            "current_weekly_remaining_percent",
            "currentWeeklyRemainingPercent",
        ),
        (
            ("weekly_remains_time", "weeklyRemainsTime"),
            ("weekly_end_time", "weeklyEndTime"),
        ),
        captured_at_ms,
        count_means_remaining,
    ) {
        windows.push((WEEKLY_KEY.to_string(), weekly));
    }

    windows
}

pub fn windows(body: &Value, captured_at_ms: i64, count_means_remaining: bool) -> Vec<QuotaWindow> {
    parse_windows(body, captured_at_ms, count_means_remaining)
        .into_iter()
        .map(|(key, quota)| {
            let family = if key == SESSION_KEY {
                WindowFamily::Session5h
            } else {
                WindowFamily::Weekly1w
            };
            QuotaWindow::from_quota(family, &quota).with_key(key)
        })
        .collect()
}

fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[async_trait]
impl QuotaFetcher for MiniMax {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        usage_urls(provider_id).is_some()
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let urls = usage_urls(&ctx.provider_id).ok_or_else(|| {
            Error::Config(format!(
                "provider {:?} is not a MiniMax coding-plan provider",
                ctx.provider_id
            ))
        })?;
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "provider {:?} has no credential; the MiniMax remains endpoint needs a bearer key",
                    ctx.provider_id
                ))
            })?;

        let mut last_error: Option<Error> = None;
        for (index, url) in urls.iter().enumerate() {
            let can_fallback = index + 1 < urls.len();
            let request = QuotaRequest::get(*url)
                .bearer(credential.expose())
                .header("Accept", "application/json")
                .header("Content-Type", "application/json");

            let response = match ctx.http.request(request).await {
                Ok(response) => response,
                Err(error) => {
                    last_error = Some(error);
                    if can_fallback {
                        continue;
                    }
                    break;
                }
            };

            let raw = response.body_str();
            let payload: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
            let status_code = to_number(
                field(&payload, "base_resp", "baseResp")
                    .and_then(|resp| field(resp, "status_code", "statusCode")),
            )
            .unwrap_or(0.0);
            let status_msg = field(&payload, "base_resp", "baseResp")
                .and_then(|resp| field(resp, "status_msg", "statusMsg"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();

            let retryable =
                response.status == 404 || response.status == 405 || response.status >= 500;
            if response.status == 401
                || response.status == 403
                || status_code as i64 == 1004
                || (!retryable && looks_like_auth_failure(&status_msg))
            {
                return Err(Error::InvalidState(format!(
                    "minimax quota rejected the credential (HTTP {}): {}",
                    response.status,
                    if status_msg.is_empty() {
                        "no upstream message"
                    } else {
                        status_msg.as_str()
                    }
                )));
            }

            if !response.is_success() {
                last_error = Some(Error::InvalidState(format!(
                    "minimax remains endpoint {} returned HTTP {}",
                    *url, response.status
                )));
                if retryable && can_fallback {
                    continue;
                }
                break;
            }

            if status_code != 0.0 {
                return Err(Error::InvalidState(format!(
                    "minimax remains envelope failed with status_code {}: {}",
                    status_code, status_msg
                )));
            }

            let keyed = parse_windows(&payload, now_ms(), url.contains("/coding_plan/remains"));
            let Some((key, quota)) = keyed.into_iter().next() else {
                last_error = Some(Error::NotFound(format!(
                    "minimax remains endpoint {} returned no text-model quota",
                    *url
                )));
                if can_fallback {
                    continue;
                }
                break;
            };

            let display = plan_label(&payload, &text_models(&payload));
            return Ok(quota
                .with_source(ID)
                .with_display_name(format!("{display} · {key}")));
        }

        Err(last_error.unwrap_or_else(|| {
            Error::InvalidState("minimax remains endpoints produced no usable quota".into())
        }))
    }
}
