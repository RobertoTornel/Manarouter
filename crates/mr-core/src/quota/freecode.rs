//! Freecode workspace usage and funded-model allowances.
//!
//! Two authenticated workspace endpoints are read with DPoP signing:
//!
//! * `GET /api/workspace/usage?view=today` carries the shared daily allowance:
//!   `{ "usage": { "today": { "usedRatio": <number>, "resetsAt": <string> } } }`.
//! * `GET /api/workspace/funded-models?launches=1` carries optional promotion pools:
//!   `{ "models": [...], "defaultModel": "free", "promotion": { "model": "gemini-neon",
//!   "label": "Gemini Helium", "usedRatio": <number>, "available": true,
//!   "resetsAt": <string> }, "astraPromotion": { ... } }`.
//!
//! Despite the field name, `usedRatio` is the **consumed** ratio in `0..=1`, not a remaining
//! ratio. The bundled desktop UI renders `round(100 * (1 - usedRatio))` percent left, so this
//! fetcher converts it to `used = usedRatio * 100` on the normalised `0..=100` base. Missing or
//! malformed required fields are an error, never a fabricated zero: an absent ratio must not
//! render as an exhausted account.
//!
//! The daily allowance is the primary quota. Each optional promotion pool is attached as a
//! [`QuotaDetail`] row named by its model id, because [`UsageQuota`] carries one primary fraction.
//! `astraPromotion` is optional and is omitted when absent or malformed; its absence never
//! fabricates a pool. `models[].freeForNewChatsUntil` is a new-chat promotion rather than a
//! measured allowance, so it is not turned into a quota number.
//!
//! Requests need DPoP signing: the quota context carries the access token as the credential and
//! the private JWK in `dpop_key`. The key is only used to sign the proof; it is never logged.

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::oauth::freecode;
use crate::oauth::TokenSet;
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

/// Path appended to the configured API origin for the shared daily allowance.
pub const USAGE_PATH: &str = "/api/workspace/usage?view=today";
/// Path appended to the configured API origin for funded-model promotion pools.
pub const FUNDED_MODELS_PATH: &str = "/api/workspace/funded-models?launches=1";
/// The fetcher id, also stamped onto the `source` field of what it returns.
pub const SOURCE: &str = Freecode::ID;

/// Freecode workspace usage.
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

/// One parsed promotion allowance from the funded-models response.
#[derive(Debug, Clone, PartialEq)]
pub struct PoolQuota {
    /// Model id the pool is spent on (`gemini-neon`, `gpt-astra`, ...).
    pub model: String,
    /// Operator-facing label, falling back to the model id when absent.
    pub label: String,
    /// Whether upstream says the promotion is currently available.
    pub available: bool,
    /// Normalised consumed-percentage quota for this pool.
    pub quota: UsageQuota,
}

/// Promotion pools parsed from `GET /api/workspace/funded-models?launches=1`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FundedPools {
    /// The main promo allowance, currently Gemini Helium (`gemini-neon`).
    pub promotion: Option<PoolQuota>,
    /// The optional one-time Astra allowance when present and usable.
    pub astra_promotion: Option<PoolQuota>,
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
        let mut tokens = TokenSet::new(credential.expose());
        tokens.extra.insert("freecode_dpop_key".to_owned(), key);
        if let Some(installation) = ctx
            .account
            .extra
            .get(freecode::INSTALLATION_FIELD)
            .and_then(Value::as_str)
        {
            tokens.extra.insert(
                freecode::INSTALLATION_FIELD.to_owned(),
                Value::String(installation.to_owned()),
            );
        }

        let usage_url = format!("{origin}{USAGE_PATH}");
        let usage_request = signed_get(&tokens, &usage_url)?;
        let response = ctx.http.request(usage_request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "freecode usage endpoint answered HTTP {}",
                response.status
            )));
        }
        let usage_body = response.json()?;

        // The funded-model pools are optional enrichment: a broken or unauthorized promotion
        // endpoint must not hide the shared daily allowance that already answered.
        let funded_url = format!("{origin}{FUNDED_MODELS_PATH}");
        let funded_body = match signed_get(&tokens, &funded_url) {
            Ok(request) => {
                let request = request.header(freecode::EMBER_FALLBACK_HEADER, "1");
                match ctx.http.request(request).await {
                    Ok(response) if response.is_success() => response.json().ok(),
                    _ => None,
                }
            }
            Err(_) => None,
        };
        parse_quota(&usage_body, funded_body.as_ref())
    }
}

