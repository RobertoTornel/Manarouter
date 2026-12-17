//! OpenCode Go plan usage.
//!
//! # Only the Go tier reports usage
//!
//! `opencode.ai` serves three products from one host: the free tier and the metered Zen tier both
//! under `/zen/v1`, and the Go subscription under `/zen/go/v1`. Only the Go host answers
//! `GET /usage`; the other two return 404, and the metered tier's real accounting lives on the
//! console's budgets page, which has no public endpoint. So this reader matches the Go provider id
//! exactly and deliberately does **not** claim `opencode.ai` through
//! [`QuotaFetcher::claims_host`]: a host claim would fire for the free and Zen providers as well
//! and put a 404 in front of an operator as though it were a rejected key.
//!
//! # Wire shape
//!
//! ```text
//! {"usage":{"rolling":{"status":"ok","percent":0,"resetsAt":"2026-11-07T04:43:42.000Z"},
//!           "weekly":{...},"monthly":{...}}}
//! ```
//!
//! `percent` is the share of that window **spent**, and each window resets on its own schedule.
//! A missing window is left out rather than invented, and a window with no `percent` is skipped:
//! the plan always answers with all three today, but an upstream is free to omit a field it has no
//! number for, and a fabricated `0` reads as a full allowance.
//!
//! # One quota, three windows
//!
//! [`UsageQuota`] describes one window, so [`OpenCodeGo::fetch`] reports the most-binding of the
//! three and lists all of them as [`QuotaDetail`] rows — the same shape the GLM reader uses, so
//! the panel renders a Go account the way it renders every other multi-window plan.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, QuotaDetail, UsageQuota};

/// Fetcher id, also stamped onto [`UsageQuota::source`].
pub const ID: &str = "opencode-go";

/// Where the Go plan reports its windows, used when the provider carries no base URL.
pub const DEFAULT_USAGE_URL: &str = "https://opencode.ai/zen/go/v1/usage";

/// The windows this plan meters, shortest first.
pub const WINDOW_KEYS: [&str; 3] = ["rolling", "weekly", "monthly"];

/// The OpenCode Go subscription quota reader.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenCodeGo;

impl OpenCodeGo {
    /// A stateless fetcher; the credential comes from the account on each fetch.
    pub fn new() -> Self {
        Self
    }
}

/// The usage endpoint for a provider's configured base URL.
///
/// Appending `/usage` is the whole derivation because the base URL the operator stores is the same
/// host and prefix the chat endpoint lives under (`https://opencode.ai/zen/go/v1`), so no vendor
/// constant has to be kept in step with a config value.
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

/// The window keys the payload actually carries, with their used percentage.
///
/// Pure, so tests drive it with captured JSON instead of a clock. `percent` is read as *used*; a
/// value outside `0..=100` is clamped rather than trusted, because a negative remainder would
/// render as more than the whole allowance.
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
        // Not the shared `http::to_number`: opencode's wire contract is a bare JSON number only —
        // `as_f64` here (not a string parse) is deliberate, so a `"3.5"` string must not count.
        let reset = window.get("resetsAt").cloned().unwrap_or(Value::Null);
        windows.push((
            key,
            UsageQuota::from_counts(percent.clamp(0.0, 100.0), 100.0, parse_reset_time(&reset)),
        ));
    }
    windows
}

/// The duration label for a window key.
///
/// Taken from the key, not measured from the reset instant: the distance to a reset stops being a
/// lower bound on the window once the window is nearly spent, so a monthly allowance with three
/// days left would be presented as a weekly one. The key is what upstream declares it meters.
fn window_label(key: &str) -> &'static str {
    match key {
        "rolling" => "5h",
        "weekly" => "1w",
        "monthly" => "30d",
        _ => "other",
    }
}

/// The operator-facing name of the window the account is closest to exhausting.
fn display_name(key: &str) -> &'static str {
    match key {
        "rolling" => "Rolling (5 hours)",
        "weekly" => "Weekly",
        "monthly" => "Monthly",
        _ => "Quota",
    }
}

/// One [`UsageQuota`] for the account: the most-binding window, every window as a detail row.
///
/// "Most binding" is the largest used percentage. Ties go to the shorter window, because the same
/// percentage of a five-hour allowance blocks sooner than of a monthly one.
fn assemble(windows: Vec<(&'static str, UsageQuota)>) -> UsageQuota {
    let primary = windows
        .iter()
        .enumerate()
        .max_by(|(left_index, (_, left)), (right_index, (_, right))| {
            left.used
                .partial_cmp(&right.used)
                .unwrap_or(std::cmp::Ordering::Equal)
                // `max_by` keeps the later element on a tie, so an equal percentage resolves
                // towards the earlier (shorter) window by inverting the index comparison.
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
