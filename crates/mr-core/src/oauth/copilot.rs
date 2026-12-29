use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::time::Duration;

use super::flow::Http;
use super::refresh::{endpoint_failure, oauth_error_code, oauth_failure};
use super::{
    header, oauth_error, AccountIdentity, DeviceAuthorization, DevicePoll, OAuthPlatform,
    RedirectPorts, TokenSet,
};
use crate::error::Result;
use crate::ids::Millis;
use crate::published::{github, COPILOT_CLIENT_ID};

pub struct Copilot;

impl Copilot {
    pub const ID: &'static str = "github-copilot";
}

const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;

const DEFAULT_DEVICE_LIFETIME_SECS: u64 = 900;

const DEFAULT_SESSION_SECS: i64 = 1800;

const DEFAULT_API_HOST: &str = "https://api.githubcopilot.com";

const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

const MINT_API_VERSION: &str = crate::quota::github::GITHUB_API_VERSION;

fn device_request_body() -> String {
    json!({
        "client_id": COPILOT_CLIENT_ID,
        "scope": "read:user",
    })
    .to_string()
}

fn poll_request_body(device_code: &str) -> String {
    json!({
        "client_id": COPILOT_CLIENT_ID,
        "device_code": device_code,
        "grant_type": DEVICE_GRANT,
    })
    .to_string()
}

fn parse_device_authorization(status: u16, body: &str) -> Result<DeviceAuthorization> {
    if let Some((class, detail)) = endpoint_failure(status, body) {
        return Err(oauth_failure(class, Copilot::ID, detail));
    }
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("GitHub device response is not JSON: {e}")))?;
    let device_code = value
        .get("device_code")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("GitHub device response has no device_code"))?
        .to_owned();
    let user_code = value
        .get("user_code")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("GitHub device response has no user_code"))?
        .to_owned();
    let verification_uri = value
        .get("verification_uri")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("GitHub device response has no verification_uri"))?
        .to_owned();
    let verification_uri_complete = value
        .get("verification_uri_complete")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_DEVICE_LIFETIME_SECS);
    let interval = value
        .get("interval")
        .and_then(Value::as_u64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    Ok(DeviceAuthorization {
        device_code,
        user_code,
        verification_uri,
        verification_uri_complete,
        expires_in: Duration::from_secs(expires_in),
        interval: Duration::from_secs(interval),
    })
}

fn poll_classify(status: u16, body: &str) -> Option<DevicePoll> {
    if let Some(code) = oauth_error_code(body) {
        let outcome = match code.as_str() {
            "authorization_pending" => DevicePoll::Pending,
            "slow_down" => DevicePoll::SlowDown,
            "expired_token" => DevicePoll::ExpiredToken,
            "access_denied" => DevicePoll::AccessDenied,
            _ => {
                if matches!(status, 0 | 408 | 429) || status >= 500 {
                    DevicePoll::Pending
                } else {
                    let detail = endpoint_failure(status, body)
                        .map(|(_, detail)| detail)
                        .unwrap_or_else(|| code);
                    DevicePoll::Failed {
                        message: format!("GitHub device token: {detail}"),
                    }
                }
            }
        };
        return Some(outcome);
    }
    if !(200..300).contains(&status) {
        if matches!(status, 0 | 408 | 429) || status >= 500 {
            return Some(DevicePoll::Pending);
        }
        let detail = endpoint_failure(status, body)
            .map(|(_, detail)| detail)
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Some(DevicePoll::Failed {
            message: format!("GitHub device token: {detail}"),
        });
    }
    match serde_json::from_str::<Value>(body) {
        Ok(value) if value.get("access_token").and_then(Value::as_str).is_some() => None,
        Ok(_) => Some(DevicePoll::Failed {
            message: "GitHub poll returned no access_token".to_string(),
        }),
        Err(_) => Some(DevicePoll::Failed {
            message: "GitHub poll response is not JSON".to_string(),
        }),
    }
}

fn derive_api_host(endpoints_api: Option<&str>, session_token: &str) -> String {
    if let Some(api) = endpoints_api {
        let api = api.trim_end_matches('/');
        if !api.is_empty() {
            return api.to_string();
        }
    }
    if let Some(fields) = session_token.split(':').next() {
        for field in fields.split(';') {
            if let Some(proxy) = field.strip_prefix("proxy-ep=") {
                if let Some(rest) = proxy.strip_prefix("proxy.") {
                    return format!("https://api.{rest}");
                }
            }
        }
    }
    DEFAULT_API_HOST.to_string()
}

fn mint_tokens(body: &str, github_token: &str, now: Millis) -> Result<TokenSet> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Copilot token response is not JSON: {e}")))?;
    let session = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("Copilot token response has no token"))?;

    let expires_at = match value.get("expires_at").and_then(Value::as_i64) {
        Some(unix_secs) if unix_secs > 0 => {
            let max_unix = (now.0 / 1000).saturating_add(super::MAX_EXPIRES_IN_SECS);
            Millis(unix_secs.min(max_unix).saturating_mul(1000))
        }
        _ => match value.get("refresh_in").and_then(Value::as_i64) {
            Some(refresh_in) => now.plus_secs(refresh_in.clamp(0, super::MAX_EXPIRES_IN_SECS) + 60),
            None => now.plus_secs(DEFAULT_SESSION_SECS),
        },
    };

    let mut tokens = TokenSet::new(session);
    tokens.refresh_token = Some(github_token.to_owned());
    tokens.expires_at = expires_at;
    tokens.scopes = vec!["read:user".to_string()];
    tokens.token_type = "Bearer".to_string();

    if let Some(sku) = value.get("sku").and_then(Value::as_str) {
        tokens.extra.insert("copilot_plan".to_string(), json!(sku));
    }
    let endpoints_api = value
        .get("endpoints")
        .and_then(|endpoints| endpoints.get("api"))
        .and_then(Value::as_str);
    let host = derive_api_host(endpoints_api, session);
    tokens
        .extra
        .insert("copilot_api_host".to_string(), json!(host));
    Ok(tokens)
}

