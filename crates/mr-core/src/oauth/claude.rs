use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::time::Duration;

use super::flow::{self, Http};
use super::refresh::{endpoint_failure, oauth_failure};
use super::{
    expires_at_from_secs, header, oauth_error, AccountIdentity, DeviceAuthorization, OAuthPlatform,
    Pkce, RedirectPorts, TokenSet,
};
use crate::error::Result;
use crate::published::{claude, CLAUDE_CODE_CLIENT_ID};
use crate::quota::claude::CLAUDE_CODE_VERSION;

pub struct Claude;

impl Claude {
    pub const ID: &'static str = "claude";
}

const DEFAULT_TTL_SECS: i64 = 3600;

const REFRESH_LEAD_SECS: u64 = 4 * 60 * 60;

fn authorization_url(state: &str, pkce: &Pkce) -> String {
    format!(
        "{}?code=true&client_id={}&response_type=code&redirect_uri={}&scope={}\
         &code_challenge={}&code_challenge_method=S256&state={}",
        claude::AUTHORIZE,
        flow::url_encode(CLAUDE_CODE_CLIENT_ID),
        flow::url_encode(claude::CODE_CALLBACK),
        flow::url_encode(claude::SCOPES),
        flow::url_encode(pkce.challenge()),
        flow::url_encode(state),
    )
}

fn token_set_from(body: &str, previous_refresh: Option<&str>) -> Result<TokenSet> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Claude token response is not JSON: {e}")))?;
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("Claude token response has no access_token"))?;
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_TTL_SECS);

    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| previous_refresh.map(str::to_owned));
    tokens.expires_at = expires_at_from_secs(expires_in);
    tokens.scopes = value
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(|| claude::SCOPES.split(' ').map(str::to_owned).collect());
    tokens.token_type = value
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("Bearer")
        .to_string();
    carry_account(&mut tokens, &value);
    Ok(tokens)
}

fn carry_account(tokens: &mut TokenSet, value: &Value) {
    let Some(account) = value.get("account").and_then(Value::as_object) else {
        return;
    };
    for (from, to) in [
        ("uuid", "account_uuid"),
        ("email_address", "account_email"),
        ("organization_uuid", "organization_uuid"),
    ] {
        if let Some(text) = account.get(from).and_then(Value::as_str) {
            tokens
                .extra
                .insert(to.to_string(), Value::String(text.to_owned()));
        }
    }
}

fn identity_from_profile(body: &str) -> Result<AccountIdentity> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Claude profile response is not JSON: {e}")))?;
    let account = value.get("account").unwrap_or(&value);
    let id = account
        .get("uuid")
        .or_else(|| account.get("account_uuid"))
        .or_else(|| account.get("sub"))
        .or_else(|| account.get("id"))
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("Claude profile carries no account id"))?
        .to_owned();
    let email = account
        .get("email_address")
        .or_else(|| account.get("email"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let plan = value
        .get("organization")
        .and_then(|org| {
            org.get("rate_limit_tier")
                .or_else(|| org.get("organization_type"))
                .or_else(|| org.get("plan"))
        })
        .or_else(|| value.get("plan"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let label = account
        .get("full_name")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| email.clone())
        .unwrap_or_else(|| "Claude".to_string());
    Ok(AccountIdentity {
        id,
        label,
        email,
        plan,
    })
}

#[async_trait]
impl OAuthPlatform for Claude {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Claude (subscription)"
    }

    fn description(&self) -> &'static str {
        "Sign in at claude.ai with your Claude subscription, then paste the code the page shows. \
         No local port is used, so this also works on a headless server."
    }

    fn begins_with_loopback(&self) -> bool {
        false
    }

    fn paste_redirect_uri(&self) -> Option<&'static str> {
        Some(claude::CODE_CALLBACK)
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
        true
    }

    fn validates_redirect_port(&self) -> bool {
        false
    }

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, _port: u16) -> Result<String> {
        let pkce = pkce.ok_or_else(|| oauth_error("Claude login requires a PKCE verifier"))?;
        Ok(authorization_url(state, pkce))
    }

    async fn exchange_code(
        &self,
        _code: &str,
        _pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        Err(oauth_error(
            "Claude login exchanges the authorization code together with its state; \
             the browser session supplies it",
        ))
    }

    async fn exchange_code_with_state(
        &self,
        code: &str,
        state: &str,
        pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        let pkce = pkce.ok_or_else(|| oauth_error("Claude exchange requires a PKCE verifier"))?;
        let http = Http::shared()?;
        let body = json!({
            "grant_type": "authorization_code",
            "code": code,
            "state": state,
            "client_id": CLAUDE_CODE_CLIENT_ID,
            "redirect_uri": claude::CODE_CALLBACK,
            "code_verifier": pkce.verifier(),
        })
        .to_string();
        let reply = http
            .post_json(
                claude::TOKEN,
                &[
                    ("Accept", "application/json"),
                    ("anthropic-beta", claude::OAUTH_BETA),
                ],
                body,
            )
            .await?;
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, Self::ID, failure.1));
        }
        token_set_from(&reply.body, None)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": CLAUDE_CODE_CLIENT_ID,
            "refresh_token": refresh_token,
        })
        .to_string();
        let reply = http
            .post_json(
                claude::TOKEN,
                &[
                    ("Accept", "application/json"),
                    ("anthropic-beta", claude::OAUTH_BETA),
                ],
                body,
            )
            .await?;
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, Self::ID, failure.1));
        }
        token_set_from(&reply.body, Some(refresh_token))
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let mut refreshed = self.refresh(refresh_token).await?;
        for key in ["account_uuid", "account_email", "organization_uuid"] {
            if !refreshed.extra.contains_key(key) {
                if let Some(value) = previous.extra.get(key) {
                    refreshed.extra.insert(key.to_string(), value.clone());
                }
            }
        }
        Ok(refreshed)
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        if let Some(id) = tokens.extra_str("account_uuid") {
            let email = tokens.extra_str("account_email").map(str::to_owned);
            let label = email.clone().unwrap_or_else(|| "Claude".to_string());
            return Ok(AccountIdentity {
                id: id.to_owned(),
                label,
                email,
                plan: None,
            });
        }

        let http = Http::shared()?;
        let reply = http
            .get(
                claude::PROFILE,
                &[
                    ("Authorization", &format!("Bearer {}", tokens.access_token)),
                    ("anthropic-beta", claude::OAUTH_BETA),
                    ("User-Agent", &format!("claude-code/{CLAUDE_CODE_VERSION}")),
                ],
            )
            .await?;
        if !(200..300).contains(&reply.status) {
            return Err(oauth_error(format!(
                "Claude profile lookup failed with HTTP {}",
                reply.status
            )));
        }
        identity_from_profile(&reply.body)
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        header("Authorization", &format!("Bearer {}", tokens.access_token))
            .into_iter()
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("anthropic-version", claude::ANTHROPIC_VERSION),
            ("anthropic-beta", claude::ANTHROPIC_BETA),
            (claude::APP_HEADER, claude::APP),
        ]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(REFRESH_LEAD_SECS)
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        Err(oauth_error(
            "Claude login has no device-code flow; use the paste-the-code login",
        ))
    }
}
