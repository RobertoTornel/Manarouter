//! Modal account quota through an operator-configured endpoint.
//!
//! Manarouter has no verified Modal account-quota API contract in this repository, so this
//! fetcher deliberately does not call an assumed Modal URL or infer the shape of an assumed
//! response. Instead, a Modal provider account can declare a quota endpoint in the account's
//! non-secret `modalQuotaEndpoint` metadata.
//!
//! The endpoint must return JSON containing numeric `spend` and `remaining` values, either at
//! the object root or under a root `data` object. `limit` is optional. An operator can also add
//! `total` as an alias for `limit`, `reset_at` or `resetAt`, `currency`, and `display_name`.
//! All amounts are validated as finite and non-negative. Auth is bearer by default; an operator
//! can set `"auth": "x-api-key"` or `"auth": "none"` in the same metadata object.
//!
//! No Modal URL is fabricated here. The URL is entirely supplied by the operator.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::UsageQuota;

const CONFIG_KEY: &str = "modalQuotaEndpoint";
const DEFAULT_DISPLAY_NAME: &str = "Modal account spending";

/// A Modal account spend/remaining fetcher backed by an operator-declared endpoint.
#[derive(Debug, Clone, Copy, Default)]
pub struct Modal;

impl Modal {
    pub const ID: &str = "modal";
    pub const CONFIG_KEY: &str = CONFIG_KEY;

    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Modal {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        provider_id.eq_ignore_ascii_case(Self::ID)
            && account
                .extra
                .get(CONFIG_KEY)
                .is_some_and(|value| !value.is_null())
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let endpoint = endpoint(&ctx.account)?;
        let credential = credential(ctx, &endpoint.auth)?;
        let request = QuotaRequest::get(endpoint.url).header("Accept", "application/json");
        let request = match endpoint.auth.as_str() {
            "none" => request,
            "x-api-key" => request.header("x-api-key", credential),
            _ => request.bearer(&credential),
        };
        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "Modal quota endpoint answered {}",
                response.status
            )));
        }

        let body = response.json()?;
        let root = body.get("data").unwrap_or(&body);
        let Some(root) = root.as_object() else {
            return Err(Error::NotFound(
                "Modal quota endpoint did not return a JSON object".to_owned(),
            ));
        };

        let spend = number_field(root, &["spend", "used", "usage"])?.ok_or_else(|| {
            Error::NotFound("Modal quota endpoint reported no spend value".to_owned())
        })?;
        let remaining = number_field(root, &["remaining", "remaining_credits", "balance"])?
            .ok_or_else(|| {
                Error::NotFound("Modal quota endpoint reported no remaining value".to_owned())
            })?;
        let limit = number_field(root, &["limit", "total"])?;
        let reset = root
            .get("reset_at")
            .or_else(|| root.get("resetAt"))
            .cloned()
            .unwrap_or(Value::Null);
        let display_name = root
            .get("display_name")
            .or_else(|| root.get("displayName"))
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                root.get("currency")
                    .and_then(Value::as_str)
                    .filter(|value| !value.trim().is_empty())
                    .map_or_else(
                        || DEFAULT_DISPLAY_NAME.to_owned(),
                        |currency| format!("Modal account spending ({currency})"),
                    )
            });

        let total = limit.unwrap_or(spend + remaining);
        let quota = UsageQuota::from_usage(spend, total, &reset)
            .with_source(Self::ID)
            .with_display_name(display_name);
        Ok(quota)
    }
}

#[derive(Debug, Clone)]
struct Endpoint {
    url: String,
    auth: String,
}

fn endpoint(account: &QuotaAccount) -> Result<Endpoint> {
    let Some(value) = account.extra.get(CONFIG_KEY) else {
        return Err(Error::Config(format!(
            "Modal quota requires the account's `{CONFIG_KEY}` field"
        )));
    };

    let (raw_url, auth) = match value {
        Value::String(url) => (url.as_str(), "bearer"),
        Value::Object(object) => {
            let url = object.get("url").and_then(Value::as_str).unwrap_or("");
            let auth = object
                .get("auth")
                .and_then(Value::as_str)
                .unwrap_or("bearer");
            (url, auth)
        }
        _ => {
            return Err(Error::Config(format!(
                "the account's `{CONFIG_KEY}` must be a URL string or an object with a `url`"
            )))
        }
    };

    let url = raw_url.trim().to_owned();
    if url.is_empty() {
        return Err(Error::Config(format!(
            "the account's `{CONFIG_KEY}` is an empty url"
        )));
    }
    if !url.starts_with("https://") {
        return Err(Error::Config(format!(
            "the account's `{CONFIG_KEY}` must use an HTTPS URL"
        )));
    }

    let auth = match auth.to_ascii_lowercase().as_str() {
        "bearer" => "bearer",
        "x-api-key" => "x-api-key",
        "none" => "none",
        _ => "unknown",
    };
    if auth == "unknown" {
        return Err(Error::Config(format!(
            "the account's `{CONFIG_KEY}` has an unknown auth (use `bearer`, `x-api-key` or `none`)"
        )));
    }

    Ok(Endpoint {
        url,
        auth: auth.to_owned(),
    })
}

fn credential(ctx: &QuotaFetchContext, auth: &str) -> Result<String> {
    if auth == "none" {
        return Ok(String::new());
    }
    ctx.credential
        .as_ref()
        .map(|credential| credential.expose().to_owned())
        .filter(|credential| !credential.is_empty())
        .ok_or_else(|| Error::Config("Modal quota requires an account API key".to_owned()))
}

fn number_field(root: &serde_json::Map<String, Value>, names: &[&str]) -> Result<Option<f64>> {
    for name in names {
        if let Some(value) = root.get(*name) {
            let Some(number) = value.as_f64() else {
                return Err(Error::InvalidState(format!(
                    "Modal quota endpoint field `{name}` is not numeric"
                )));
            };
            if !number.is_finite() || number < 0.0 {
                return Err(Error::InvalidState(format!(
                    "Modal quota endpoint field `{name}` must be finite and non-negative"
                )));
            }
            return Ok(Some(number));
        }
    }
    Ok(None)
}