async fn mint(http: &Http, github_token: &str) -> Result<TokenSet> {
    let authorization = format!("Bearer {github_token}");
    let reply = http
        .get(
            github::COPILOT_TOKEN,
            &[
                ("Authorization", authorization.as_str()),
                ("X-GitHub-Api-Version", MINT_API_VERSION),
                ("Accept", "application/json"),
                (
                    "User-Agent",
                    crate::quota::github::GITHUB_COPILOT_USER_AGENT,
                ),
                (
                    "Editor-Version",
                    crate::quota::github::GITHUB_COPILOT_EDITOR_VERSION,
                ),
                (
                    "Editor-Plugin-Version",
                    crate::quota::github::GITHUB_COPILOT_PLUGIN_VERSION,
                ),
            ],
        )
        .await?;
    if let Some((class, detail)) = endpoint_failure(reply.status, &reply.body) {
        return Err(oauth_failure(class, Copilot::ID, detail));
    }
    mint_tokens(&reply.body, github_token, Millis::now())
}

fn identity_from(body: &str, plan: Option<&str>) -> Result<AccountIdentity> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("GitHub user response is not JSON: {e}")))?;
    let login = value
        .get("login")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("GitHub user response has no login"))?;
    let id = match value.get("id").and_then(Value::as_i64) {
        Some(numeric) => numeric.to_string(),
        None => login.to_string(),
    };
    let label = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .unwrap_or(login)
        .to_owned();
    let email = value
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(AccountIdentity {
        id,
        label,
        email,
        plan: plan.map(str::to_owned),
    })
}

#[async_trait]
impl OAuthPlatform for Copilot {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "GitHub Copilot"
    }

    fn description(&self) -> &'static str {
        "Device-code login with GitHub, then a session token minted from the long-lived token."
    }

    fn begins_with_loopback(&self) -> bool {
        false
    }

    fn redirect_ports(&self) -> RedirectPorts {
        RedirectPorts {
            host: "",
            primary: 0,
            fallback: None,
            path: "",
        }
    }

    fn requires_pkce(&self) -> bool {
        false
    }

    fn validates_redirect_port(&self) -> bool {
        false
    }

    fn authorization_url(
        &self,
        _state: &str,
        _pkce: Option<&super::Pkce>,
        _port: u16,
    ) -> Result<String> {
        Err(oauth_error(format!(
            "{}: no authorize URL — the device-code flow opens github.com/login/device instead",
            Self::ID
        )))
    }

    async fn exchange_code(
        &self,
        _code: &str,
        _pkce: Option<&super::Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        Err(oauth_error(format!(
            "{}: there is no authorization code; the device flow is used instead",
            Self::ID
        )))
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let http = Http::shared()?;
        let reply = http
            .post_json(
                github::DEVICE_CODE,
                &[("Accept", "application/json")],
                device_request_body(),
            )
            .await?;
        parse_device_authorization(reply.status, &reply.body)
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let device_code = authorization.device_code.as_str();
        let http = Http::shared()?;
        let reply = match http
            .post_json(
                github::ACCESS_TOKEN,
                &[("Accept", "application/json")],
                poll_request_body(device_code),
            )
            .await
        {
            Err(_) => return Ok(DevicePoll::Pending),
            Ok(reply) => reply,
        };
        match poll_classify(reply.status, &reply.body) {
            Some(outcome) => Ok(outcome),
            None => {
                let github_token = github_token_of(&reply.body)?;
                Ok(DevicePoll::Success(mint(http, &github_token).await?))
            }
        }
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        mint(http, refresh_token).await
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let github_token = tokens
            .refresh_token
            .as_deref()
            .ok_or_else(|| oauth_error("GitHub token missing — log in again"))?;
        let http = Http::shared()?;
        let authorization = format!("Bearer {github_token}");
        let reply = http
            .get(
                "https://api.github.com/user",
                &[
                    ("Authorization", authorization.as_str()),
                    ("X-GitHub-Api-Version", MINT_API_VERSION),
                    ("Accept", "application/json"),
                ],
            )
            .await?;
        if let Some((class, detail)) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(class, Copilot::ID, detail));
        }
        identity_from(&reply.body, tokens.extra_str("copilot_plan"))
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let mut out = Vec::new();
        if let Some(h) = header("authorization", &format!("Bearer {}", tokens.access_token)) {
            out.push(h);
        }
        out
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("Editor-Version", "vscode/1.105.0"),
            ("Copilot-Integration-Id", "vscode-chat"),
            ("editor-plugin-version", "copilot-chat/0.26.7"),
            ("user-agent", "GitHubCopilotChat/0.26.7"),
            ("openai-intent", "conversation-panel"),
            ("x-github-api-version", "2025-04-01"),
            ("x-vscode-user-agent-library-version", "electron-fetch"),
        ]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
}

fn github_token_of(body: &str) -> Result<String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("GitHub poll response is not JSON: {e}")))?;
    value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| oauth_error("GitHub poll response has no access_token"))
}
