use async_trait::async_trait;
use serde_json::{json, Value};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{to_number, QuotaRequest, QuotaResponse};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, UsageQuota};

pub const QWENCLOUD_GATEWAY: &str = "https://cs-data.qwencloud.com";
pub const ALIYUN_GATEWAY: &str = "https://bailian-singapore-cs.alibabacloud.com";
pub const GATEWAY_ACTION: &str = "IntlBroadScopeAspnGateway";
pub const ID: &str = "qwen-cloud-token-plan";

pub const COOKIE_FIELDS: [&str; 3] = ["qwenCloudCookie", "alibabaConsoleCookie", "cookie"];
pub const SEC_TOKEN_FIELDS: [&str; 2] = ["qwenCloudSecToken", "alibabaConsoleSecToken"];

#[derive(Debug, Clone, Copy, Default)]
pub struct Qwen;

impl Qwen {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Qwen {
    fn id(&self) -> &'static str {
        ID
    }

    fn supports(&self, _dialect: Dialect, provider_id: &str, _account: &QuotaAccount) -> bool {
        provider_id == ID
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let cookie = first_account_string(&ctx.account, &COOKIE_FIELDS).ok_or_else(|| {
            Error::Config("qwen token-plan quota requires a console session cookie".into())
        })?;
        let sec_token = first_account_string(&ctx.account, &SEC_TOKEN_FIELDS).unwrap_or_default();
        let aliyun = ctx.account.extra.get("consoleSite").and_then(Value::as_str) == Some("ALIYUN")
            || ctx.provider_id == "bailian-coding-plan"
            || ctx.provider_id == "alibaba"
            || ctx.provider_id == "alibaba-cn"
            || cookie.contains("login_aliyunid_ticket=");
        let (gateway, site, domain, origin) = if aliyun {
            (
                ALIYUN_GATEWAY,
                "ALIYUN",
                "modelstudio.console.alibabacloud.com",
                "https://modelstudio.console.alibabacloud.com",
            )
        } else {
            (
                QWENCLOUD_GATEWAY,
                "QWENCLOUD",
                "home.qwencloud.com",
                "https://home.qwencloud.com",
            )
        };

        let url = gateway_url(gateway, "usage");
        let body = gateway_form("usage", &sec_token, site, domain);
        let mut request = QuotaRequest::post_json(url, body)
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .header("Accept", "application/json")
            .header("Origin", origin)
            .header("Referer", format!("{origin}/"));
        request
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("content-type"));
        request.headers.push((
            "Content-Type".into(),
            "application/x-www-form-urlencoded".into(),
        ));
        request.timeout = Some(std::time::Duration::from_secs(8));
        let response = ctx.http.request(request).await?;
        if matches!(response.status, 401 | 403) {
            return Err(Error::Config(
                "qwen token-plan console session was unauthorized".into(),
            ));
        }
        let payload = parse_gateway_response(&response)?;
        let mut windows = parse_usage_windows(&payload);
        if windows.is_empty() {
            return Err(Error::NotFound(
                "qwen token-plan response contained no usage windows".into(),
            ));
        }
        windows.sort_by(|a, b| b.1.used.total_cmp(&a.1.used));
        let (primary_name, primary) = windows.first().expect("non-empty usage windows");
        let primary_name = primary_name.clone();
        let mut quota = primary
            .clone()
            .with_source(ID)
            .with_display_name("Qwen Token Plan");
        for (name, window) in windows {
            quota.details.push(QuotaDetail {
                name,
                used: window.used,
            });
        }
        quota.display_name = Some(format!("Qwen Token Plan ({primary_name})"));
        Ok(quota)
    }
}

fn first_account_string(account: &QuotaAccount, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        account
            .extra
            .get(*key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(ToOwned::to_owned)
    })
}

pub fn gateway_url(gateway: &str, endpoint: &str) -> String {
    let api = format!("zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/{endpoint}");
    format!(
        "{gateway}/data/api.json?product=sfm_bailian&action={GATEWAY_ACTION}&api={}",
        percent_encode(&api)
    )
}

pub fn gateway_form(endpoint: &str, sec_token: &str, site: &str, domain: &str) -> String {
    let api = format!("zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/{endpoint}");
    let params = json!({
        "Api": api,
        "V": "1.0",
        "Data": {
            "commodityCode": "sfm_tokenplansolo_public_intl",
            "cornerstoneParam": {
                "console": "ONE_CONSOLE",
                "consoleSite": site,
                "domain": domain,
                "productCode": "p_efm",
                "protocol": "V2",
                "xsp_lang": "en-US"
            }
        }
    })
    .to_string();
    [
        ("product", "sfm_bailian".to_owned()),
        ("action", GATEWAY_ACTION.to_owned()),
        ("sec_token", sec_token.to_owned()),
        ("region", "ap-southeast-1".to_owned()),
        ("params", params),
    ]
    .into_iter()
    .map(|(key, value)| format!("{key}={}", percent_encode(&value)))
    .collect::<Vec<_>>()
    .join("&")
}

fn percent_encode(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(byte as char);
        } else if byte == b' ' {
            encoded.push('+');
        } else {
            use std::fmt::Write as _;
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

pub fn parse_gateway_response(response: &QuotaResponse) -> Result<Value> {
    if !(200..300).contains(&response.status) {
        return Err(Error::InvalidState(format!(
            "qwen token-plan gateway returned HTTP {}",
            response.status
        )));
    }
    let value: Value = serde_json::from_slice(&response.body)
        .map_err(|_| Error::InvalidState("qwen token-plan gateway returned invalid JSON".into()))?;
    parse_gateway_envelope(&value).cloned().ok_or_else(|| {
        Error::InvalidState("qwen token-plan gateway envelope was not successful".into())
    })
}

pub fn parse_gateway_envelope(body: &Value) -> Option<&Value> {
    let code_ok = body
        .get("code")
        .is_some_and(|code| code.as_i64() == Some(200) || code.as_str() == Some("200"));
    if !code_ok {
        return None;
    }
    let inner = body.get("data")?.get("DataV2")?.get("data")?;
    if inner.get("code")?.as_str()? != "SUCCESS" || !inner.get("success")?.as_bool()? {
        return None;
    }
    inner.get("data")
}

pub fn parse_usage_windows(payload: &Value) -> Vec<(String, UsageQuota)> {
    [
        ("per5HourPercentage", "per5HourResetTime", "5h"),
        ("per1WeekPercentage", "per1WeekResetTime", "1w"),
    ]
    .into_iter()
    .filter_map(|(percentage, reset, label)| {
        let used_percent = to_number(payload.get(percentage))?;
        let used_percent = used_percent.clamp(0.0, 1.0);
        let reset_at = payload
            .get(reset)
            .and_then(crate::quota::types::parse_reset_time);
        let quota =
            UsageQuota::from_counts(used_percent * 100.0, 100.0, reset_at).with_display_name(label);
        Some((label.to_owned(), quota))
    })
    .collect()
}
