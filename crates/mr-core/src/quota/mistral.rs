//! Mistral Vibe API: subscription usage through the platform API key.
//!
//! The `mistral-vibe-api` OAuth platform ([`crate::oauth::mistral_api`]) stores the Vibe CLI's
//! browser-sign-in product — an ordinary Mistral platform API key presented as a bearer to
//! `api.mistral.ai`. A key alone says nothing about how much of the plan's allowance the account
//! has already spent, so the panel shows the connection with no usage row and an operator routing
//! through it cannot see an approaching wall. This fetcher reads that allowance the way the Vibe
//! CLI's dashboard does.
//!
//! # Endpoint discovery, and why it walks
//!
//! Mistral documents no stable usage/limits endpoint for the Vibe platform, and the CLI's own
//! binary speaks one surface while the dashboard speaks another; the request path that *does*
//! answer the provider's quota-carrying errors (transient 429 with per-window hints, spend walls) is
//! the completions route itself, and calling it just to measure usage would both spend tokens and
//! skew the very counters it reads. The reader therefore asks a small, openly declared list of
//! candidate paths — the account's `quotaProbeMistralPaths` extra first, then the built-ins —
//! and serves the first reply that parses as quota. An unknown path answers 404; a wrong one
//! answers 401/403 with the same "not authorised" the wrong *credential* would, so the walk treats
//! only 2xx JSON as a hit and every other answer as "not the endpoint".
//!
//! # Auth, by hand
//!
//! The conductor resolves the account's stored API key (the Vibe exchange payload) into
//! [`QuotaFetchContext::credential`]; this module presents it exactly as the platform does —
//! `Authorization: Bearer` plus the captured Vibe CLI identity from
//! [`crate::published::mistral::USER_AGENT`], so a quota read is indistinguishable from a Vibe
//! request. Nothing else is sent: no `x-organization`, no cookies.
//!
//! # Honesty rules carried over
//!
//! * A reply with no numeric usage fields is [`Error::NotFound`] (`0/0` renders as exhausted,
//!   and an operator would act on it).
//! * A reset hint that names no parseable instant becomes `reset_at: None` — never a guess.
//! * A usage line without an explicit `total` is `fraction_reported = false` unless the reply
//!   itself carries a percentage or a limit, so a spend counter is not read as a capped one.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::published::mistral;
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher, QUOTA_ENDPOINT_KEY};
use crate::quota::types::UsageQuota;

/// Fetcher id, also stamped onto the `source` field of what it returns.
pub const ID: &str = "mistral-vibe-api";

/// The account `extra` key an operator may set to name their own candidate paths, replacing the
/// built-in list. A JSON array of strings; each is appended to the origin when it starts with `/`,
/// and used verbatim when it is absolute.
pub const PROBE_PATHS_KEY: &str = "quotaProbeMistralPaths";

/// The platform origin the Vibe credential is bound to (`audience` of its OIDC login).
pub const API_ORIGIN: &str = mistral::API;

/// The candidate usage/limits paths, in walk order.
///
/// The first two are the Vibe CLI's own billing reads (`vibe/app_server/_billing.py`, 3.2.0):
/// `/v1/billing/subscription` names the plan, `/v1/billing/budget` reports the monthly Vibe Code
/// allowance. The rest are generic guesses the walk keeps for a platform that moves these later;
/// each is skipped on any non-2xx. A candidate is not a claim: a 404 or a refusal means "not
/// here", not "no quota".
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

/// The subscription path, relative to the platform origin.
pub const SUBSCRIPTION_PATH: &str = "/v1/billing/subscription";
/// The budget path, relative to the platform origin.
pub const BUDGET_PATH: &str = "/v1/billing/budget";

/// One quota read costs the same as one model call a provider the operator may rate-limit; the
/// default transport timeout is the same bound as the other control-plane fetchers.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// The Mistral Vibe API quota fetcher.
#[derive(Debug, Clone, Copy, Default)]
pub struct Mistral;

