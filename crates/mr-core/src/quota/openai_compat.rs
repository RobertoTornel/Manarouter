//! The generic fallback: a quota endpoint the operator declares on the account.
//!
//! The Rust port of OmniRoute's `open-sse/services/usage/openaiCompatible.ts` (MIT,
//! © 2026 diegosouzapw), and the fuller version of the placeholder B6 shipped in
//! `quota/registry.rs`. Every other fetcher hard-codes one upstream's URL, auth and response shape,
//! which works because those providers are known. An OpenAI-compatible connection can point at
//! anything, so the shape has to come from the configuration: the operator says where the quota
//! lives and how to read it, and this maps the answer onto [`UsageQuota`].
//!
//! The endpoint is declared under `quotaEndpoint` ([`QUOTA_ENDPOINT_KEY`]) in the account's extras:
//!
//! ```json
//! {
//!   "url": "https://api.example.com/v1/credits",
//!   "method": "GET",
//!   "auth": "bearer",
//!   "headers": { "X-Org": "acme" },
//!   "plan": "$.data.plan_name",
//!   "quotas": {
//!     "credits": {
//!       "used": "$.data.used_usd",
//!       "total": "$.data.limit_usd",
//!       "remaining": "$.data.remaining_usd",
//!       "resetAt": "$.data.renews_at",
//!       "currency": "USD",
//!       "displayName": "Credits"
//!     }
//!   }
//! }
//! ```
//!
//! # The rule that matters most
//!
//! **If neither `total` nor `remaining` resolves for a quota entry, no quota is emitted for it.**
//! An absent `total` is derived as `remaining + used`; a missing `used` defaults to
//! `total - remaining`. A `total`-only entry — a limit with no consumption reported in either
//! direction — is emitted with `fraction_reported = false`, the framework's sentinel, because
//! deriving `used = total - 0` there would forge an exhausted account. A payload in which *nothing*
//! resolves is an [`Error::NotFound`], never a `0/0` row: `0/0` renders as exhausted and an
//! operator would act on it.
//!
//! # Deliberate choices
//!
//! * **No window inference.** These are operator-named budgets, not upstream-declared rolling
//!   windows, so nothing here goes through [`crate::quota::window::WindowFamily::from_seconds`].
//!   That is the one fetcher in this module that does not, and it is intentional.
//! * **One account line, one row per name.** The trait returns a single [`UsageQuota`], so the
//!   resolved entries are summed into the headline (`used`, `total`) with the earliest reset, and
//!   each name is attached as a [`QuotaDetail`]. With a single declared quota the headline *is*
//!   that quota. `currency` is parsed and validated but has no field to travel in, so it is
//!   dropped rather than invented; a single entry's `displayName` (or the `plan` path) labels the
//!   line.
//! * **`$`-prefixed dot/bracket paths, not JSONPath.** `$.data.used_usd`, `data.used`, `a.b[0].c`
//!   and `a.b.0.c` all work; anything else resolves to nothing.
//! * **A bare URL still works.** When `quotaEndpoint` is a plain string, or an object with no
//!   `quotas`, the reader falls back to the conventional key names at the top level or under
//!   `data`, which is exactly what B6's [`crate::quota::registry::GenericOpenAiCompat`] did.
//!
//! The credential never appears in an error message or a log line: only the upstream's status and
//! the provider id do.

use std::collections::BTreeMap;
use std::time::Duration;

use async_trait::async_trait;
use http::Method;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher, QUOTA_ENDPOINT_KEY};
use crate::quota::types::{QuotaDetail, UsageQuota};

/// `QUOTA_ENDPOINT_TIMEOUT_MS` in the JavaScript source: an operator-declared endpoint can point at
/// anything, including a host that never answers, and one such connection must never hang a panel
/// refresh.
pub const QUOTA_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(15);

/// Keys the conventional (B6-compatible) path reads a consumed amount from.
const USED_KEYS: [&str; 4] = ["used", "used_tokens", "usage", "total_used"];
/// Keys the conventional path reads a limit from.
const TOTAL_KEYS: [&str; 4] = ["total", "limit", "total_granted", "quota"];
/// Keys the conventional path reads the *amount left* from, when the payload reports no limit.
///
/// A spend-based reporting (Vercel's `/v1/credits` answers `{"balance": …,
/// "total_used": …}`) never states a cap, but the remaining balance is the same fact:
/// `total` is derived as `used + remaining` rather than invented.
const REMAINING_KEYS: [&str; 2] = ["remaining", "balance"];
/// Keys the conventional path reads a currency label from, when the payload carries one.
const CURRENCY_KEYS: [&str; 2] = ["currency", "unit"];
/// Keys the conventional path reads a reset instant from. Both spellings, because upstreams send
/// both.
const RESET_KEYS: [&str; 6] = [
    "reset_at",
    "resetAt",
    "resets_at",
    "resetsAt",
    "renew_at",
    "renewAt",
];

