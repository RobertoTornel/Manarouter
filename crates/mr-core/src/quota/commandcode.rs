//! Command Code (`api.commandcode.ai`) usage: a credit pool plus two rolling USD windows.
//!
//! The Rust port of OmniRoute's `open-sse/services/usage/command-code.ts` (MIT,
//! © 2026 diegosouzapw). It talks to the same `/alpha` bearer surface the Command Code CLI's
//! `/usage` view reads, all `GET`:
//!
//! * `/alpha/billing/credits` — **the quota**. Carries the `credits.*` pools and
//!   `windowLimits.fiveHour` / `windowLimits.weekly`. This call is required; without a usable
//!   answer there is nothing honest to report and [`QuotaFetcher::fetch`] fails.
//! * `/alpha/whoami` — **only when the account does not name its organisation itself**, to learn
//!   `org.id` for the `orgId` query parameter. An account that declares the org (see
//!   [`CommandCode::ORG_ID_KEY`]) spends no call on it.
//! * `/alpha/billing/subscriptions` — plan id and billing period. Soft: a failure costs the plan
//!   label and the period reset instant, nothing else.
//! * `/alpha/usage/summary?since=…` — period spend. Soft, and the `used` side of the credit budget.
//!
//! # The base URL is overridable
//!
//! `COMMANDCODE_API_URL` replaces [`CommandCode::DEFAULT_API_BASE`]: read at fetch time (not cached
//! in a `OnceLock`), whitespace- and trailing-slash-normalised, and ignored when empty, so a test
//! double or a self-hosted proxy can be pointed at without a rebuild and without a restart.
//!
//! That override moves where this reader *calls*; it does not move what it *claims*. The vendor is
//! recognised by the host of the provider's configured base URL ([`API_HOST`], through
//! [`QuotaFetcher::claims_host`]), because the provider id and the wire dialect are both chosen by
//! the operator: a Command Code connection configured to use its OpenAI-compatible surface is
//! naturally called `commandcode` and dialected `open-ai`, which matches neither [`CommandCode::ID`]
//! nor any dedicated dialect. Recognising the host keeps such an account's quota on the page instead
//! of letting it fall through to the generic reader, which has no endpoint to read.
//!
//! The two are kept apart on purpose: the inference base an operator configures
//! (`https://api.commandcode.ai/provider/v1`) is not a base for `/alpha/...` — those paths hang off
//! the host root — so a claim must never be allowed to feed the configured URL into [`url_with`].
//!
//! # One account line, several named budgets
//!
//! [`QuotaFetcher::fetch`] returns a single [`UsageQuota`] (the trait's shape is one quota per
//! account), while the upstream reports three named budgets. The two rolling windows and the credit
//! pool are therefore attached as [`QuotaDetail`] rows — `five_hour`, `weekly`, `credits` — on one
//! account-level quota:
//!
//! * the **credit pool** is the headline when the payload carries one, because it is the
//!   account-level remaining spend that Provider Limits and a preflight check want;
//! * otherwise the **first emitted window** is the headline;
//! * [`parse_windows`] exposes the windows as full [`QuotaWindow`]s (family, key, counts, reset) for
//!   a caller that wants the duration-aware view the panel renders; it is public precisely because
//!   a `UsageQuota` cannot carry it.
//!
//! `currency` is `"USD"` in the source for every line; the normalised [`UsageQuota`] has no
//! currency field, so it is not carried through (and is not invented).
//!
//! The credential never appears in an error message or a log line: only the upstream's status and
//! the provider id do.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

/// The environment variable that overrides the API base.
pub const API_BASE_ENV: &str = "COMMANDCODE_API_URL";

/// Where Command Code lives when the environment does not say otherwise.
pub const DEFAULT_API_BASE: &str = "https://api.commandcode.ai";

/// The host of the `/alpha` surface: the identity this reader recognises its vendor by.
///
/// It is deliberately the same string as the default base's host, and it is declared separately
/// because the two answer different questions. [`DEFAULT_API_BASE`] is where this reader *calls*;
/// this is what makes [`QuotaFetcher::claims_host`] claim an account whose configured provider id and
/// dialect the operator chose themselves (`commandcode` over `open-ai`, for example). A build that
/// repoints the calls through [`API_BASE_ENV`] must still claim the real vendor host, so the two are
/// not allowed to become one value.
pub const API_HOST: &str = "api.commandcode.ai";

