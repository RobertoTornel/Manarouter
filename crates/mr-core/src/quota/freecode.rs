//! Freecode workspace usage (`GET /api/workspace/usage?view=today`).
//!
//! The upstream response is `{ "usage": { "today": { "usedRatio": <number>, "resetsAt": <string> } } }`.
//! Despite the field name, `usedRatio` is the **remaining** ratio in `0..=1`; this fetcher
//! converts it to `used = 1 - usedRatio` on the normalised `0..=100` base. Missing or malformed
//! fields are an error, never a fabricated zero: an absent ratio must not render as an exhausted
//! account.
//!
//! Requests need DPoP signing: the quota context carries the access token as the credential and
//! the private JWK in `dpop_key`. The key is only used to sign the proof; it is never logged.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::oauth::freecode;
use crate::oauth::TokenSet;
use crate::quota::http::{QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, UsageQuota};

/// Path appended to the configured API origin.
pub const USAGE_PATH: &str = "/api/workspace/usage?view=today";
/// The fetcher id, also stamped onto the `source` field of what it returns.
pub const SOURCE: &str = Freecode::ID;

/// Freecode workspace daily usage.
#[derive(Debug, Clone, Copy, Default)]
pub struct Freecode;

impl Freecode {
    /// The fetcher id, and the provider id this fetcher claims.
    pub const ID: &str = "freecode";

    /// A stateless fetcher; `Arc`-shared by the registry.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Freecode {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        account.oauth && (provider_id == Self::ID || dialect == Dialect::Freecode)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config("freecode quota requires an OAuth credential".to_owned())
            })?;
        let key = ctx.dpop_key.clone().ok_or_else(|| {
            Error::Config(
                "freecode quota requires the credential's DPoP key; sign the account in again"
                    .to_owned(),
            )
        })?;
        let origin = freecode::api_origin()?;
        let url = format!("{origin}{USAGE_PATH}");

        let mut tokens = TokenSet::new(credential.expose());
        tokens.extra.insert("freecode_dpop_key".to_owned(), key);
        let headers = freecode::request_headers(&tokens, "GET", &url).map_err(|error| {
            Error::Config(format!(
                "could not sign the Freecode quota request: {error}"
            ))
        })?;

        let mut request = QuotaRequest::get(url);
        for (name, value) in headers {
            let value = value.to_str().map_err(|_| {
                Error::Config("the Freecode request header was not valid HTTP text".to_owned())
            })?;
            request = request.header(name.as_str(), value);
        }

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "freecode usage endpoint answered HTTP {}",
                response.status
            )));
        }
        let body = response.json()?;
        parse_usage(&body)
    }
}

/// Parse a usage response body into the normalised quota shape.
///
/// Requires a numeric `usage.today.usedRatio` in `0..=1`. A missing or out-of-range ratio is an
/// error rather than an exhausted or full window.
pub fn parse_usage(body: &Value) -> Result<UsageQuota> {
    let today = body
        .get("usage")
        .and_then(|usage| usage.get("today"))
        .ok_or_else(|| {
            Error::NotFound("freecode usage payload carried no `usage.today` object".to_owned())
        })?;
    let remaining_ratio = today
        .get("usedRatio")
        .and_then(Value::as_f64)
        .filter(|ratio| ratio.is_finite() && *ratio >= 0.0 && *ratio <= 1.0)
        .ok_or_else(|| {
            Error::NotFound(
                "freecode usage payload carried no usable `usage.today.usedRatio`".to_owned(),
            )
        })?;
    let used = (1.0 - remaining_ratio) * 100.0;
    let reset = today.get("resetsAt").cloned().unwrap_or(Value::Null);
    let quota = UsageQuota::from_counts(used, 100.0, parse_reset_time(&reset))
        .with_source(SOURCE)
        .with_display_name("today");
    Ok(quota)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::http::{QuotaHttp, QuotaRequest};
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct FakeHttp {
        response: QuotaResponse,
        requests: Mutex<Vec<QuotaRequest>>,
    }

    #[async_trait]
    impl QuotaHttp for FakeHttp {
        async fn request(&self, request: QuotaRequest) -> Result<QuotaResponse> {
            self.requests.lock().unwrap().push(request);
            Ok(self.response.clone())
        }
    }

    fn key_fixture() -> Value {
        // A valid P-256 private JWK generated through the same signer the platform uses.
        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &ring::rand::SystemRandom::new(),
        )
        .unwrap();
        let legacy = base64::Engine::encode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            pkcs8.as_ref(),
        );
        Value::String(legacy)
    }

    fn token_set(key: Value) -> TokenSet {
        let mut tokens = TokenSet::new("atomic");
        tokens.extra.insert("freecode_dpop_key".to_owned(), key);
        tokens
    }

    #[test]
    fn parse_usage_turns_a_remaining_ratio_into_used_percentage() {
        let quota = parse_usage(&serde_json::json!({
            "usage": {"today": {"usedRatio": 0.25, "resetsAt": "2030-01-02T03:04:05Z"}}
        }))
        .unwrap();
        assert_eq!(quota.used, 75.0);
        assert_eq!(quota.total, 100.0);
        assert_eq!(quota.remaining, 25.0);
        assert_eq!(quota.remaining_percentage, 25.0);
        assert!(quota.reset_at.is_some());
        assert_eq!(quota.source.as_deref(), Some("freecode"));
    }

    #[test]
    fn parse_usage_rejects_missing_or_out_of_range_ratio() {
        for body in [
            serde_json::json!({}),
            serde_json::json!({"usage": {"today": {}}}),
            serde_json::json!({"usage": {"today": {"usedRatio": 1.5}}}),
            serde_json::json!({"usage": {"today": {"usedRatio": "0.5"}}}),
        ] {
            assert!(parse_usage(&body).is_err(), "{body}");
        }
    }

    #[tokio::test]
    async fn fetch_signs_the_request_with_dpop_and_identity_headers() {
        let body = serde_json::json!({
            "usage": {"today": {"usedRatio": 1.0, "resetsAt": "2030-01-02T03:04:05Z"}}
        });
        let http = Arc::new(FakeHttp {
            response: QuotaResponse {
                status: 200,
                headers: Vec::new(),
                body: bytes::Bytes::from(body.to_string()),
            },
            requests: Mutex::new(Vec::new()),
        });
        let mut account = QuotaAccount::new();
        account.oauth = true;
        let ctx = QuotaFetchContext::new("freecode", Dialect::Freecode, http.clone())
            .with_account(account)
            .with_credential("atomic")
            .with_dpop_key(key_fixture());
        let quota = Freecode::new().fetch(&ctx).await.unwrap();
        assert_eq!(quota.used, 0.0);
        assert_eq!(quota.remaining, 100.0);

        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.method.as_str(), "GET");
        assert!(request.url.ends_with("/api/workspace/usage?view=today"));
        let auth = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.as_str());
        assert_eq!(auth, Some("DPoP atomic"));
        let proof = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("dpop"))
            .map(|(_, value)| value.as_str())
            .expect("DPoP proof header");
        assert_eq!(proof.split('.').count(), 3);
    }

    #[test]
    fn token_fixture_is_usable_for_signing() {
        let tokens = token_set(key_fixture());
        let headers =
            freecode::request_headers(&tokens, "GET", "https://api.freecode.sh/x").unwrap();
        assert!(!headers.is_empty());
    }
}
