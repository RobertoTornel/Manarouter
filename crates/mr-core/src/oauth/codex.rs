use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{Map, Value};
use std::time::Duration;

use super::flow::Http;
use super::refresh::{endpoint_failure, oauth_failure};
use super::{
    expires_at_from_secs, header, jwt_payload, oauth_error, AccountIdentity, DeviceAuthorization,
    DevicePoll, OAuthPlatform, Pkce, RedirectPorts, TokenSet, MAX_EXPIRES_IN_SECS,
};
use crate::error::Result;
use crate::published::{openai, CODEX_CLIENT_ID};

const SCOPE: &str = "openid profile email offline_access api.connectors.read api.connectors.invoke";

const AUTH_NAMESPACE: &str = "https://api.openai.com/auth";

pub struct Codex;

impl Codex {
    pub const ID: &'static str = "openai-codex";
}

fn auth_claim(claims: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    let namespace = claims.get(AUTH_NAMESPACE)?.as_object()?;
    for key in keys {
        if let Some(found) = namespace.get(*key).and_then(Value::as_str) {
            return Some(found.to_owned());
        }
    }
    None
}

fn chatgpt_account_id(access_token: &str, id_token: Option<&str>) -> Option<String> {
    for candidate in [id_token, Some(access_token)] {
        let Some(token) = candidate else { continue };
        if let Ok(claims) = jwt_payload(token) {
            if let Some(found) = auth_claim(&claims, &["account_id", "chatgpt_account_id"]) {
                return Some(found);
            }
        }
    }
    None
}

fn token_set_from(body: &str, previous_refresh: Option<&str>) -> Result<TokenSet> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Codex token response is not JSON: {e}")))?;
    let access_token = value
        .get("access_token")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("Codex token response has no access_token"))?;
    let expires_in = value
        .get("expires_in")
        .and_then(Value::as_i64)
        .ok_or_else(|| oauth_error("Codex token response has no numeric expires_in"))?;
    let id_token = value.get("id_token").and_then(Value::as_str);

    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| previous_refresh.map(str::to_owned));
    tokens.expires_at = expires_at_from_secs(expires_in);
    tokens.scopes = SCOPE.split(' ').map(str::to_owned).collect();
    tokens.token_type = "Bearer".to_string();
    if let Some(account_id) = chatgpt_account_id(access_token, id_token) {
        tokens
            .extra
            .insert("chatgpt_account_id".to_string(), Value::String(account_id));
    }
    if let Some(id_token) = id_token {
        tokens
            .extra
            .insert("id_token".to_string(), Value::String(id_token.to_owned()));
    }
    Ok(tokens)
}