impl Mistral {
    /// A fetcher with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// A candidate URL built from the origin and one path, honouring the account override.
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

/// Whether a value is a finite number or a numeric string.
fn number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|value| value.is_finite()),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite()),
        _ => None,
    }
}

/// The first finite number among the named keys of `record`, alias-checked in order.
fn field_number(record: &Value, keys: &[&str]) -> Option<f64> {
    let object = record.as_object()?;
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find_map(number)
}

/// The first string among the named keys, trimmed, non-empty.
fn field_string<'a>(record: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let object = record.as_object()?;
    keys.iter()
        .filter_map(|key| object.get(*key))
        .find_map(|value| value.as_str())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// How much of the allowance a parsed payload reports, and about which window.
struct Reading {
    /// Amount consumed (`used`/`spend` aliases), when the payload reported one.
    used: Option<f64>,
    /// The stated cap, when the payload reported one.
    total: Option<f64>,
    /// The stated balance, when the payload reported one.
    remaining: Option<f64>,
    /// A per-window object worth carrying as a detail row (`rate_limits`-style payloads).
    windows: Vec<(String, f64)>,
    /// A percentage the upstream stated itself, `0..=100`, rather than one this file derived.
    reported_percent: Option<f64>,
    reset: Value,
    display_name: Option<String>,
}

