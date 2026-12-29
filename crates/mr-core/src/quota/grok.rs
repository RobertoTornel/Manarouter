use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{UsageQuota, WindowFamily};

pub const ID: &str = "xai-oauth";

pub const XAI_OAUTH_PROVIDER_IDS: [&str; 2] = ["xai-oauth", "xao"];

pub const BILLING_URL: &str = "https://cli-chat-proxy.grok.com/v1/billing?format=credits";

pub const WINDOW_KEY: &str = "weekly";

pub const WINDOW_FAMILY: WindowFamily = WindowFamily::Weekly1w;

#[derive(Debug, Clone, Copy, Default)]
pub struct Grok;

impl Grok {
    pub fn new() -> Self {
        Self
    }
}

pub fn parse_billing(body: &Value) -> Result<UsageQuota> {
    let config = body
        .get("config")
        .ok_or_else(|| Error::NotFound("grok billing response has no `config` object".into()))?;

    let percent = to_number(
        config
            .get("creditUsagePercent")
            .or_else(|| config.get("credit_usage_percent")),
    )
    .ok_or_else(|| {
        Error::NotFound(
            "grok billing response has no numeric `creditUsagePercent`; refusing to report 0 used"
                .into(),
        )
    })?;
    if !percent.is_finite() {
        return Err(Error::InvalidState(
            "grok billing response has a non-finite `creditUsagePercent`".into(),
        ));
    }

    let used = percent.clamp(0.0, 100.0).round();

    let reset = config
        .get("currentPeriod")
        .and_then(|period| period.get("end"))
        .or_else(|| config.get("billingPeriodEnd"))
        .cloned()
        .unwrap_or(Value::Null);

    Ok(UsageQuota::from_usage(used, 100.0, &reset)
        .with_source(ID)
        .with_display_name("Grok weekly credits"))
}

#[async_trait]
impl QuotaFetcher for Grok {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        XAI_OAUTH_PROVIDER_IDS.contains(&provider_id)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(format!(
                    "provider {:?} has no OAuth access token; the Grok billing endpoint needs one \
                     (there is no API-key quota endpoint)",
                    ctx.provider_id
                ))
            })?;

        let request = QuotaRequest::get(BILLING_URL)
            .bearer(credential.expose())
            .header("Accept", "application/json");
        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(Error::InvalidState(format!(
                "grok billing endpoint returned HTTP {}",
                response.status
            )));
        }
        parse_billing(&response.json()?)
    }
}
