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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::{Arc, Mutex};

    use bytes::Bytes;
    use serde_json::json;

    use super::*;
    use crate::quota::http::{QuotaHttp, QuotaRequest, QuotaResponse};

    /// A capture-shaped percent payload, the shape Vibe's own dashboard reports.
    const PERCENT_BODY: &str =
        r#"{"usage_percent": 42.5, "plan_name": "Vibe Free", "reset_at": 1796000000}"#;

    /// The Mistral error envelope the request path answers when the walk hits a non-endpoint:
    /// a 404 carries JSON that is not a quota at all.
    const NOT_FOUND_BODY: &str = r#"{"message":"Not found","code":404}"#;

    #[derive(Debug, Default)]
    struct FakeHttp {
        replies: Mutex<Vec<(String, QuotaResponse)>>,
        seen: Mutex<Vec<QuotaRequest>>,
    }

    impl FakeHttp {
        /// Queue one reply for the URL that *contains* `needle`.
        fn queue(self, needle: &str, status: u16, body: &str) -> Self {
            self.replies.lock().expect("replies lock").push((
                needle.to_owned(),
                QuotaResponse {
                    status,
                    headers: vec![("content-type".to_owned(), "application/json".to_owned())],
                    body: Bytes::from(body.to_owned()),
                },
            ));
            self
        }

        fn seen(&self) -> Vec<QuotaRequest> {
            self.seen.lock().expect("seen lock").clone()
        }

        fn urls(&self) -> Vec<String> {
            self.seen()
                .iter()
                .map(|request| request.url.clone())
                .collect()
        }
    }

    #[async_trait]
    impl QuotaHttp for FakeHttp {
        async fn request(&self, request: QuotaRequest) -> Result<QuotaResponse> {
            self.seen.lock().expect("seen lock").push(request.clone());
            let replies = self.replies.lock().expect("replies lock");
            for (needle, response) in replies.iter() {
                if request.url.contains(needle.as_str()) {
                    return Ok(response.clone());
                }
            }
            // No queued reply: the default for a walked URL nobody named — the platform's 404.
            Ok(QuotaResponse {
                status: 404,
                headers: Vec::new(),
                body: Bytes::from(NOT_FOUND_BODY.to_owned()),
            })
        }
    }

    fn context(http: Arc<FakeHttp>) -> QuotaFetchContext {
        QuotaFetchContext::new(ID, Dialect::MistralVibeApi, http)
            .with_credential("vibe-platform-key")
    }

    fn percent_quota() -> UsageQuota {
        let body: Value = serde_json::from_str(PERCENT_BODY).expect("canned json parses");
        let reading = reading_from(&body).expect("a reading");
        quota_from(&reading).expect("a quota")
    }

    #[test]
    fn a_stated_percent_is_used_against_one_hundred() {
        let quota = percent_quota();
        assert_eq!(quota.used, 42.5, "the dashboard percent is a used fraction");
        assert_eq!(quota.total, 100.0);
        assert_eq!(quota.remaining, 57.5);
        assert!(quota.fraction_reported);
        assert_eq!(quota.source.as_deref(), Some(ID));
        assert_eq!(quota.display_name.as_deref(), Some("Vibe Free"));
        assert_eq!(
            quota.reset_at,
            Some(1_796_000_000_000),
            "seconds parsed to millis"
        );
    }

    #[test]
    fn a_percent_out_of_range_is_ignored_not_clamped() {
        // A -1 sentinel or a 400 percent is a broken payload, not a reading; the walk must not
        // present it as truth either way.
        let body = json!({ "usage_percent": -1 });
        assert!(reading_from(&body).is_none());
        let body = json!({ "usage_percent": 400 });
        assert!(reading_from(&body).is_none());
    }

    #[test]
    fn a_remaining_only_payload_does_not_invent_a_cap() {
        // Vercel's shape (spend and balance, no limit): total is derived only when both sides
        // exist, so a balance alone is stated without a fraction.
        let body = json!({ "remaining": 12.0 });
        let reading = reading_from(&body).expect("a reading");
        let quota = quota_from(&reading).expect("a quota");
        assert!(!quota.fraction_reported, "remaining alone is not a cap");
        assert_eq!(quota.total, 0.0);

        // Both sides present: the cap is the sum.
        let body = json!({ "used": 3.0, "remaining": 12.0 });
        let reading = reading_from(&body).expect("a reading");
        let quota = quota_from(&reading).expect("a quota");
        assert!(quota.fraction_reported);
        assert_eq!(quota.total, 15.0);
        assert_eq!(quota.remaining, 12.0);
    }

    #[test]
    fn a_bucketed_payload_carries_each_window_as_a_detail() {
        let body = json!({
            "rate_limits": {
                "day": { "used_percent": 40 },
                "week": { "used_percent": 10 }
            },
            "plan_name": "Vibe Pro"
        });
        let reading = reading_from(&body).expect("a reading");
        let quota = quota_from(&reading).expect("a quota");
        assert_eq!(quota.details.len(), 2, "both buckets carried");
        assert_eq!(quota.details[0].name, "daily");
        assert_eq!(quota.details[0].used, 40.0);
        assert_eq!(quota.details[1].name, "weekly");
        assert_eq!(quota.display_name.as_deref(), Some("Vibe Pro"));
    }

    #[tokio::test]
    async fn the_vendor_endpoints_serve_the_budget_and_the_walk_is_not_sent() {
        // The captured shapes of the CLI's two billing reads, exact per `_billing.py`'s models:
        // the subscription names the plan, the budget the allowance.
        let subscription = r#"{"plan_name": "FREE", "vibe_payg_enabled": false}"#;
        let budget = r#"{"vibe_budget": {"usage_percentage": 42.5, "initial_budget": 10.0, "reset_at": "2026-12-01T00:00:00Z", "payg_enabled": false}}"#;
        let http = Arc::new(
            FakeHttp::default()
                .queue(SUBSCRIPTION_PATH, 200, subscription)
                .queue(BUDGET_PATH, 200, budget),
        );
        let quota = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect("the vendor reads answer");
        assert_eq!(quota.used, 4.25, "42.5% of a 10-unit allowance");
        assert_eq!(quota.total, 10.0);
        assert_eq!(quota.remaining, 5.75);
        assert!(quota.fraction_reported);
        assert_eq!(quota.display_name.as_deref(), Some("FREE"));
        assert_eq!(quota.source.as_deref(), Some(SUBSCRIPTION_PATH));
        // The two vendor paths were asked and the generic walk was not.
        let urls = http.urls();
        assert_eq!(urls.len(), 2);
        assert_eq!(urls[0], format!("{API_ORIGIN}{SUBSCRIPTION_PATH}"));
        assert_eq!(urls[1], format!("{API_ORIGIN}{BUDGET_PATH}"));
        let request = &http.seen()[0];
        let auth = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str());
        assert_eq!(auth, Some("Bearer vibe-platform-key"));
        let agent = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("user-agent"))
            .map(|(_, value)| value.as_str());
        assert_eq!(
            agent,
            Some(mistral::USER_AGENT),
            "quota reads carry the Vibe identity"
        );
    }

    #[tokio::test]
    async fn the_vibe_allowance_is_the_window_a_spent_api_budget_does_not_erase() {
        // Captured live (Dec 2026) from the `rtornel` EDU account: `api_budget` 100% of 12.75 EUR,
        // `vibe_budget` 0% of 127.5 EUR. The two budgets are independent. Reading the API bucket as
        // the headline reported a hard wall on an account whose Vibe allowance was untouched, which
        // is the number the CLI itself shows (`vibe/app_server/_billing.py` reads only
        // `vibe_budget`) and the bucket a Vibe sign-in spends. The API bucket is still reported, so
        // the screen cannot imply the org has API credits it does not.
        let subscription = r#"{"plan_name": "EDU", "payg_enabled": false}"#;
        let budget = r#"{"vibe_budget": {"usage_percentage": 0.0, "initial_budget": 127.5, "reset_at": "2027-01-01T00:00:00Z", "payg_enabled": false}, "api_budget": {"usage_percentage": 100.0, "initial_budget": 12.75, "reset_at": "2027-01-01T00:00:00Z", "payg_enabled": false}}"#;
        let http = Arc::new(
            FakeHttp::default()
                .queue(SUBSCRIPTION_PATH, 200, subscription)
                .queue(BUDGET_PATH, 200, budget),
        );
        let quota = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect("the vendor reads answer");
        assert_eq!(quota.used, 0.0, "the Vibe allowance is untouched");
        assert_eq!(quota.total, 127.5);
        assert_eq!(quota.remaining, 127.5, "the whole Vibe allowance is left");
        assert_eq!(quota.remaining_percentage, 100.0);
        assert_eq!(
            quota.display_name.as_deref(),
            Some("EDU"),
            "the plan still names the window"
        );
        let vibe = quota
            .details
            .iter()
            .find(|detail| detail.name == "vibe_budget")
            .expect("the Vibe allowance is reported");
        assert_eq!(vibe.used, 0.0);
        let api = quota
            .details
            .iter()
            .find(|detail| detail.name == "api_budget")
            .expect("the spent API budget is still reported beside it");
        assert_eq!(api.used, 100.0, "the API budget is fully spent");
    }

    #[tokio::test]
    async fn an_api_only_reply_still_answers_when_no_vibe_row_is_present() {
        // A tenant or an older payload may carry only the API bucket. The Vibe allowance is
        // preferred when present, not required: dropping the read would leave the account with no
        // usage row at all.
        let subscription = r#"{"plan_name": "FREE"}"#;
        let budget = r#"{"api_budget": {"usage_percentage": 25.0, "initial_budget": 40.0, "reset_at": "2027-01-01T00:00:00Z"}}"#;
        let http = Arc::new(
            FakeHttp::default()
                .queue(SUBSCRIPTION_PATH, 200, subscription)
                .queue(BUDGET_PATH, 200, budget),
        );
        let quota = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect("an API-only reply still reads");
        assert_eq!(quota.total, 40.0);
        assert_eq!(quota.used, 10.0, "25% of a 40 EUR allowance");
        assert_eq!(quota.remaining, 30.0);
    }
    #[tokio::test]
    async fn a_percent_only_budget_stands_against_one_hundred() {
        // `initial_budget` is optional in the CLI's model; without it the percent is the only
        // number, and it is read against 100 rather than dropped.
        let subscription = r#"{"plan_name": "FREE"}"#;
        let budget = r#"{"vibe_budget": {"usage_percentage": 42.5}}"#;
        let http = Arc::new(
            FakeHttp::default()
                .queue(SUBSCRIPTION_PATH, 200, subscription)
                .queue(BUDGET_PATH, 200, budget),
        );
        let quota = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect("percent-only budget reads");
        assert_eq!(quota.used, 42.5);
        assert_eq!(quota.total, 100.0);
        assert!(quota.fraction_reported);
    }

    #[tokio::test]
    async fn unserved_vendor_endpoints_fall_through_to_the_generic_walk() {
        // 403 (no usage permission) and 404 (no billing surface) read as "not served"; the walk
        // then finds the quota on an operator-named candidate path.
        let http = Arc::new(
            FakeHttp::default()
                .queue(SUBSCRIPTION_PATH, 403, r#"{"message":"forbidden"}"#)
                .queue(BUDGET_PATH, 404, NOT_FOUND_BODY)
                .queue("/vibe/usage", 200, PERCENT_BODY),
        );
        let mut override_extra = BTreeMap::new();
        override_extra.insert(PROBE_PATHS_KEY.to_owned(), json!(["/vibe/usage"]));
        let ctx = context(Arc::clone(&http)).with_account(QuotaAccount {
            extra: override_extra,
            ..QuotaAccount::new()
        });
        let quota = Mistral::new()
            .fetch(&ctx)
            .await
            .expect("the generic candidate carries the answer");
        assert_eq!(quota.used, 42.5);
        let urls = http.urls();
        assert_eq!(
            urls.len(),
            3,
            "vendor reads plus the one override candidate"
        );
    }

    #[tokio::test]
    async fn a_401_on_the_vendor_surface_is_a_credential_error_not_a_walk() {
        // A dead key must be named as a dead key: the fallback tier would answer 401 on every
        // path, but the vendor 401 is the platform saying the credential is wrong.
        let http = Arc::new(FakeHttp::default().queue(
            SUBSCRIPTION_PATH,
            401,
            r#"{ "detail": "Unauthorized" }"#,
        ));
        let error = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect_err("the credential is refused");
        assert!(matches!(error, Error::Config(_)), "got {error:?}");
        assert_eq!(http.urls().len(), 1, "no stranger walk with a dead key");
    }

    #[tokio::test]
    async fn the_account_path_override_replaces_the_builtin_walk() {
        let mut extra = BTreeMap::new();
        extra.insert(PROBE_PATHS_KEY.to_owned(), json!(["/vibe/usage"]));
        let http = Arc::new(FakeHttp::default().queue("/vibe/usage", 200, PERCENT_BODY));
        let ctx = context(Arc::clone(&http)).with_account(QuotaAccount {
            extra,
            ..QuotaAccount::new()
        });
        let quota = Mistral::new().fetch(&ctx).await.expect("the override wins");
        assert_eq!(quota.used, 42.5);
        let urls = http.urls();
        // The vendor billing reads always run first; the override replaces the *generic*
        // candidates, so the single operator path is the only stranger asked.
        assert_eq!(
            urls,
            vec![
                format!("{API_ORIGIN}{SUBSCRIPTION_PATH}"),
                format!("{API_ORIGIN}{BUDGET_PATH}"),
                format!("{API_ORIGIN}/vibe/usage"),
            ],
            "the override replaces the generic candidates, not the vendor reads"
        );
    }

    #[tokio::test]
    async fn a_declared_quota_endpoint_skips_the_walk() {
        let mut extra = BTreeMap::new();
        extra.insert(
            QUOTA_ENDPOINT_KEY.to_owned(),
            json!({ "url": "https://example.test/my/usage" }),
        );
        let http = Arc::new(FakeHttp::default().queue("example.test", 200, PERCENT_BODY));
        let ctx = context(Arc::clone(&http)).with_account(QuotaAccount {
            extra,
            ..QuotaAccount::new()
        });
        let quota = Mistral::new()
            .fetch(&ctx)
            .await
            .expect("the declared endpoint answers");
        assert_eq!(quota.used, 42.5);
        let urls = http.urls();
        assert_eq!(
            urls,
            vec!["https://example.test/my/usage"],
            "the walk is skipped"
        );
    }

    #[tokio::test]
    async fn no_hit_anywhere_is_an_error_never_a_zero_quota() {
        let http = Arc::new(FakeHttp::default());
        let error = Mistral::new()
            .fetch(&context(Arc::clone(&http)))
            .await
            .expect_err("nothing claimed the account");
        // The walk's last answer is surfaced, so the panel names a status rather than a blank.
        assert!(
            matches!(error, Error::InvalidState(_)) || matches!(error, Error::NotFound(_)),
            "got {error:?}"
        );
        let quota_rows = http.urls();
        assert_eq!(
            quota_rows.len(),
            2 + USAGE_PATHS.len(),
            "the two vendor reads plus every generic candidate were tried"
        );
    }

    #[tokio::test]
    async fn fetch_without_a_credential_is_a_config_error() {
        let http = Arc::new(FakeHttp::default());
        let ctx = QuotaFetchContext::new(ID, Dialect::MistralVibeApi, http);
        let error = Mistral::new()
            .fetch(&ctx)
            .await
            .expect_err("no key must fail");
        assert!(matches!(error, Error::Config(_)), "got {error:?}");
    }

    #[test]
    fn supports_claims_the_platform_and_its_host() {
        let fetcher = Mistral::new();
        assert!(fetcher.supports(Dialect::MistralVibeApi, "anything", &QuotaAccount::new()));
        assert!(fetcher.supports(Dialect::OpenAi, "mistral-vibe-api", &QuotaAccount::new()));
        assert!(!fetcher.supports(Dialect::OpenAi, "claude", &QuotaAccount::new()));
        assert!(fetcher.claims_host("api.mistral.ai"));
        assert!(!fetcher.claims_host("api.mistral.ai.evil.test"));
    }

    #[test]
    fn the_default_registry_claims_the_vibe_platform() {
        // The conductor's sweep asks the default registry with the provider's id, dialect and
        // base URL; the account must be claimed through every one of those doors, including the
        // one an operator's own naming takes (`supports` with the exact id) and the one no
        // operator choice can hide (the host claim).
        let registry = crate::quota::registry::default_registry();
        let account = QuotaAccount::new();
        let claimed = registry.lookup(
            Dialect::MistralVibeApi,
            "mistral-vibe-api",
            Some("https://api.mistral.ai/v1"),
            &account,
        );
        assert_eq!(
            claimed
                .as_deref()
                .map(crate::quota::registry::QuotaFetcher::id),
            Some(ID)
        );
        // A differently-named connection on the vendor's host is still claimed.
        let claimed = registry.lookup(
            Dialect::OpenAi,
            "my-own-mistral-name",
            Some("https://api.mistral.ai/v1"),
            &account,
        );
        assert_eq!(
            claimed
                .as_deref()
                .map(crate::quota::registry::QuotaFetcher::id),
            Some(ID)
        );
    }
}
