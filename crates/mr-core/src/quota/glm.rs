use std::collections::BTreeSet;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};
use crate::quota::window::WindowFamily;

pub const QUOTA_URL_INTERNATIONAL: &str = "https://api.z.ai/api/monitor/usage/quota/limit";
pub const QUOTA_URL_CHINA: &str = "https://open.bigmodel.cn/api/monitor/usage/quota/limit";

pub const CHINA_FORCED_PROVIDER_ID: &str = "glm-cn";

pub const SOURCE: &str = Glm::ID;

struct GlmWindowRule {
    unit: f64,
    number: f64,
    key: &'static str,
}

const GLM_WINDOW_RULES: &[GlmWindowRule] = &[
    GlmWindowRule {
        unit: 3.0,
        number: 5.0,
        key: "session",
    },
    GlmWindowRule {
        unit: 6.0,
        number: 1.0,
        key: "weekly",
    },
    GlmWindowRule {
        unit: 4.0,
        number: 7.0,
        key: "weekly",
    },
];

const GLM_WEEKLY_MIN_NUMBER_FOR_UNIT_3: f64 = 24.0 * 7.0;

#[derive(Debug, Clone, Copy, Default)]
pub struct Glm;

impl Glm {
    pub const ID: &str = "glm";

    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlmRegion {
    International,
    China,
}

#[async_trait]
impl QuotaFetcher for Glm {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == Self::ID || provider_id == CHINA_FORCED_PROVIDER_ID
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| Error::Config("glm quota requires an account API key".to_owned()))?;

        let team = team_config(&ctx.account)?;
        let region = region_for(&ctx.provider_id, &ctx.account);
        let mut url = quota_url(region).to_owned();
        if team.is_configured() {
            url.push_str(if url.contains('?') {
                "&type=2"
            } else {
                "?type=2"
            });
        }

        let mut request = QuotaRequest::get(url)
            .bearer(credential.expose())
            .header("Accept", "application/json");
        if let Some(organization) = team.organization() {
            request = request.header("bigmodel-organization", organization);
        }
        if let Some(project) = team.project() {
            request = request.header("bigmodel-project", project);
        }

        let response = ctx.http.request(request).await?;
        if matches!(response.status, 401 | 403) {
            return Err(Error::Config(format!(
                "glm rejected the account credential (HTTP {})",
                response.status
            )));
        }
        if !response.is_success() {
            return Err(Error::NotFound(format!(
                "GLM quota API error (HTTP {})",
                response.status
            )));
        }

        let body = response.json()?;
        check_envelope(&body)?;
        assemble(parse_limits(&body)?)
    }
}

fn region_for(provider_id: &str, account: &QuotaAccount) -> GlmRegion {
    if provider_id == CHINA_FORCED_PROVIDER_ID {
        return GlmRegion::China;
    }
    if extra_str(account, "apiRegion").as_deref() == Some("china") {
        return GlmRegion::China;
    }
    GlmRegion::International
}

fn quota_url(region: GlmRegion) -> &'static str {
    match region {
        GlmRegion::International => QUOTA_URL_INTERNATIONAL,
        GlmRegion::China => QUOTA_URL_CHINA,
    }
}

const ORGANIZATION_KEYS: &[&str] = &[
    "glmOrganizationId",
    "bigmodelOrganization",
    "glmOrganization",
];
const PROJECT_KEYS: &[&str] = &["glmProjectId", "bigmodelProject", "glmProject"];

#[derive(Debug, Clone, PartialEq, Eq)]
enum TeamConfig {
    None,
    Configured {
        organization: String,
        project: String,
    },
}

impl TeamConfig {
    fn is_configured(&self) -> bool {
        matches!(self, Self::Configured { .. })
    }

    fn organization(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Configured { organization, .. } => Some(organization),
        }
    }

    fn project(&self) -> Option<&str> {
        match self {
            Self::None => None,
            Self::Configured { project, .. } => Some(project),
        }
    }
}

