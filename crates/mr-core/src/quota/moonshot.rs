use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{declared_base_url, to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::UsageQuota;

pub const ID: &str = "moonshot";

pub const OPEN_PLATFORM_HOSTS: [&str; 2] = ["api.moonshot.cn", "api.moonshot.ai"];

#[derive(Debug, Clone, Copy, Default)]
pub struct Moonshot;

impl Moonshot {
    pub fn new() -> Self {
        Self
    }
}

pub fn parse_origin(base_url: Option<&str>) -> Option<String> {
    let raw = base_url?.trim();
    if raw.is_empty() {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return None;
    }
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (authority, None),
    };
    let host = host.to_ascii_lowercase();
    if !OPEN_PLATFORM_HOSTS.contains(&host.as_str()) {
        return None;
    }
    match port {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}

pub fn parse_balance(body: &Value) -> Result<f64> {
    let code = body.get("code").and_then(|code| match code {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        _ => None,
    });
    if let Some(code) = code {
        if code != 0 {
            let message = body
                .get("message")
                .or_else(|| body.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or("no message");
            return Err(Error::InvalidState(format!(
                "moonshot balance envelope failed with code {code}: {message}"
            )));
        }
    }

    let data = body
        .get("data")
        .ok_or_else(|| Error::NotFound("moonshot balance response has no `data` object".into()))?;
    let available = to_number(data.get("available_balance"))
        .or_else(|| to_number(data.get("availableBalance")))
        .ok_or_else(|| {
            Error::NotFound(
                "moonshot balance response has no numeric `available_balance`; refusing to report 0"
                    .into(),
            )
        })?;
    if !available.is_finite() {
        return Err(Error::InvalidState(
            "moonshot balance response has a non-finite `available_balance`".into(),
        ));
    }
    Ok(available)
}

pub fn balance_quota(available: f64) -> UsageQuota {
    let mut quota = UsageQuota::unlimited();
    quota.remaining = available;
    quota
        .with_source(ID)
        .with_display_name("Moonshot Open Platform")
}

#[async_trait]
impl QuotaFetcher for Moonshot {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        match provider_id {
            "moonshot" | "moonshot-ai" => true,
            "kimi" => parse_origin(declared_base_url(account)).is_some(),
            _ => false,
        }
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let base_url = declared_base_url(&ctx.account).or(ctx.base_url.as_deref());
        let origin = parse_origin(base_url).ok_or_else(|| {
            Error::Config(format!(
                "provider {:?} needs an account base URL on one of {OPEN_PLATFORM_HOSTS:?} to read the \
                 Moonshot prepaid balance; there is no cross-region fallback",
                ctx.provider_id
            ))
        })?;

        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "provider {:?} has no credential; the Moonshot balance endpoint needs a bearer key",
                    ctx.provider_id
                ))
            })?;

        let url = format!("{origin}/v1/users/me/balance");
        let request = QuotaRequest::get(url)
            .bearer(credential.expose())
            .header("Accept", "application/json");
        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "moonshot balance endpoint returned HTTP {}",
                response.status
            )));
        }
        Ok(balance_quota(parse_balance(&response.json()?)?))
    }
}