/// The account-extra key that names the organisation id, so `/alpha/whoami` can be skipped.
pub const ORG_ID_KEY: &str = "orgId";

/// The pre-rename provider id. The plan renames the provider to `command-code-go` with a one-time
/// config migration; until that migration has run, the old id is still what an account carries, and
/// refusing it would leave a working account with no quota reader at all.
const LEGACY_PROVIDER_ID: &str = "command-code";

/// `FETCH_TIMEOUT_MS` in the JavaScript source: one quota read never hangs a panel refresh.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The two windows' real lengths. A window is a duration, not a name: the family comes from these
/// numbers through [`WindowFamily::from_seconds`], never from the upstream's key.
const FIVE_HOUR_SECONDS: u64 = 5 * 3600;
const WEEKLY_SECONDS: u64 = 7 * 24 * 3600;

/// Plan ids the upstream uses, and the labels an operator reads (`PLAN_LABELS`).
const PLAN_LABELS: [(&str, &str); 6] = [
    ("individual-goat", "Command Code · GOAT"),
    ("individual-go", "Command Code · Go"),
    ("individual-pro", "Command Code · Pro"),
    ("individual-max-10x", "Command Code · Max 10×"),
    ("individual-max-20x", "Command Code · Max 20×"),
    ("team-pro", "Command Code · Team Pro"),
];

/// Command Code's quota reader.
#[derive(Debug, Clone, Copy, Default)]
pub struct CommandCode;

impl CommandCode {
    /// The fetcher id, also stamped onto the `source` field of what it returns.
    pub const ID: &str = "command-code-go";

    /// The default API base, overridable with [`API_BASE_ENV`].
    pub const DEFAULT_API_BASE: &str = DEFAULT_API_BASE;

    /// The host [`QuotaFetcher::claims_host`] claims.
    pub const API_HOST: &str = API_HOST;

    /// The account-extra key that names the organisation id.
    pub const ORG_ID_KEY: &str = ORG_ID_KEY;

    /// A reader with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// The API base for the next fetch: `COMMANDCODE_API_URL` when set and non-empty, else the default.
///
/// Deliberately not cached: a test sets and clears the variable around one `fetch`, and an operator
/// who repoints the process should not have to restart it to be believed.
pub fn api_base() -> String {
    resolve_api_base(std::env::var(API_BASE_ENV).ok().as_deref())
}

/// The pure half of [`api_base`], so the override rule is testable without touching the environment.
///
/// The value is normalised before use: surrounding whitespace goes, then every trailing slash, and a
/// value that is empty — or that reduces to nothing, as `"/"` does — falls back to the default
/// rather than becoming a base with no host. Trimming the trailing slash is harmless because
/// [`url_with`] trims one again before appending a path, and the default carries none, so an operator
/// who writes `https://proxy.test/` and one who writes `https://proxy.test` mean the same thing.
fn resolve_api_base(override_value: Option<&str>) -> String {
    override_value
        .map(str::trim)
        .map(|value| value.trim_end_matches('/'))
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE)
        .to_owned()
}

/// The real windows in `/alpha/billing/credits`, as duration-aware [`QuotaWindow`]s.
///
/// Both are built with [`UsageQuota::from_usage`] from `{used, cap, resetAt}` and keyed
/// `five_hour` / `weekly`. A window whose `cap` is not greater than zero is **omitted, not reported
/// as zero**: `0/0` renders as an exhausted account, and the upstream sends a zero cap to mean "this
/// window does not apply", not "you have nothing left".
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
        // A `NaN` cap is dropped too, exactly as `if (!(cap > 0)) return null` does upstream. Written
        // as an explicit comparison rather than `!(cap > 0.0)` so the intent survives a reader who
        // has not memorised what negation does to a `NaN`.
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

