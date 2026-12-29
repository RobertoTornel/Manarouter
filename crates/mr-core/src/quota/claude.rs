use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

pub use crate::published::claude::OAUTH_BETA;

pub const CLAUDE_CODE_VERSION: &str = "2.1.280";

const SOURCE: &str = "oauthUsage";

const SESSION_SECONDS: u64 = 5 * 60 * 60;
const WEEKLY_SECONDS: u64 = 7 * 24 * 60 * 60;

const PROVIDER_IDS: [&str; 3] = ["claude", "anthropic", "claude-code"];

#[derive(Debug, Clone, Copy, Default)]
pub struct Claude;

impl Claude {
    pub const ID: &str = "claude";

    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Claude {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        account.oauth && PROVIDER_IDS.contains(&provider_id)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(
                    "claude quota: the account has no OAuth credential to present".to_owned(),
                )
            })?;

        let request = QuotaRequest::get(USAGE_URL)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json")
            .header("User-Agent", format!("claude-code/{CLAUDE_CODE_VERSION}"))
            .header("anthropic-beta", OAUTH_BETA)
            .bearer(credential.expose())
            .timeout(Duration::from_secs(10));

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(status_error(response.status));
        }

        let payload = response.json()?;
        parse(&payload).ok_or_else(|| {
            Error::NotFound(
                "claude quota: the response carried no recognisable usage window".to_owned(),
            )
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Window {
    key: String,
    display_key: String,
    family: WindowFamily,
    used: f64,
    reported: bool,
    reset: Value,
    metadata: Vec<(&'static str, String)>,
}

impl Window {
    fn to_usage_quota(&self) -> UsageQuota {
        if self.reported {
            UsageQuota::from_usage(self.used, 100.0, &self.reset)
        } else {
            UsageQuota::from_usage_unreported(self.used, 100.0, &self.reset)
        }
    }

    fn detail_name(&self) -> String {
        let mut parts = vec![format!("key={}", self.key)];
        parts.extend(
            self.metadata
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        format!("{} [{}]", self.display_key, parts.join(" "))
    }
}

pub fn parse_windows(payload: &Value) -> Vec<QuotaWindow> {
    windows(payload)
        .into_iter()
        .map(|window| {
            let mut out = QuotaWindow::from_quota(window.family, &window.to_usage_quota())
                .with_key(window.key.clone());
            out.display_name = Some(window.display_key.clone());
            out
        })
        .collect()
}

pub fn plan_label(payload: &Value) -> Option<String> {
    for key in ["tier", "plan", "subscription_type"] {
        let Some(text) = payload.get(key).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("claude code")
            || trimmed.eq_ignore_ascii_case("unknown")
        {
            continue;
        }
        return Some(trimmed.to_owned());
    }
    None
}

pub fn parse(payload: &Value) -> Option<UsageQuota> {
    let parsed = windows(payload);
    let primary = pick_primary(&parsed)?;

    let mut quota = primary.to_usage_quota().with_source(SOURCE);
    if let Some(label) = plan_label(payload) {
        quota = quota.with_display_name(label);
    }
    for window in &parsed {
        quota = quota.with_detail(QuotaDetail {
            name: window.detail_name(),
            used: window.used,
        });
    }
    Some(quota)
}

fn pick_primary(windows: &[Window]) -> Option<&Window> {
    let pool: Vec<&Window> = match windows.iter().find(|window| window.key == "session") {
        Some(session) => vec![session],
        None => match windows.iter().find(|window| window.key == "weekly_all") {
            Some(weekly) => vec![weekly],
            None => windows.iter().collect(),
        },
    };
    pool.into_iter().min_by(|a, b| rank(a).total_cmp(&rank(b)))
}

fn rank(window: &Window) -> f64 {
    if window.reported {
        (100.0 - window.used).clamp(0.0, 100.0) / 100.0
    } else {
        3.0
    }
}

fn windows(payload: &Value) -> Vec<Window> {
    let mut out = legacy_windows(payload);

    if let Some(limits) = payload.get("limits").and_then(Value::as_array) {
        for (index, limit) in limits.iter().enumerate() {
            if let Some(window) = limit_window(limit, index) {
                out.retain(|existing| existing.key != window.key);
                out.push(window);
            }
        }
    }
    out
}

fn legacy_windows(payload: &Value) -> Vec<Window> {
    let mut out = Vec::new();

    if let Some(five_hour) = payload.get("five_hour") {
        if let Some(window) = legacy_window("session", "session (5h)", None, None, five_hour) {
            out.push(window);
        }
    }
    if let Some(seven_day) = payload.get("seven_day") {
        if let Some(window) = legacy_window("weekly_all", "weekly (7d)", None, None, seven_day) {
            out.push(window);
        }
    }

    let Some(object) = payload.as_object() else {
        return out;
    };
    for (key, value) in object {
        let Some(codename) = key.strip_prefix("seven_day_") else {
            continue;
        };
        let model = match codename {
            "omelette" => "designer".to_owned(),
            other => other.to_owned(),
        };
        let semantic = format!("weekly_scoped:{codename}");
        let display = format!("weekly scoped (7d) [model:{model}]");
        if let Some(window) =
            legacy_window(&semantic, &display, Some(&model), Some(codename), value)
        {
            out.push(window);
        }
    }
    out
}

fn legacy_window(
    key: &str,
    display_key: &str,
    scope: Option<&str>,
    codename: Option<&str>,
    window: &Value,
) -> Option<Window> {
    let used = safe_percentage(window.get("utilization"))?;
    let mut metadata = Vec::new();
    if let Some(scope) = scope {
        metadata.push(("scope", format!("model:{scope}")));
    }
    if let Some(codename) = codename {
        metadata.push(("codename", codename.to_owned()));
    }
    Some(Window {
        key: key.to_owned(),
        display_key: display_key.to_owned(),
        family: family_for(key),
        used,
        reported: true,
        reset: window.get("resets_at").cloned().unwrap_or(Value::Null),
        metadata,
    })
}

fn limit_window(limit: &Value, index: usize) -> Option<Window> {
    let kind = limit.get("kind").and_then(Value::as_str)?;
    if !matches!(kind, "session" | "weekly_all" | "weekly_scoped") {
        return None;
    }

    let percent = limit_percent(limit);
    let model = limit_model(limit);
    let surface = limit
        .get("scope")
        .and_then(|scope| scope.get("surface"))
        .and_then(|surface| surface.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());

    let (key, display_key) = match kind {
        "session" => ("session".to_owned(), "session (5h)".to_owned()),
        "weekly_all" => ("weekly_all".to_owned(), "weekly (7d)".to_owned()),
        _ => {
            let scope = model
                .as_ref()
                .map(|model| model.label.as_str())
                .or(surface)
                .map(str::to_owned);
            match scope {
                Some(scope) => (
                    format!("weekly_scoped:{}", normalize_token(&scope)),
                    format!("weekly scoped (7d) [model:{scope}]"),
                ),
                None => (
                    format!("weekly_scoped:unresolved#{index}"),
                    format!("weekly scoped (7d) [model:unresolved #{index}]"),
                ),
            }
        }
    };

    let mut metadata = vec![
        ("kind", kind.to_owned()),
        (
            "active",
            limit
                .get("isActive")
                .or_else(|| limit.get("is_active"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .to_string(),
        ),
    ];
    if let Some(severity) = limit.get("severity").and_then(Value::as_str).map(str::trim) {
        if !severity.is_empty() {
            metadata.push(("severity", severity.to_owned()));
        }
    }
    if let Some(model) = &model {
        metadata.push((
            "model",
            model.id.clone().unwrap_or_else(|| model.label.clone()),
        ));
    }
    if let Some(surface) = surface {
        metadata.push(("surface", surface.to_owned()));
    }

    Some(Window {
        family: family_for(&key),
        key,
        display_key,
        used: percent.unwrap_or(0.0),
        reported: percent.is_some(),
        reset: ["resetsAt", "resets_at", "resetAt", "reset_at"]
            .iter()
            .find_map(|name| limit.get(*name))
            .cloned()
            .unwrap_or(Value::Null),
        metadata,
    })
}

struct LimitModel {
    id: Option<String>,
    label: String,
}

fn limit_model(limit: &Value) -> Option<LimitModel> {
    let model = limit.get("scope")?.get("model")?;
    if let Some(id) = model.as_str().map(str::trim).filter(|id| !id.is_empty()) {
        return Some(LimitModel {
            id: Some(id.to_owned()),
            label: id.to_owned(),
        });
    }
    let id = ["id", "model_id", "modelId"]
        .iter()
        .find_map(|key| non_empty_str(model.get(*key)));
    let display = ["displayName", "display_name", "name"]
        .iter()
        .find_map(|key| non_empty_str(model.get(*key)));
    let label = display.or(id)?.to_owned();
    Some(LimitModel {
        id: id.map(str::to_owned),
        label,
    })
}

fn limit_percent(limit: &Value) -> Option<f64> {
    ["percent", "utilization", "percentage"]
        .iter()
        .find_map(|key| safe_percentage(limit.get(*key)))
        .filter(|percent| (0.0..=100.0).contains(percent))
}

fn family_for(key: &str) -> WindowFamily {
    if key == "session" {
        WindowFamily::from_seconds(SESSION_SECONDS)
    } else {
        WindowFamily::from_seconds(WEEKLY_SECONDS)
    }
}

fn safe_percentage(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn normalize_token(value: &str) -> String {
    value
        .to_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn status_error(status: u16) -> Error {
    match status {
        401 | 403 => Error::Config(format!(
            "claude quota: the upstream rejected the credential (status {status})"
        )),
        404 => Error::NotFound(
            "claude quota: the OAuth usage endpoint was not found for this account".to_owned(),
        ),
        _ => Error::Io(std::io::Error::other(format!(
            "claude quota: the upstream returned status {status}"
        ))),
    }
}