/// The generic operator-declared fallback.
#[derive(Debug, Clone, Copy, Default)]
pub struct OpenAiCompat;

impl OpenAiCompat {
    /// The fetcher id, also stamped onto the `source` field of what it returns.
    pub const ID: &str = "openai-compatible";

    /// A fallback reader with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// How the fallback authenticates to the declared endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    /// `Authorization: Bearer <credential>` — the default.
    Bearer,
    /// `x-api-key: <credential>`.
    ApiKey,
    /// No credential header at all.
    None,
}

/// One operator-declared quota: the paths that locate its numbers.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct QuotaMapping {
    used: Option<String>,
    total: Option<String>,
    remaining: Option<String>,
    reset_at: Option<String>,
    currency: Option<String>,
    display_name: Option<String>,
}

/// The parsed `quotaEndpoint` declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointSpec {
    url: String,
    method: Method,
    auth: AuthMode,
    headers: Vec<(String, String)>,
    plan: Option<String>,
    /// In the operator's declared order, which `preserve_order` keeps.
    quotas: Vec<(String, QuotaMapping)>,
}

/// The account's declared endpoint, if any.
fn declared_endpoint(account: &QuotaAccount) -> Option<&Value> {
    account.extra.get(QUOTA_ENDPOINT_KEY)
}

/// One optional string field of a declaration, with an alternate spelling accepted.
///
/// A non-string is a configuration error, not a silent absence — an operator who wrote a number
/// where a path belongs wants to hear about it.
fn string_field(map: &serde_json::Map<String, Value>, keys: &[&str]) -> Result<Option<String>> {
    for key in keys {
        match map.get(*key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => {
                let text = text.trim();
                if text.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(text.to_owned()));
            }
            Some(_) => {
                return Err(Error::Config(format!(
                    "the account's `{QUOTA_ENDPOINT_KEY}` `{key}` must be a string"
                )))
            }
        }
    }
    Ok(None)
}

impl EndpointSpec {
    /// Parse `quotaEndpoint`, or report that it is malformed. `Ok(None)` means it is not declared.
    ///
    /// Error messages never echo the declaration: a URL can carry a token in its query string.
    fn from_extra(extra: &BTreeMap<String, Value>) -> Result<Option<Self>> {
        let Some(declared) = extra.get(QUOTA_ENDPOINT_KEY) else {
            return Ok(None);
        };
        match declared {
            Value::String(url) => {
                let url = url.trim();
                if url.is_empty() {
                    return Err(Error::Config(format!(
                        "the account's `{QUOTA_ENDPOINT_KEY}` is an empty url"
                    )));
                }
                Ok(Some(Self {
                    url: url.to_owned(),
                    method: Method::GET,
                    auth: AuthMode::Bearer,
                    headers: Vec::new(),
                    plan: None,
                    quotas: Vec::new(),
                }))
            }
            Value::Object(map) => Self::from_object(map).map(Some),
            _ => Err(Error::Config(format!(
                "the account's `{QUOTA_ENDPOINT_KEY}` must be a url string or an object with a `url`"
            ))),
        }
    }