/// Turn a parsed window back into the quota the trait returns.
fn window_quota(window: &QuotaWindow) -> UsageQuota {
    let reset = window.reset_at;
    let quota = if window.fraction_reported {
        UsageQuota::from_counts(window.used, window.total, reset)
    } else {
        UsageQuota::from_counts_unreported(window.used, window.total, reset)
    };
    // A window that named its unit keeps it, so a later reader is not left guessing whether the
    // counts are dollars, credits or a percentage. An unnamed unit stays unnamed.
    match window.unit.clone() {
        Some(unit) => quota.with_unit(unit),
        None => quota,
    }
}

/// The credit budget: `used = period spend`, `total = period spend + remaining pool`.
///
/// The pool is the sum of the three non-negative `credits.*` balances, matching the source's
/// `creditRemaining`. `None` when the payload carries no `credits` object at all — the caller then
/// has only the windows, and a window-less payload is an error rather than a made-up `0/0`.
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

/// `max(0, monthlyCredits) + max(0, purchasedCredits) + max(0, freeCredits)`.
fn credit_remaining(credits: &Value) -> f64 {
    ["monthlyCredits", "purchasedCredits", "freeCredits"]
        .iter()
        .map(|key| number(credits.get(*key)).unwrap_or(0.0).max(0.0))
        .sum()
}

/// `toNumber`: a JSON number or a numeric string, else `None`. Never coerces `null`/`true` to zero.
fn number(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(value) => value.as_f64().filter(|value| value.is_finite()),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    }
}

/// One `GET` with the headers the `/alpha` surface expects.
fn request(url: String, credential: &str) -> QuotaRequest {
    QuotaRequest::get(url)
        .bearer(credential)
        .header("accept", "application/json")
        .header("content-type", "application/json")
        .timeout(FETCH_TIMEOUT)
}

/// `{base}{path}` with the optional `orgId` and one extra query parameter, percent-encoded.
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

/// Percent-encode everything outside the RFC 3986 unreserved set, as `encodeURIComponent` does.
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

/// `/alpha/whoami`'s `org.id`, or `None` when the call cannot say.
///
/// A rejected key is *not* soft — it is the one thing the caller must hear about — while any other
/// failure leaves the org unknown and the fetch continues without an `orgId`.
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

/// The plan id and billing period from `/alpha/billing/subscriptions`. Soft: `None` on any failure.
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

/// Period spend from `/alpha/usage/summary`. Soft: `0.0` when the call cannot say, exactly as the
/// JavaScript source defaults it, so the credit pool's `used` is the only thing a failed summary
/// costs.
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

/// `humanizePlanId`: a known plan's label, else a title-cased form of the id.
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

    /// The renamed provider id, and the pre-rename one until the config migration has run. Nothing
    /// else claims these accounts.
    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == Self::ID || provider_id == LEGACY_PROVIDER_ID || provider_id == "commandcode"
    }

    /// Command Code, recognised by where the operator sends its traffic rather than by the name the
    /// operator gave the connection.
    ///
    /// A provider id and a dialect are both chosen: an operator may well call this connection
    /// `commandcode` and select the generic `open-ai` dialect, because that is the surface this
    /// vendor's OpenAI-compatible endpoint speaks. Neither name then matches [`Self::ID`], and the
    /// registry used to hand the account to the generic OpenAI-compatible reader, which has no
    /// endpoint to read and reported nothing — so a provider that does publish a credits pool and
    /// two rolling windows disappeared from the quota panel entirely. The host is not a choice, so it
    /// is the identity that is checked here.
    ///
    /// An exact comparison and nothing more: `api.commandcode.ai.example.test` is somebody else's
    /// host, and a suffix test would hand them this reader. The registry has already lower-cased the
    /// value and removed the port, path and any brackets, so `api.commandcode.ai` is the whole of
    /// what this can be asked about.
    ///
    /// Note what this does *not* do: it does not change where the calls go. [`QuotaFetcher::fetch`]
    /// keeps using [`api_base`] (the default [`DEFAULT_API_BASE`] or the [`API_BASE_ENV`] override),
    /// never the configured OpenAI-compatible inference base — `https://api.commandcode.ai/provider/v1`
    /// is where inference lives, and `/alpha/billing/credits` is not under it.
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

        // The operator may name the organisation, in which case `/alpha/whoami` would tell us
        // nothing new: spend the call only when the answer is actually unknown.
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

        // The quota itself: everything else is enrichment.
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