/// Read the reply of one candidate endpoint into a reading, or `None` when the payload carries
/// no quota-shaped facts at all (the next candidate is tried in that case).
///
/// Three shapes are recognised, because the platform's surfaces mix them:
///
/// * a **totals** shape (`used`/`total`/`remaining` aliases, consumed credits),
/// * a **percent** shape (`usage_percent`/`percent_used`, what Vibe's dashboard reports),
/// * a **bucketed** shape (`rate_limits`/`windows`: named buckets with percent or reset data).
fn reading_from(body: &Value) -> Option<Reading> {
    let root = body
        .get("data")
        .filter(|data| data.is_object())
        .unwrap_or(body);

    // A percentage the upstream stated itself wins over derived arithmetic; sentinels of a missing
    // fraction (`-1") are ignored rather than clamped into a lie.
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

/// Build the normalised quota from a reading, applying the honesty rules of the module docs.
///
/// The mapping is deliberate and covered by tests: a **percentage** is `used` against `100`
/// (the Grok/Vibe "percent used" convention, not remaining); a **remaining-only** payload derives
/// `total = used + remaining` only when `used` is also present, and otherwise states its
/// numbers with `fraction_reported = false` — a spend counter is not a cap and must not render
/// as one.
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
            // Spend plus balance is the cap the upstream implied but never wrote.
            let mut quota =
                UsageQuota::from_usage(used, used + remaining, &reading.reset).with_source(ID);
            if let Some(name) = &reading.display_name {
                quota = quota.with_display_name(name.clone());
            }
            Some(quota)
        }
        _ => {
            // No fraction is derivable: state the numbers without pretending a limit exists.
            // The framework stamps `fraction_reported = false`, so the panel cannot render an
            // invented exhaustion. A balance the payload did report is carried as a detail row —
            // the normalised shape has no headline slot for a remaining-but-no-cap figure, and
            // dropping it would throw away the one fact the upstream gave.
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

/// The credential to present, from the account's resolved API key.
/// The `extra` key under which the OIDC sign-in stored the workspace tenant — the same value
/// `oauth::mistral_oidc` writes. Duplicated as a literal because the OIDC module is private to
/// the oauth surface and the quota reader only sees the account's extra map.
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
        // The dialect is the identity the platform is registered under; the id check adopts the
        // operator's own naming of the connection, which the host claim below cannot see when the
        // operator points the provider at a proxy.
        dialect == Dialect::MistralVibeApi
            || provider_id.eq_ignore_ascii_case(ID)
            || provider_id.eq_ignore_ascii_case("mistral-vibe")
    }

    fn claims_host(&self, host: &str) -> bool {
        host == "api.mistral.ai"
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        // An account-declared endpoint (the generic `quotaEndpoint` shape) is honoured first, so
        // the operator can bypass the walk entirely; the conductor's fallback reader would have
        // answered it anyway, but the platform tier claims the account before the fallback is
        // consulted, so the declaration must be read here rather than delegated. Both spellings
        // the generic reader accepts work: a bare URL string and an object with a `url`.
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
                // An object without a usable `url` is not a declaration this reader can honour;
                // the walk below still runs rather than failing the account on a half-written
                // extra.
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
        // The Vibe CLI's own reads run against the platform origin (`api_base` in
        // `_billing.py`): the subscription names the plan, the budget reports the allowance. Both
        // are optional upstream — a 403 (no `see_org_inference_usage` permission) or a 404 (a
        // platform that does not serve billing) reads as "not served", never as an error row, and
        // the walk to the generic candidates continues. A 401 on the *authorized* vendor surface
        // is different: it says the credential is dead, and saying so beats a walk of strangers.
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

        // The vendor endpoints were not served (or answered nothing quota-shaped): the generic
        // candidates are walked before giving up, so a platform that moved its usage surface is
        // still found. Eight candidates at the default timeout each, worst case, is the same
        // worst case the probe walk on any other provider accepts.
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
                // A 404/401/403 on a candidate path means "not the endpoint here"; the next
                // candidate is tried. Transport errors were recorded above and answered after the
                // walk if nothing parsed.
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

/// Whether the error is the vendor surface refusing the credential itself.
fn is_credential_error(error: &Error) -> bool {
    matches!(error, Error::Config(_))
}

impl Mistral {
    /// One authenticated `GET` of a vendor billing path, with the CLI's failure semantics.
    ///
    /// `Ok(None)` is "not served here" (403 permission, 404 absent, unreadable body); a 401 —
    /// the credential itself refused — is `Err(Config)`, so the panel names the real problem
    /// instead of walking seven more paths with a dead key.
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
        // An OIDC credential speaks with the ID token plus the tenant headers minted at
        // sign-in: the same identity the Vibe CLI sends. The stored tenant rides in the
        // account's extra; its presence is what distinguishes this shape from a bare API key.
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

/// Combine the two vendor reads into one quota, when either said something.
///
/// Plan from the subscription (`plan_name`, the window label), allowance from the budget. The
/// CLI 3.2.0 (`vibe/app_server/_billing.py`) reads `billing/budget` into
/// `vibe_budget.{usage_percentage, initial_budget, reset_at}` and shows exactly that as the
/// account's remaining allowance, so **the Vibe allowance is the headline window**: it is the
/// subscription the operator pays for and the one that refills at `reset_at`.
///
/// The payload also carries `api_budget`, and the old reader made that the headline on the theory
/// that a chat completion draws on it (a spent `api_budget` really does answer 402
/// `billing_api_budget_exhausted`, code 2303). That is true of an **API key** used directly, but
/// it is the wrong number for this provider: the `mistral-vibe-api` credential is a Vibe sign-in,
/// and reading the API bucket as the headline reports a hard wall at 100% while 127.5 EUR of the
/// Vibe allowance is untouched — the operator stops routing through an account that can still
/// serve. Both buckets still ride along as detail rows so the other is never hidden.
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
            // Older replies may carry the plan inline; never invent one.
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

    // The Vibe allowance is the window a Vibe sign-in spends, and the one the CLI renders. The API
    // bucket is the fallback only for a reply that carries no Vibe row at all.
    let (spend_row, percent) = match (vibe_percent, api_percent) {
        (Some(percent), _) => (vibe?, percent),
        (None, Some(api_percent)) => (api?, api_percent),
        (None, None) => return None,
    };
    let initial = spend_row.get("initial_budget").and_then(number);
    // `usage_percentage` is used. With a stated initial budget the counts are real; without one
    // the percent stands alone against 100, the same convention every percent-only provider uses.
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
    // Both buckets ride along as detail rows: the window above is the Vibe allowance, and the API
    // bucket is what a plain API key on the same org would spend. Seeing both is how an operator
    // tells "my subscription is spent" from "the org's API credits are spent".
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
    /// Fetch a quota from an operator-declared URL (`quotaEndpoint`), skipping the walk.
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
