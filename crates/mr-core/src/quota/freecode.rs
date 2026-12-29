use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::oauth::freecode::{models_request, usage_request, INSTALLATION_FIELD};
use crate::oauth::TokenSet;
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{parse_reset_time, QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

const SOURCE: &str = "freecode";
const DAILY_DISPLAY: &str = "Daily allowance";
const DAILY_KEY: &str = "daily";
const DAILY_SECONDS: u64 = 24 * 60 * 60;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, Copy, Default)]
pub struct Freecode;

impl Freecode {
    pub const ID: &str = "freecode";

    pub fn new() -> Self {
        Self
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PromotionPool {
    pub model: String,
    pub label: String,
    pub used_ratio: f64,
    pub available: bool,
    pub reset_at: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FundedModelPools {
    pub models: Vec<String>,
    pub promotion: Option<PromotionPool>,
    pub astra_promotion: Option<PromotionPool>,
    pub ergo_voucher: Option<PromotionPool>,
}

fn valid_ratio(value: Option<&Value>) -> Option<f64> {
    let ratio = value?.as_f64()?;
    (ratio.is_finite() && (0.0..=1.0).contains(&ratio)).then_some(ratio)
}

fn parse_promotion_pool(value: Option<&Value>) -> Option<PromotionPool> {
    let object = value?.as_object()?;
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let used_ratio = valid_ratio(object.get("usedRatio"))?;
    let available = object.get("available").and_then(Value::as_bool)?;
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| model.clone());
    let reset_at = object.get("resetsAt").and_then(parse_reset_time);
    Some(PromotionPool {
        model,
        label,
        used_ratio,
        available,
        reset_at,
    })
}

fn parse_ergo_voucher_pool(value: Option<&Value>) -> Option<PromotionPool> {
    let voucher = value?.as_object()?;
    let model = voucher
        .get("modelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let active = voucher.get("activeVoucher")?.as_object()?;
    let used_ratio = valid_ratio(active.get("usedRatio"))?;
    let exhausted = active.get("exhausted").and_then(Value::as_bool)?;
    let reset_at = active.get("expiresAt").and_then(parse_reset_time);
    Some(PromotionPool {
        model,
        label: "Ergo".to_owned(),
        used_ratio,
        available: !exhausted,
        reset_at,
    })
}

pub fn parse_usage(payload: &Value) -> Result<UsageQuota> {
    let today = payload
        .get("usage")
        .and_then(|u| u.get("today"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Error::InvalidState("freecode quota: usage.today is missing".to_owned())
        })?;
    let ratio = valid_ratio(today.get("usedRatio")).ok_or_else(|| {
        Error::InvalidState("freecode quota: usage.today.usedRatio is missing or invalid".to_owned())
    })?;
    let used = ratio * 100.0;
    let reset_at = today.get("resetsAt").and_then(parse_reset_time);
    let mut quota = UsageQuota::from_counts(used, 100.0, reset_at)
        .with_source(SOURCE)
        .with_display_name(DAILY_DISPLAY)
        .with_unit("%");
    let mut daily_window =
        QuotaWindow::from_quota(WindowFamily::Other { secs: DAILY_SECONDS }, &quota)
            .with_key(DAILY_KEY);
    daily_window.display_name = Some(DAILY_DISPLAY.to_owned());
    quota.windows = vec![daily_window];
    quota.details = vec![QuotaDetail {
        name: DAILY_KEY.to_owned(),
        used: quota.used,
    }];
    Ok(quota)
}

pub fn parse_funded_models(payload: &Value) -> FundedModelPools {
    let models = payload
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("id").and_then(Value::as_str))
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    FundedModelPools {
        models,
        promotion: parse_promotion_pool(payload.get("promotion")),
        astra_promotion: parse_promotion_pool(payload.get("astraPromotion")),
        ergo_voucher: parse_ergo_voucher_pool(payload.get("ergoVoucher")),
    }
}

pub fn parse_quota(usage_payload: &Value, funded_payload: Option<&Value>) -> Result<UsageQuota> {
    let mut quota = parse_usage(usage_payload)?;
    let Some(funded_payload) = funded_payload else {
        return Ok(quota);
    };
    let pools = parse_funded_models(funded_payload);
    if !pools.models.is_empty() {
        quota = quota.with_available_models(pools.models);
    }
    for pool in [pools.promotion, pools.astra_promotion, pools.ergo_voucher]
        .into_iter()
        .flatten()
    {
        let used = pool.used_ratio * 100.0;
        let pool_quota = UsageQuota::from_counts(used, 100.0, pool.reset_at).with_unit("%");
        let mut window = QuotaWindow::from_quota(WindowFamily::Weekly1w, &pool_quota)
            .with_key(pool.model.clone());
        window.display_name = Some(pool.label);
        quota.windows.push(window);
        quota.details.push(QuotaDetail {
            name: pool.model,
            used: pool_quota.used,
        });
    }
    Ok(quota)
}

fn build_tokens(ctx: &QuotaFetchContext) -> Result<TokenSet> {
    let credential = ctx
        .credential
        .as_ref()
        .filter(|c| !c.is_empty())
        .ok_or_else(|| {
            Error::Config(
                "freecode quota: the account has no OAuth credential to present".to_owned(),
            )
        })?;
    let dpop_key = ctx.dpop_key.clone().ok_or_else(|| {
        Error::Config("freecode quota: the account has no DPoP key to sign requests".to_owned())
    })?;
    let mut tokens = TokenSet::new(credential.expose());
    tokens.extra.insert("freecode_dpop_key".into(), dpop_key);
    if let Some(inst) = ctx.account.extra.get(INSTALLATION_FIELD) {
        tokens
            .extra
            .insert(INSTALLATION_FIELD.into(), inst.clone());
    }
    Ok(tokens)
}

fn quota_request(url: String, headers: Vec<(String, String)>) -> QuotaRequest {
    let mut request = QuotaRequest::get(url).timeout(TIMEOUT);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

#[async_trait]
impl QuotaFetcher for Freecode {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn supports(&self, dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        account.oauth && (dialect == Dialect::Freecode || provider_id == Self::ID)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let tokens = build_tokens(ctx)?;
        let (usage_url, usage_headers) = usage_request(&tokens)?;
        let usage_reply = ctx
            .http
            .request(quota_request(usage_url, usage_headers))
            .await?;
        if !usage_reply.is_success() {
            return Err(Error::InvalidState(format!(
                "freecode quota: usage endpoint returned HTTP {}",
                usage_reply.status
            )));
        }
        let usage_json = usage_reply.json()?;

        let funded_json = match models_request(&tokens) {
            Ok((models_url, models_headers)) => match ctx
                .http
                .request(quota_request(models_url, models_headers))
                .await
            {
                Ok(reply) if reply.is_success() => reply.json().ok(),
                _ => None,
            },
            Err(_) => None,
        };

        parse_quota(&usage_json, funded_json.as_ref())
    }
}