    fn from_object(map: &serde_json::Map<String, Value>) -> Result<Self> {
        let url = string_field(map, &["url"])?.ok_or_else(|| {
            Error::Config(format!(
                "the account's `{QUOTA_ENDPOINT_KEY}` object needs a non-empty `url` string"
            ))
        })?;

        let method = match string_field(map, &["method"])? {
            None => Method::GET,
            Some(text) => {
                Method::from_bytes(text.to_ascii_uppercase().as_bytes()).map_err(|_| {
                    Error::Config(format!(
                        "the account's `{QUOTA_ENDPOINT_KEY}` has an invalid `method`"
                    ))
                })?
            }
        };

        let auth = match string_field(map, &["auth"])?.as_deref() {
            None | Some("bearer") => AuthMode::Bearer,
            Some("x-api-key") => AuthMode::ApiKey,
            Some("none") => AuthMode::None,
            Some(_) => {
                return Err(Error::Config(format!(
                    "the account's `{QUOTA_ENDPOINT_KEY}` has an unknown `auth` (use `bearer`, \
                     `x-api-key` or `none`)"
                )))
            }
        };

        let mut headers = Vec::new();
        match map.get("headers") {
            None | Some(Value::Null) => {}
            Some(Value::Object(declared)) => {
                for (name, value) in declared {
                    let Some(value) = value.as_str() else {
                        return Err(Error::Config(format!(
                            "the account's `{QUOTA_ENDPOINT_KEY}` has a `headers` entry that is not \
                             a string"
                        )));
                    };
                    headers.push((name.clone(), value.to_owned()));
                }
            }
            Some(_) => {
                return Err(Error::Config(format!(
                    "the account's `{QUOTA_ENDPOINT_KEY}` `headers` must be an object"
                )))
            }
        }

        let mut quotas = Vec::new();
        match map.get("quotas") {
            None | Some(Value::Null) => {}
            Some(Value::Object(declared)) => {
                for (name, mapping) in declared {
                    let Some(mapping) = mapping.as_object() else {
                        return Err(Error::Config(format!(
                            "the account's `{QUOTA_ENDPOINT_KEY}` `quotas.{name}` must be an object"
                        )));
                    };
                    quotas.push((
                        name.clone(),
                        QuotaMapping {
                            used: string_field(mapping, &["used"])?,
                            total: string_field(mapping, &["total"])?,
                            remaining: string_field(mapping, &["remaining"])?,
                            reset_at: string_field(mapping, &["resetAt", "reset_at"])?,
                            currency: string_field(mapping, &["currency"])?,
                            display_name: string_field(mapping, &["displayName", "display_name"])?,
                        },
                    ));
                }
            }
            Some(_) => {
                return Err(Error::Config(format!(
                    "the account's `{QUOTA_ENDPOINT_KEY}` `quotas` must be an object"
                )))
            }
        }

        Ok(Self {
            url,
            method,
            auth,
            headers,
            plan: string_field(map, &["plan"])?,
            quotas,
        })
    }
}

/// `$.a.b[0].c` / `a.b.0.c` → the value, or `None` if any hop is missing.
///
/// This is the dot/bracket subset OmniRoute parses, **not** JSONPath: no wildcards, filters or
/// slicing. A missing hop, a non-object hop, a non-integer index and a scalar hop all come back
/// `None`, and the caller must treat that as "absent", never as zero.
pub fn resolve_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return None;
    }
    let cleaned = path
        .strip_prefix("$.")
        .or_else(|| path.strip_prefix('$'))
        .unwrap_or(path);
    let normalised = normalise_brackets(cleaned);

    let mut cursor = root;
    for segment in normalised.split('.').filter(|segment| !segment.is_empty()) {
        cursor = match cursor {
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            Value::Object(map) => map.get(segment)?,
            // A scalar or `null` has no members, so the path cannot go on.
            _ => return None,
        };
    }
    Some(cursor)
}

