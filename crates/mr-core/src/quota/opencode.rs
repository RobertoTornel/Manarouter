use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, QuotaDetail, UsageQuota};

pub const ID: &str = "opencode-go";

pub const DEFAULT_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

pub const WINDOW_KEYS: [&str; 3] = ["rolling", "weekly", "monthly"];

#[derive(Debug, Clone, Copy, Default)]
pub struct OpenCodeGo;

impl OpenCodeGo {
    pub fn new() -> Self {
        Self
    }
}

pub fn usage_url(base_url: Option<&str>) -> String {
    let Some(base) = base_url.map(str::trim).filter(|base| !base.is_empty()) else {
        return DEFAULT_USAGE_URL.to_owned();
    };
    let base = base.trim_end_matches('/');
    if base.ends_with("/usage") {
        return base.to_owned();
    }
    format!("{base}/usage")
}

pub fn parse_windows(body: &Value) -> Vec<(&'static str, UsageQuota)> {
    let usage = body.get("usage").unwrap_or(body);
    let mut windows = Vec::new();
    for key in WINDOW_KEYS {
        let Some(window) = usage.get(key) else {
            continue;
        };
        let Some(percent) = window.get("percent").and_then(Value::as_f64) else {
            continue;
        };
        if !percent.is_finite() {
            continue;
        }
        let reset = window.get("resetsAt").cloned().unwrap_or(Value::Null);
        windows.push((
            key,
            UsageQuota::from_counts(percent.clamp(0.0, 100.0), 100.0, parse_reset_time(&reset)),
        ));
    }
    windows
}

fn window_label(key: &str) -> &'static str {
    match key {
        "rolling" => "5h",
        "weekly" => "1w",
        "monthly" => "30d",
        _ => "other",
    }
}

fn display_name(key: &str) -> &'static str {
    match key {
        "rolling" => "Rolling (5 hours)",
        "weekly" => "Weekly",
        "monthly" => "Monthly",
        _ => "Quota",
    }
}

fn assemble(windows: Vec<(&'static str, UsageQuota)>) -> UsageQuota {
    let primary = windows
        .iter()
        .enumerate()
        .max_by(|(left_index, (_, left)), (right_index, (_, right))| {
            left.used
                .partial_cmp(&right.used)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| right_index.cmp(left_index))
        })
        .map(|(_, (key, quota))| (*key, quota.clone()))
        .expect("assemble is only called with at least one window");

    let mut quota = primary.1.with_source(ID);
    quota.display_name = Some(display_name(primary.0).to_owned());
    for (key, detail) in &windows {
        quota = quota.with_detail(QuotaDetail {
            name: format!("{key} ({})", window_label(key)),
            used: detail.used,
        });
    }
    quota
}

#[async_trait]
impl QuotaFetcher for OpenCodeGo {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == ID
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!("provider {:?} has no credential; the OpenCode /usage endpoint needs a bearer key", ctx.provider_id))
            })?;

        let url = usage_url(ctx.base_url.as_deref());
        let request = QuotaRequest::get(url.clone())
            .bearer(credential.expose())
            .header("Accept", "application/json");

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "OpenCode usage endpoint {url} returned HTTP {}",
                response.status
            )));
        }

        let payload: Value = serde_json::from_str(&response.body_str()).map_err(|error| {
            Error::InvalidState(format!(
                "OpenCode usage endpoint {url} did not answer with JSON: {error}"
            ))
        })?;

        let windows = parse_windows(&payload);
        if windows.is_empty() {
            return Err(Error::NotFound(format!(
                "OpenCode usage endpoint {url} reported no usage windows"
            )));
        }
        Ok(assemble(windows))
    }
}
