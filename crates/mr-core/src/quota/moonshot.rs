//! Moonshot Open Platform prepaid balance.
//!
//! Ported from OmniRoute's `open-sse/services/moonshotQuotaFetcher.ts` and
//! `open-sse/services/usage/moonshotOpenPlatform.ts` (MIT, © 2026 diegosouzapw).
//!
//! # Why this one is not a window
//!
//! Moonshot Open Platform is **prepaid**: it does not report a 5-hour or weekly window at all, only
//! a wallet balance. Passing that through [`crate::quota::window::WindowFamily`] would invent a
//! duration the upstream never stated, so the balance is returned with
//! [`UsageQuota::unlimited`] and the balance in `remaining` — no window, no percentage.
//!
//! # The host rule
//!
//! The origin comes from the account's **configured base URL**, and there is deliberately **no
//! `.ai` fallback for a `.cn` key** (or vice versa): a prepaid key belongs to exactly one platform,
//! and guessing would send a `.cn` credential to the international host. Only `api.moonshot.cn` and
//! `api.moonshot.ai` are recognised; anything else is an `Err` naming the problem rather than a
//! request to the wrong wallet.
//!
//! # Response envelope
//!
//! ```json
//! { "code": 0, "data": { "available_balance": 12.5, "voucher_balance": 2.5, "cash_balance": 10 } }
//! ```
//!
//! A non-zero `code` arrives inside HTTP 200, so it is checked explicitly: an envelope-level
//! failure is an [`Error::InvalidState`], never a `0.00` balance.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{declared_base_url, to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::UsageQuota;

/// Fetcher id, stamped onto [`UsageQuota::source`].
pub const ID: &str = "moonshot";

/// The only hosts a Moonshot Open Platform prepaid key may be sent to.
pub const OPEN_PLATFORM_HOSTS: [&str; 2] = ["api.moonshot.cn", "api.moonshot.ai"];

/// The Moonshot Open Platform balance fetcher.
#[derive(Debug, Clone, Copy, Default)]
pub struct Moonshot;

impl Moonshot {
    /// A fetcher with no configuration of its own.
    pub fn new() -> Self {
        Self
    }
}

/// Reduce a configured base URL to `scheme://host[:port]` when it names a recognised Moonshot
/// Open Platform host.
///
/// `None` for a missing URL, a URL without an http(s) scheme, an unparsable URL, or any other
/// host — the caller turns that into an error rather than a fallback, because falling back to the
/// other region would send the credential to the wrong platform.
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
    // The authority ends at the first `/`, `?` or `#`.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() {
        return None;
    }
    // Strip any userinfo, then split off an optional port.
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

/// Read the balance out of a `/v1/users/me/balance` envelope.
///
/// Pure, so it is tested against captured JSON with no socket. `code != 0` is an error: the
/// envelope failed even though the HTTP status was 200.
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

/// Turn a balance into the no-cap quota shape: no window, no fraction, balance as `remaining`.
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
            // A `kimi` provider is the Open Platform only when its declared base URL says so;
            // `api.kimi.com/coding` is the Coding Plan and belongs to the Kimi fetcher.
            "kimi" => parse_origin(declared_base_url(account)).is_some(),
            _ => false,
        }
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        // `supports` selects on the account's declared base URL (a `kimi` account is the Open
        // Platform only when that URL is a Moonshot host), so the same source must be preferred
        // here; `ctx.base_url` is only a fallback for providers that carry it at provider level.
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