/// `a.b[0].c` and `a.b[12].c` become `a.b.0.c` / `a.b.12.c`, exactly as the source's
/// `replace(/\[(\d+)\]/g, ".$1")` does. A bracket that is not an index is left literal, so it
/// simply fails to resolve rather than being silently dropped.
fn normalise_brackets(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut rest = path;
    while let Some(open) = rest.find('[') {
        out.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        match after.find(']') {
            Some(close) => {
                let index = &after[..close];
                if !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()) {
                    out.push('.');
                    out.push_str(index);
                } else {
                    out.push('[');
                    out.push_str(index);
                    out.push(']');
                }
                rest = &after[close + 1..];
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A JSON number or a numeric string, else `None`. Never coerces `null`/`true` to zero.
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

/// The number a declared path points at, when both the path and the value resolve.
fn resolved_number(body: &Value, path: Option<&str>) -> Option<f64> {
    number(resolve_path(body, path?))
}

/// One declared quota, resolved against the payload.
#[derive(Debug, Clone, PartialEq)]
struct MappedQuota {
    name: String,
    quota: UsageQuota,
    display_name: Option<String>,
    currency: Option<String>,
}

/// Resolve one declared mapping. `None` means the payload says nothing this entry can use, and the
/// caller emits no quota for it — never a `0/0` row.
fn map_quota(name: &str, mapping: &QuotaMapping, body: &Value) -> Option<MappedQuota> {
    let total_value = resolved_number(body, mapping.total.as_deref());
    let remaining_value = resolved_number(body, mapping.remaining.as_deref());
    let used_value = resolved_number(body, mapping.used.as_deref());

    // The rule that matters most: without a denominator there is no quota to report.
    if total_value.is_none() && remaining_value.is_none() {
        return None;
    }

    let (used, total, fraction_reported) = match (total_value, remaining_value, used_value) {
        (Some(total), Some(remaining), used) => (used.unwrap_or(total - remaining), total, true),
        (Some(total), None, Some(used)) => (used, total, true),
        // A limit with no consumption in either direction: report the limit and say the fraction was
        // not reported. `total - 0` here would forge an exhausted account.
        (Some(total), None, None) => (total, total, false),
        (None, Some(remaining), used) => {
            let used = used.unwrap_or(0.0);
            (used, remaining + used, true)
        }
        (None, None, _) => return None,
    };

    let reset = mapping
        .reset_at
        .as_deref()
        .and_then(|path| resolve_path(body, path))
        .cloned()
        .unwrap_or(Value::Null);
    let quota = if fraction_reported {
        UsageQuota::from_usage(used, total, &reset)
    } else {
        UsageQuota::from_usage_unreported(used, total, &reset)
    };

    Some(MappedQuota {
        name: name.to_owned(),
        quota,
        display_name: mapping.display_name.clone(),
        currency: mapping.currency.clone(),
    })
}

/// Fold the resolved entries into the single quota the trait returns.
///
/// The headline counts are the sum of the entries and the earliest reset among them, because there
/// is one account line; each name survives as a [`QuotaDetail`]. With one declared quota the
/// headline is that quota exactly.
fn assemble(
    mut mapped: Vec<MappedQuota>,
    plan: Option<String>,
    source: &'static str,
) -> UsageQuota {
    let any_unreported = mapped.iter().any(|entry| !entry.quota.fraction_reported);
    let used: f64 = mapped.iter().map(|entry| entry.quota.used).sum();
    let total: f64 = mapped.iter().map(|entry| entry.quota.total).sum();
    let reset_at = mapped.iter().filter_map(|entry| entry.quota.reset_at).min();

    let mut quota = if any_unreported {
        UsageQuota::from_counts_unreported(used, total, reset_at)
    } else {
        UsageQuota::from_counts(used, total, reset_at)
    }
    .with_source(source);

    // A currency declared on the entries travels as the quota's unit — but only when every entry
    // agrees on it; a mixed-currency account is not a single dollar balance.
    let currencies: Vec<&str> = mapped
        .iter()
        .filter_map(|entry| entry.currency.as_deref())
        .collect();
    if let Some(first) = currencies.first() {
        if currencies.iter().all(|currency| currency == first) {
            quota = quota.with_unit(*first);
        }
    }

    if let Some(plan) = plan {
        quota = quota.with_display_name(plan);
    } else if mapped.len() == 1 {
        if let Some(display_name) = mapped[0].display_name.take() {
            quota = quota.with_display_name(display_name);
        }
    }

    for entry in mapped {
        quota = quota.with_detail(QuotaDetail {
            name: entry.name,
            used: entry.quota.used,
        });
    }
    quota
}

/// The first key present with a finite numeric value (a JSON number or a numeric string).
fn number_at(scope: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number(scope.get(*key)))
}

/// B6's conventional reading: a bare URL declaration with no `quotas`, whose payload carries the
/// usual key names either at the top level or under `data`.
///
/// `pub(crate)` because the fallback walk ([`crate::quota::probe`]) reads candidate endpoints with
/// *this* extractor rather than a second one of its own: one place decides what a conventional quota
/// payload looks like, including that a body with no limit is not one.
pub(crate) fn conventional_quota(body: &Value, provider_id: &str) -> Result<UsageQuota> {
    // `data` is the conventional envelope; anything else is read from the top level.
    let scope = match body.get("data") {
        Some(data @ Value::Object(_)) => data,
        _ => body,
    };

    let used = number_at(scope, &USED_KEYS).ok_or_else(|| {
        Error::NotFound(format!(
            "the quota endpoint for provider {provider_id:?} reported no amount used (looked for {})",
            USED_KEYS.join(", ")
        ))
    })?;
    let total = number_at(scope, &TOTAL_KEYS);
    let remaining = number_at(scope, &REMAINING_KEYS);
    // A spend-based report (Vercel's `/v1/credits` answers `{"balance": …, "total_used": …}`)
    // never states a cap, but the remaining balance is the same fact: `total` is derived as
    // `used + remaining`. Without either a limit or a balance there is no quota to report.
    let total = match (total, remaining) {
        (Some(total), _) => total,
        (None, Some(remaining)) => used + remaining,
        (None, None) => {
            return Err(Error::NotFound(format!(
                "the quota endpoint for provider {provider_id:?} reported no limit (looked for {}) and no remaining balance (looked for {})",
                TOTAL_KEYS.join(", "),
                REMAINING_KEYS.join(", ")
            )))
        }
    };
    let reset = RESET_KEYS
        .iter()
        .find_map(|key| scope.get(*key))
        .cloned()
        .unwrap_or(Value::Null);

    let mut quota = UsageQuota::from_usage(used, total, &reset).with_source(OpenAiCompat::ID);
    if let Some(currency) = CURRENCY_KEYS
        .iter()
        .find_map(|key| scope.get(*key).and_then(Value::as_str))
    {
        quota = quota.with_unit(currency);
    }
    Ok(quota)
}

#[async_trait]
impl QuotaFetcher for OpenAiCompat {
    fn id(&self) -> &'static str {
        Self::ID
    }

    /// Always true: the fallback is the last tier, so claiming everything is what turns "no fetcher
    /// for this provider" into a clear reason instead of silence. The account is still read, so an
    /// operator-declared endpoint is *recognised* here as well as in [`Self::fetch`].
    fn supports(&self, _dialect: Dialect, _provider_id: &str, account: &QuotaAccount) -> bool {
        if declared_endpoint(account).is_some() {
            return true;
        }
        true
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let Some(spec) = EndpointSpec::from_extra(&ctx.account.extra)? else {
            // No declared endpoint. Rather than give up, walk the operator's candidate list
            // ([`crate::quota::probe`]) — a handful of conventional paths on the account's own base
            // URL, each read with [`conventional_quota`] above, stopping at the first that answers.
            // The list is configured (`quotaProbe`), the account's own declaration wins over it, and
            // the walk never leaves the account's host. When nothing answers this still returns the
            // honest `NotFound` the fallback always returned.
            return crate::quota::probe::walk(ctx).await;
        };

        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty());
        let mut request = QuotaRequest::get(spec.url.clone()).method(spec.method.clone());
        match spec.auth {
            AuthMode::Bearer => match credential {
                Some(credential) => request = request.bearer(credential.expose()),
                None => {
                    return Err(Error::Config(format!(
                        "the `{QUOTA_ENDPOINT_KEY}` for provider {:?} expects a bearer credential \
                         and the account has none",
                        ctx.provider_id
                    )))
                }
            },
            AuthMode::ApiKey => match credential {
                Some(credential) => request = request.header("x-api-key", credential.expose()),
                None => {
                    return Err(Error::Config(format!(
                        "the `{QUOTA_ENDPOINT_KEY}` for provider {:?} expects an API key and the \
                         account has none",
                        ctx.provider_id
                    )))
                }
            },
            AuthMode::None => {}
        }
        request = request.header("accept", "application/json");
        // The operator's headers go on last, so for a repeated name theirs is the one an upstream
        // honouring the last value wins with.
        for (name, value) in &spec.headers {
            request = request.header(name.clone(), value.clone());
        }
        request = request.timeout(QUOTA_ENDPOINT_TIMEOUT);

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "provider {:?} answered {} at its quota endpoint",
                ctx.provider_id, response.status
            )));
        }
        let body = response.json()?;

        let plan = spec
            .plan
            .as_deref()
            .and_then(|path| resolve_path(&body, path))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|plan| !plan.is_empty())
            .map(str::to_owned);

        // No `quotas` block: the operator declared only a URL, which is the declaration B6's
        // placeholder understood.
        if spec.quotas.is_empty() {
            let mut quota = conventional_quota(&body, &ctx.provider_id)?;
            if let Some(plan) = plan {
                quota = quota.with_display_name(plan);
            }
            return Ok(quota);
        }

        let mapped: Vec<MappedQuota> = spec
            .quotas
            .iter()
            .filter_map(|(name, mapping)| map_quota(name, mapping, &body))
            .collect();
        // `currency` is parsed and validated above (a non-string is a configuration error), but the
        // normalised `UsageQuota` has no field for it, so it is surfaced here rather than dropped
        // without a trace.
        for entry in &mapped {
            if let Some(currency) = entry.currency.as_deref() {
                tracing::debug!(
                    provider = %ctx.provider_id,
                    quota = %entry.name,
                    currency = %currency,
                    "operator-declared quota currency is not carried by the normalised shape"
                );
            }
        }
        if mapped.is_empty() {
            return Err(Error::NotFound(format!(
                "provider {:?}: none of the {} declared `{QUOTA_ENDPOINT_KEY}` quotas resolved a \
                 `total` or a `remaining`, so no quota is reported (a 0/0 row would read as \
                 exhausted)",
                ctx.provider_id,
                spec.quotas.len()
            )));
        }

        Ok(assemble(mapped, plan, Self::ID))
    }
}
