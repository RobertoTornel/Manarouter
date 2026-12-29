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

pub const QUOTA_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(15);

const USED_KEYS: [&str; 4] = ["used", "used_tokens", "usage", "total_used"];
const TOTAL_KEYS: [&str; 4] = ["total", "limit", "total_granted", "quota"];
const REMAINING_KEYS: [&str; 2] = ["remaining", "balance"];
const CURRENCY_KEYS: [&str; 2] = ["currency", "unit"];
const RESET_KEYS: [&str; 6] = [
    "reset_at",
    "resetAt",
    "resets_at",
    "resetsAt",
    "renew_at",
    "renewAt",
];

#[derive(Debug, Clone, Copy, Default)]
pub struct OpenAiCompat;

impl OpenAiCompat {
    pub const ID: &str = "openai-compatible";

    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthMode {
    Bearer,
    ApiKey,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct QuotaMapping {
    used: Option<String>,
    total: Option<String>,
    remaining: Option<String>,
    reset_at: Option<String>,
    currency: Option<String>,
    display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EndpointSpec {
    url: String,
    method: Method,
    auth: AuthMode,
    headers: Vec<(String, String)>,
    plan: Option<String>,
    quotas: Vec<(String, QuotaMapping)>,
}

fn declared_endpoint(account: &QuotaAccount) -> Option<&Value> {
    account.extra.get(QUOTA_ENDPOINT_KEY)
}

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
            _ => return None,
        };
    }
    Some(cursor)
}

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

fn number(value: Option<&Value>) -> Option<f64> {
    crate::quota::http::to_number(value)
}

fn resolved_number(body: &Value, path: Option<&str>) -> Option<f64> {
    number(resolve_path(body, path?))
}

#[derive(Debug, Clone, PartialEq)]
struct MappedQuota {
    name: String,
    quota: UsageQuota,
    display_name: Option<String>,
    currency: Option<String>,
}

fn map_quota(name: &str, mapping: &QuotaMapping, body: &Value) -> Option<MappedQuota> {
    let total_value = resolved_number(body, mapping.total.as_deref());
    let remaining_value = resolved_number(body, mapping.remaining.as_deref());
    let used_value = resolved_number(body, mapping.used.as_deref());

    if total_value.is_none() && remaining_value.is_none() {
        return None;
    }

    let (used, total, fraction_reported) = match (total_value, remaining_value, used_value) {
        (Some(total), Some(remaining), used) => (used.unwrap_or(total - remaining), total, true),
        (Some(total), None, Some(used)) => (used, total, true),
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

fn number_at(scope: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| number(scope.get(*key)))
}

pub(crate) fn conventional_quota(body: &Value, provider_id: &str) -> Result<UsageQuota> {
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

    fn supports(&self, _dialect: Dialect, _provider_id: &str, account: &QuotaAccount) -> bool {
        if declared_endpoint(account).is_some() {
            return true;
        }
        true
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let Some(spec) = EndpointSpec::from_extra(&ctx.account.extra)? else {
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