#[async_trait]
impl OAuthPlatform for Codex {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "OpenAI Codex"
    }

    fn description(&self) -> &'static str {
        "ChatGPT subscription login: loopback redirect with PKCE, refreshed 5 minutes before expiry."
    }

    fn begins_with_loopback(&self) -> bool {
        true
    }

    fn supports_device_flow(&self) -> bool {
        true
    }

    fn redirect_ports(&self) -> RedirectPorts {
        RedirectPorts {
            host: "127.0.0.1",
            primary: 1455,
            fallback: Some(1457),
            path: "/auth/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        true
    }

    fn validates_redirect_port(&self) -> bool {
        true
    }

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, port: u16) -> Result<String> {
        let pkce = pkce.ok_or_else(|| oauth_error("Codex login requires a PKCE verifier"))?;
        let redirect = self.redirect_ports().redirect_uri(port);
        let mut url = format!("{}?", openai::AUTHORIZE);
        url.push_str("response_type=code");
        url.push_str(&format!("&client_id={}", CODEX_CLIENT_ID));
        url.push_str(&format!(
            "&redirect_uri={}",
            super::flow::url_encode(&redirect)
        ));
        url.push_str(&format!("&code_challenge={}", pkce.challenge()));
        url.push_str("&code_challenge_method=S256");
        url.push_str(&format!("&state={}", super::flow::url_encode(state)));
        url.push_str(&format!("&scope={}", super::flow::url_encode(SCOPE)));
        url.push_str("&id_token_add_organizations=true");
        url.push_str("&codex_cli_simplified_flow=true");
        url.push_str("&originator=codex_cli_rs");
        url.push_str("&prompt=login");
        Ok(url)
    }

    async fn exchange_code(&self, code: &str, pkce: Option<&Pkce>, port: u16) -> Result<TokenSet> {
        let pkce = pkce.ok_or_else(|| oauth_error("Codex exchange requires a PKCE verifier"))?;
        let redirect = self.redirect_ports().redirect_uri(port);
        let http = Http::shared()?;
        let reply = http
            .post_form(
                openai::TOKEN,
                &[("Accept", "application/json")],
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", CODEX_CLIENT_ID),
                    ("code", code),
                    ("redirect_uri", redirect.as_str()),
                    ("code_verifier", pkce.verifier()),
                ],
            )
            .await?;
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, Self::ID, failure.1));
        }
        token_set_from(&reply.body, None)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        let body = serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": CODEX_CLIENT_ID,
            "refresh_token": refresh_token,
        })
        .to_string();
        let reply = http
            .post_json(openai::TOKEN, &[("Accept", "application/json")], body)
            .await?;
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, Self::ID, failure.1));
        }
        token_set_from(&reply.body, Some(refresh_token))
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let source = tokens
            .extra_str("id_token")
            .map(str::to_owned)
            .unwrap_or_else(|| tokens.access_token.clone());
        let claims = jwt_payload(&source)?;

        let id = auth_claim(&claims, &["account_id", "chatgpt_account_id"])
            .or_else(|| claims.get("sub").and_then(Value::as_str).map(str::to_owned))
            .or_else(|| auth_claim(&claims, &["chatgpt_user_id"]))
            .ok_or_else(|| oauth_error("Codex identity token carries no account id"))?;
        let plan = auth_claim(&claims, &["chatgpt_plan_type", "plan"]);
        let email = claims
            .get("email")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let label = email.clone().unwrap_or_else(|| match &plan {
            Some(plan) => format!("ChatGPT ({plan})"),
            None => "ChatGPT".to_string(),
        });
        Ok(AccountIdentity {
            id,
            label,
            email,
            plan,
        })
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let mut headers = Vec::with_capacity(2);
        if let Some(pair) = header("Authorization", &format!("Bearer {}", tokens.access_token)) {
            headers.push(pair);
        }
        if let Some(account_id) = tokens.extra_str("chatgpt_account_id") {
            if let Some(pair) = header("chatgpt-account-id", account_id) {
                headers.push(pair);
            }
        }
        headers
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("originator", "codex_cli_rs"),
            ("OpenAI-Beta", "responses=experimental"),
        ]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let http = Http::shared()?;
        let body = serde_json::json!({ "client_id": CODEX_CLIENT_ID }).to_string();
        let reply = http
            .post_json(
                openai::DEVICE_USERCODE,
                &[("Accept", "application/json")],
                body,
            )
            .await?;

        if reply.status == 404 {
            return Err(oauth_error(
                "device-code login is disabled for this ChatGPT account or workspace; \
                 use the browser sign-in instead",
            ));
        }
        if !(200..300).contains(&reply.status) {
            return Err(oauth_error(format!(
                "device authorization failed with HTTP {}",
                reply.status
            )));
        }
        let value: Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("device authorization returned no JSON body"))?;

        let device_code = value
            .get("device_auth_id")
            .and_then(Value::as_str)
            .ok_or_else(|| oauth_error("device authorization returned no device_auth_id"))?
            .to_owned();
        let user_code = value
            .get("user_code")
            .or_else(|| value.get("usercode"))
            .and_then(Value::as_str)
            .ok_or_else(|| oauth_error("device authorization returned no user code"))?
            .to_owned();
        let interval = value
            .get("interval")
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or(5)
            .clamp(1, 60);

        Ok(DeviceAuthorization {
            device_code,
            user_code,
            verification_uri: openai::DEVICE_VERIFY.to_owned(),
            verification_uri_complete: None,
            expires_in: Duration::from_secs(15 * 60),
            interval: Duration::from_secs(interval),
        })
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let http = Http::shared()?;
        let body = serde_json::json!({
            "device_auth_id": authorization.device_code,
            "user_code": authorization.user_code,
        })
        .to_string();
        let reply = match http
            .post_json(
                openai::DEVICE_TOKEN,
                &[("Accept", "application/json")],
                body,
            )
            .await
        {
            Err(_) => return Ok(DevicePoll::Pending),
            Ok(reply) => reply,
        };

        if reply.status == 403 {
            return Ok(DevicePoll::Pending);
        }
        if !(200..300).contains(&reply.status) {
            return Ok(DevicePoll::Failed {
                message: format!("device authorization failed with HTTP {}", reply.status),
            });
        }

        let value: Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("device authorization returned no JSON body"))?;
        let Some(code) = value.get("authorization_code").and_then(Value::as_str) else {
            return Ok(DevicePoll::Pending);
        };
        let Some(verifier) = value.get("code_verifier").and_then(Value::as_str) else {
            return Ok(DevicePoll::Failed {
                message: "device authorization returned a code but no PKCE verifier".into(),
            });
        };

        let reply = http
            .post_form(
                openai::TOKEN,
                &[("Accept", "application/json")],
                &[
                    ("grant_type", "authorization_code"),
                    ("client_id", CODEX_CLIENT_ID),
                    ("code", code),
                    ("code_verifier", verifier),
                    ("redirect_uri", openai::DEVICE_REDIRECT),
                ],
            )
            .await?;
        if !(200..300).contains(&reply.status) {
            return Ok(DevicePoll::Failed {
                message: format!("the device code exchange failed with HTTP {}", reply.status),
            });
        }
        let value: Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("the device code exchange returned no JSON body"))?;
        let Some(access_token) = value.get("access_token").and_then(Value::as_str) else {
            return Ok(DevicePoll::Failed {
                message: "the device code exchange returned no access token".into(),
            });
        };

        let mut extra = Map::new();
        let mut refresh_token = None;
        if let Some(refresh) = value.get("refresh_token").and_then(Value::as_str) {
            extra.insert("refresh_token".into(), Value::String(refresh.to_owned()));
            refresh_token = Some(refresh.to_owned());
        }
        let id_token = value
            .get("id_token")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let Some(account_id) = chatgpt_account_id(access_token, id_token.as_deref()) else {
            return Ok(DevicePoll::Failed {
                message: "the device code exchange returned no ChatGPT account id".into(),
            });
        };
        extra.insert("chatgpt_account_id".into(), Value::String(account_id));
        if let Some(id_token) = id_token {
            extra.insert("id_token".into(), Value::String(id_token));
        }

        let expires_in = value
            .get("expires_in")
            .and_then(Value::as_i64)
            .unwrap_or(3600)
            .clamp(0, MAX_EXPIRES_IN_SECS);

        let mut tokens = TokenSet::new(access_token.to_owned());
        tokens.refresh_token = refresh_token;
        tokens.expires_at = expires_at_from_secs(expires_in);
        tokens.scopes = SCOPE.split(' ').map(str::to_owned).collect();
        tokens.token_type = "Bearer".to_string();
        tokens.extra = extra;
        Ok(DevicePoll::Success(tokens))
    }
}