fn team_config(account: &QuotaAccount) -> Result<TeamConfig> {
    let organization = first_extra(account, ORGANIZATION_KEYS);
    let project = first_extra(account, PROJECT_KEYS);
    match (organization, project) {
        (None, None) => Ok(TeamConfig::None),
        (Some(organization), Some(project)) => Ok(TeamConfig::Configured {
            organization,
            project,
        }),
        (None, Some(_)) => Err(Error::Config(
            "GLM team plan quota requires both Organization ID and Project ID; \
             the Organization ID is missing"
                .to_owned(),
        )),
        (Some(_), None) => Err(Error::Config(
            "GLM team plan quota requires both Organization ID and Project ID; \
             the Project ID is missing"
                .to_owned(),
        )),
    }
}

fn first_extra(account: &QuotaAccount, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| extra_str(account, key))
        .filter(|value| !value.is_empty())
}

fn extra_str(account: &QuotaAccount, key: &str) -> Option<String> {
    account
        .extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn check_envelope(body: &Value) -> Result<()> {
    if to_number(body.get("code")).map(|code| code as i64) == Some(401) {
        return Err(Error::Config(
            "GLM quota API reported an invalid API key (code 401 in an HTTP 200 body)".to_owned(),
        ));
    }
    if body.get("success") == Some(&Value::Bool(false)) {
        let message = {
            let msg = text(body.get("msg"));
            if msg.is_empty() {
                text(body.get("message"))
            } else {
                msg
            }
        };
        return Err(Error::NotFound(if message.is_empty() {
            "GLM quota request failed".to_owned()
        } else {
            format!("GLM quota request failed: {message}")
        }));
    }
    Ok(())
}

fn parse_limits(body: &Value) -> Result<Vec<(String, UsageQuota)>> {
    let limits = body
        .get("data")
        .and_then(|data| data.get("limits"))
        .and_then(Value::as_array)
        .filter(|limits| !limits.is_empty())
        .ok_or_else(|| Error::NotFound("GLM returned no quota limits".to_owned()))?;

    let mut windows: Vec<(String, UsageQuota)> = Vec::new();
    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    for limit in limits {
        let kind = text(limit.get("type")).to_uppercase();
        let reset_at = reset_at_millis(limit);
        match kind.as_str() {
            "TOKENS_LIMIT" | "CREDIT_LIMIT" => {
                let unit = to_number(limit.get("unit")).unwrap_or(0.0);
                let number = to_number(limit.get("number")).unwrap_or(0.0);
                let key = window_key(unit, number, &seen);
                seen.insert(key);
                windows.push((
                    key.to_owned(),
                    attach_details(count_quota(limit, reset_at), limit),
                ));
            }
            "TIME_LIMIT" => {
                windows.push((
                    "mcp_monthly".to_owned(),
                    attach_details(monthly_quota(limit, reset_at), limit),
                ));
            }
            _ => {}
        }
    }
    if windows.is_empty() {
        return Err(Error::NotFound(
            "GLM returned no recognised quota limit types".to_owned(),
        ));
    }
    Ok(windows)
}

fn window_key(unit: f64, number: f64, seen: &BTreeSet<&'static str>) -> &'static str {
    for rule in GLM_WINDOW_RULES {
        if rule.unit == unit && rule.number == number {
            return rule.key;
        }
    }
    if unit == 3.0 && number >= GLM_WEEKLY_MIN_NUMBER_FOR_UNIT_3 {
        return "weekly";
    }
    if seen.contains("session") {
        "weekly"
    } else {
        "session"
    }
}

fn count_quota(limit: &Value, reset_at: Option<i64>) -> UsageQuota {
    let percent = percent(limit);
    let window_total = to_number(limit.get("usage")).unwrap_or(0.0);
    let (used, total) = if window_total > 0.0 {
        let used = to_number(limit.get("currentValue"))
            .unwrap_or_else(|| (window_total * percent / 100.0).clamp(0.0, window_total));
        (used, window_total)
    } else {
        (percent, 100.0)
    };
    UsageQuota::from_counts(used, total, reset_at).with_source(SOURCE)
}

fn monthly_quota(limit: &Value, reset_at: Option<i64>) -> UsageQuota {
    let percent = percent(limit);
    let total = to_number(limit.get("usage"))
        .or_else(|| to_number(limit.get("total")))
        .unwrap_or(0.0);
    let quota = if total > 0.0 {
        let used = to_number(limit.get("currentValue"))
            .or_else(|| {
                to_number(limit.get("remaining")).map(|remaining| (total - remaining).max(0.0))
            })
            .unwrap_or_else(|| (total * percent / 100.0).clamp(0.0, total));
        UsageQuota::from_counts(used, total, reset_at)
    } else {
        let remaining_percent = to_number(limit.get("remaining"))
            .map(|remaining| remaining.clamp(0.0, 100.0))
            .unwrap_or_else(|| (100.0 - percent).max(0.0));
        UsageQuota::from_counts(100.0 - remaining_percent, 100.0, reset_at)
    };
    quota.with_source(SOURCE)
}

fn attach_details(mut quota: UsageQuota, limit: &Value) -> UsageQuota {
    if let Some(models) = limit.get("models").and_then(Value::as_array) {
        for model in models {
            let name = text(model.get("model"));
            if name.is_empty() {
                continue;
            }
            quota = quota.with_detail(QuotaDetail {
                name,
                used: to_number(model.get("percentage")).unwrap_or(0.0),
            });
        }
    }
    if let Some(items) = limit.get("usageDetails").and_then(Value::as_array) {
        for item in items {
            let name = {
                let code = text(item.get("modelCode"));
                if code.is_empty() {
                    let name = text(item.get("name"));
                    if name.is_empty() {
                        "usage".to_owned()
                    } else {
                        name
                    }
                } else {
                    code
                }
            };
            quota = quota.with_detail(QuotaDetail {
                name,
                used: to_number(item.get("usage")).unwrap_or(0.0),
            });
        }
    }
    quota
}

fn assemble(windows: Vec<(String, UsageQuota)>) -> Result<UsageQuota> {
    if windows.is_empty() {
        return Err(Error::NotFound(
            "GLM quota response contained no usage windows".into(),
        ));
    }
    const PRIORITY: &[&str] = &["session", "weekly", "mcp_monthly"];
    let primary = PRIORITY
        .iter()
        .find(|key| windows.iter().any(|(window, _)| window == *key))
        .copied()
        .unwrap_or_else(|| windows[0].0.as_str());

    let mut quota = windows
        .iter()
        .find(|(window, _)| window == primary)
        .map(|(_, quota)| quota.clone())
        .expect("the primary window was selected from this list");
    quota.display_name = Some(display_name(primary).to_owned());
    for (window, detail) in &windows {
        quota = quota.with_detail(QuotaDetail {
            name: format!("{window} ({})", window_family(window).label()),
            used: detail.used,
        });
    }
    Ok(quota)
}

fn display_name(window: &str) -> &'static str {
    match window {
        "session" => "5 Hours Quota",
        "weekly" => "Weekly Quota",
        "mcp_monthly" => "Monthly",
        _ => "Quota",
    }
}

fn window_family(window: &str) -> WindowFamily {
    let seconds = match window {
        "session" => 5 * 3600,
        "weekly" => 7 * 24 * 3600,
        _ => 30 * 24 * 3600,
    };
    WindowFamily::from_seconds(seconds)
}

fn reset_at_millis(limit: &Value) -> Option<i64> {
    let millis = match limit.get("nextResetTime")? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    if !millis.is_finite() || millis <= 0.0 {
        return None;
    }
    Some(millis as i64)
}

fn percent(limit: &Value) -> f64 {
    to_number(limit.get("percentage"))
        .unwrap_or(0.0)
        .clamp(0.0, 100.0)
}

fn text(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}