/// Build one DPoP-signed `GET`. The proof is produced per URL so its `htu` matches each endpoint.
fn signed_get(tokens: &TokenSet, url: &str) -> Result<QuotaRequest> {
    let headers = freecode::request_headers(tokens, "GET", url).map_err(|error| {
        Error::Config(format!(
            "could not sign the Freecode quota request: {error}"
        ))
    })?;
    let mut request = QuotaRequest::get(url.to_owned());
    for (name, value) in headers {
        let value = value.to_str().map_err(|_| {
            Error::Config("the Freecode request header was not valid HTTP text".to_owned())
        })?;
        request = request.header(name.as_str(), value);
    }
    Ok(request)
}

/// Parse a usage response body into the normalised daily quota.
///
/// Requires a numeric `usage.today.usedRatio` in `0..=1`. `usedRatio` is the **consumed** fraction,
/// so `0.25` means 25% used and 75% remaining. A missing or out-of-range ratio is an error rather
/// than an exhausted or full window.
pub fn parse_usage(body: &Value) -> Result<UsageQuota> {
    let today = body
        .get("usage")
        .and_then(|usage| usage.get("today"))
        .ok_or_else(|| {
            Error::NotFound("freecode usage payload carried no `usage.today` object".to_owned())
        })?;
    let used_ratio = usable_ratio(today.get("usedRatio")).ok_or_else(|| {
        Error::NotFound(
            "freecode usage payload carried no usable `usage.today.usedRatio`".to_owned(),
        )
    })?;
    let used = used_ratio * 100.0;
    let reset = today.get("resetsAt").cloned().unwrap_or(Value::Null);
    let quota = UsageQuota::from_counts(used, 100.0, parse_reset_time(&reset))
        .with_source(SOURCE)
        .with_display_name("Daily allowance");
    Ok(quota)
}

/// Parse the promotion pools from a funded-models response body.
///
/// A promotion object is only included when its `usedRatio` is a finite number in `0..=1`, its
/// model id is non-empty, and `available` is a boolean if present. Invalid optional pools are
/// skipped rather than turned into a fabricated zero. `astraPromotion` is optional.
pub fn parse_funded_models(body: &Value) -> FundedPools {
    let Some(object) = body.as_object() else {
        return FundedPools::default();
    };
    FundedPools {
        promotion: object
            .get("promotion")
            .and_then(|value| parse_pool(value, "promotion")),
        astra_promotion: object
            .get("astraPromotion")
            .and_then(|value| parse_pool(value, "astraPromotion")),
    }
}

fn parse_pool(value: &Value, fallback_label: &str) -> Option<PoolQuota> {
    let object = value.as_object()?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())?
        .to_owned();
    let used_ratio = usable_ratio(object.get("usedRatio"))?;
    let available = match object.get("available") {
        Some(value) => value.as_bool()?,
        None => true,
    };
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .unwrap_or(fallback_label)
        .to_owned();
    let reset = object.get("resetsAt").cloned().unwrap_or(Value::Null);
    let quota = UsageQuota::from_counts(used_ratio * 100.0, 100.0, parse_reset_time(&reset))
        .with_source(SOURCE)
        .with_display_name(label.clone());
    Some(PoolQuota {
        model,
        label,
        available,
        quota,
    })
}

fn usable_ratio(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|ratio| ratio.is_finite() && *ratio >= 0.0 && *ratio <= 1.0)
}

/// Combine the daily usage body with optional funded-model pools.
///
/// The daily allowance stays the primary quota because it is the shared base-model allowance. Each
/// usable promotion pool is preserved both as a [`QuotaDetail`] row named by its model id and as a
/// separate [`QuotaWindow`] carrying its own label, reset time, and remaining percentage, so the
/// panel displays normal and promotion pools distinctly and absent pools are never invented.
pub fn parse_quota(usage_body: &Value, funded_models: Option<&Value>) -> Result<UsageQuota> {
    let mut quota = parse_usage(usage_body)?;
    let daily_used = quota.used;
    let mut windows = vec![
        QuotaWindow::from_quota(WindowFamily::from_seconds(24 * 3600), &quota).with_key("daily"),
    ];
    quota = quota.with_detail(QuotaDetail {
        name: "daily".to_owned(),
        used: daily_used,
    });
    let pools = funded_models.map(parse_funded_models).unwrap_or_default();
    if let Some(promotion) = pools.promotion {
        windows.push(
            QuotaWindow::from_quota(WindowFamily::from_seconds(7 * 24 * 3600), &promotion.quota)
                .with_key(promotion.model.clone()),
        );
        quota = quota.with_detail(QuotaDetail {
            name: promotion.model,
            used: promotion.quota.used,
        });
    }
    if let Some(astra) = pools.astra_promotion {
        windows.push(
            QuotaWindow::from_quota(WindowFamily::from_seconds(7 * 24 * 3600), &astra.quota)
                .with_key(astra.model.clone()),
        );
        quota = quota.with_detail(QuotaDetail {
            name: astra.model,
            used: astra.quota.used,
        });
    }
    Ok(quota.with_windows(windows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::http::{QuotaHttp, QuotaRequest, QuotaResponse};
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct FakeHttp {
        responses: Mutex<Vec<(String, QuotaResponse)>>,
        requests: Mutex<Vec<QuotaRequest>>,
    }

    #[async_trait]
    impl QuotaHttp for FakeHttp {
        async fn request(&self, request: QuotaRequest) -> Result<QuotaResponse> {
            self.requests.lock().unwrap().push(request.clone());
            let mut responses = self.responses.lock().unwrap();
            if let Some(index) = responses
                .iter()
                .position(|(needle, _)| request.url.ends_with(needle))
            {
                return Ok(responses.remove(index).1);
            }
            Ok(QuotaResponse {
                status: 404,
                headers: Vec::new(),
                body: bytes::Bytes::new(),
            })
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

    fn captured_usage() -> Value {
        serde_json::json!({
            "usage": {
                "today": {
                    "usedRatio": 0.0173485,
                    "resetsAt": "2026-12-21T19:39:01.368Z"
                }
            }
        })
    }

    fn captured_funded() -> Value {
        serde_json::json!({
            "models": [
                {"id": "free", "label": "DeepSeek 4.1 Flash 12-14"},
                {"id": "gemini-neon", "label": "Gemini Helium"}
            ],
            "defaultModel": "free",
            "promotion": {
                "model": "gemini-neon",
                "label": "Gemini Helium",
                "usedRatio": 0.3189362,
                "available": true,
                "resetsAt": "2026-12-27T14:57:31.706Z"
            }
        })
    }

    #[test]
    fn parse_usage_treats_used_ratio_as_consumed_percentage() {
        let quota = parse_usage(&serde_json::json!({
            "usage": {"today": {"usedRatio": 0.25, "resetsAt": "2030-01-02T03:04:05Z"}}
        }))
        .unwrap();
        assert_eq!(quota.used, 25.0);
        assert_eq!(quota.total, 100.0);
        assert_eq!(quota.remaining, 75.0);
        assert_eq!(quota.remaining_percentage, 75.0);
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
            serde_json::json!({"usage": {"today": {"usedRatio": null}}}),
        ] {
            assert!(parse_usage(&body).is_err(), "{body}");
        }
    }

    #[test]
    fn parse_quota_preserves_separate_daily_and_promotion_pools() {
        let quota = parse_quota(&captured_usage(), Some(&captured_funded())).unwrap();
        assert!((quota.used - 1.73485).abs() < 1e-9);
        assert!((quota.remaining_percentage - 98.26515).abs() < 1e-9);
        assert_eq!(quota.display_name.as_deref(), Some("Daily allowance"));
        assert_eq!(quota.details.len(), 2);
        assert_eq!(quota.details[0].name, "daily");
        assert!((quota.details[0].used - 1.73485).abs() < 1e-9);
        assert_eq!(quota.details[1].name, "gemini-neon");
        assert!((quota.details[1].used - 31.89362).abs() < 1e-9);
        assert_eq!(quota.windows.len(), 2);
        assert_eq!(quota.windows[0].key.as_deref(), Some("daily"));
        assert_eq!(
            quota.windows[0].display_name.as_deref(),
            Some("Daily allowance")
        );
        assert!((quota.windows[0].used - 1.73485).abs() < 1e-9);
        assert_eq!(quota.windows[1].key.as_deref(), Some("gemini-neon"));
        assert_eq!(
            quota.windows[1].display_name.as_deref(),
            Some("Gemini Helium")
        );
        assert!((quota.windows[1].used - 31.89362).abs() < 1e-9);
        assert!(quota.windows[1].reset_at.is_some());
    }

    #[test]
    fn funded_models_handles_absent_and_malformed_astra_and_promotion() {
        let pools = parse_funded_models(&captured_funded());
        assert!(pools.promotion.is_some());
        assert!(pools.astra_promotion.is_none());

        let with_astra = serde_json::json!({
            "promotion": {
                "model": "gemini-neon",
                "label": "Gemini Helium",
                "usedRatio": 0.5,
                "available": true
            },
            "astraPromotion": {
                "model": "gpt-astra",
                "label": "GPT-6.3 Astra",
                "usedRatio": 0.25,
                "available": false,
                "resetsAt": "2030-01-02T03:04:05Z"
            }
        });
        let pools = parse_funded_models(&with_astra);
        assert_eq!(pools.astra_promotion.as_ref().unwrap().model, "gpt-astra");
        assert!(!pools.astra_promotion.as_ref().unwrap().available);
        assert_eq!(pools.astra_promotion.as_ref().unwrap().quota.used, 25.0);
        let quota = parse_quota(&captured_usage(), Some(&with_astra)).unwrap();
        assert_eq!(quota.details.len(), 3);
        assert_eq!(quota.details[2].name, "gpt-astra");
        assert_eq!(quota.windows.len(), 3);
        assert_eq!(quota.windows[2].key.as_deref(), Some("gpt-astra"));
        assert_eq!(
            quota.windows[2].display_name.as_deref(),
            Some("GPT-6.3 Astra")
        );

        for malformed in [
            serde_json::json!({"promotion": {"model": "gemini-neon", "usedRatio": 1.5}}),
            serde_json::json!({"promotion": {"model": "gemini-neon", "usedRatio": "0.5"}}),
            serde_json::json!({"promotion": {"model": "gemini-neon", "usedRatio": 0.5, "available": "yes"}}),
            serde_json::json!({"promotion": {"usedRatio": 0.5, "available": true}}),
            serde_json::json!({"promotion": null, "astraPromotion": null}),
        ] {
            let pools = parse_funded_models(&malformed);
            assert!(pools.promotion.is_none(), "{malformed}");
            assert!(pools.astra_promotion.is_none(), "{malformed}");
            let quota = parse_quota(&captured_usage(), Some(&malformed)).unwrap();
            assert_eq!(quota.details.len(), 1, "{malformed}");
        }
    }

    #[tokio::test]
    async fn fetch_signs_both_endpoints_with_dpop_and_keeps_pools_separate() {
        let http = Arc::new(FakeHttp {
            responses: Mutex::new(vec![
                (
                    USAGE_PATH.to_owned(),
                    QuotaResponse {
                        status: 200,
                        headers: Vec::new(),
                        body: bytes::Bytes::from(captured_usage().to_string()),
                    },
                ),
                (
                    FUNDED_MODELS_PATH.to_owned(),
                    QuotaResponse {
                        status: 200,
                        headers: Vec::new(),
                        body: bytes::Bytes::from(captured_funded().to_string()),
                    },
                ),
            ]),
            requests: Mutex::new(Vec::new()),
        });
        let mut account = QuotaAccount::new();
        account.oauth = true;
        let ctx = QuotaFetchContext::new("freecode", Dialect::Freecode, http.clone())
            .with_account(account)
            .with_credential("atomic")
            .with_dpop_key(key_fixture());
        let quota = Freecode::new().fetch(&ctx).await.unwrap();
        assert!((quota.used - 1.73485).abs() < 1e-9);
        assert_eq!(quota.details.len(), 2);
        assert_eq!(quota.details[1].name, "gemini-neon");

        let requests = http.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        for request in requests.iter() {
            assert_eq!(request.method.as_str(), "GET");
            assert!(
                request.url.ends_with(USAGE_PATH) || request.url.ends_with(FUNDED_MODELS_PATH),
                "{}",
                request.url
            );
            let auth = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.as_str());
            assert_eq!(auth, Some("DPoP atomic"));
            let accept = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("accept"))
                .map(|(_, value)| value.as_str());
            assert_eq!(accept, Some("application/json"));
            let ember = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(freecode::EMBER_FALLBACK_HEADER))
                .map(|(_, value)| value.as_str());
            if request.url.ends_with(FUNDED_MODELS_PATH) {
                assert_eq!(ember, Some("1"));
            } else {
                assert_eq!(ember, None);
            }
            let proof = request
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("dpop"))
                .map(|(_, value)| value.as_str())
                .expect("DPoP proof header");
            assert_eq!(proof.split('.').count(), 3);
        }
        assert!(requests
            .iter()
            .any(|request| request.url.ends_with(USAGE_PATH)));
        assert!(requests
            .iter()
            .any(|request| request.url.ends_with(FUNDED_MODELS_PATH)));
    }

    #[tokio::test]
    async fn fetch_keeps_daily_quota_when_funded_models_fails() {
        let http = Arc::new(FakeHttp {
            responses: Mutex::new(vec![(
                USAGE_PATH.to_owned(),
                QuotaResponse {
                    status: 200,
                    headers: Vec::new(),
                    body: bytes::Bytes::from(captured_usage().to_string()),
                },
            )]),
            requests: Mutex::new(Vec::new()),
        });
        let mut account = QuotaAccount::new();
        account.oauth = true;
        let ctx = QuotaFetchContext::new("freecode", Dialect::Freecode, http)
            .with_account(account)
            .with_credential("atomic")
            .with_dpop_key(key_fixture());
        let quota = Freecode::new().fetch(&ctx).await.unwrap();
        assert_eq!(quota.details.len(), 1);
        assert_eq!(quota.details[0].name, "daily");
    }

    #[test]
    fn token_fixture_is_usable_for_signing() {
        let tokens = token_set(key_fixture());
        let headers =
            freecode::request_headers(&tokens, "GET", "https://api.freecode.sh/x").unwrap();
        assert!(!headers.is_empty());
    }
}
