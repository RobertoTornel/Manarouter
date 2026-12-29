use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::time::Duration;

use super::flow::{self, ImpersonatingHttp, OAuthHttp};
use super::refresh::{endpoint_failure, oauth_failure};
use super::{
    header, oauth_error, AccountIdentity, DevicePoll, OAuthPlatform, Pkce, RedirectPorts,
    ScreenLogin, TokenSet,
};
use crate::error::Result;
use crate::ids::Millis;
use crate::published::mistral;

pub struct MistralApi;

impl MistralApi {
    pub const ID: &'static str = "mistral-vibe-api";
}

const CREATE_PROCESS_PATH: &str = "/vibe/sign-in";

const WHOAMI_PATH: &str = "/vibe/whoami";

fn parse_json_object(body: &str, context: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Mistral {context} response is not JSON: {e}")))?;
    if !value.is_object() {
        return Err(oauth_error(format!(
            "Mistral {context} response is not an object"
        )));
    }
    Ok(value)
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str).map(str::trim)
}

fn validated_url(raw: &str, base: &str, context: &str) -> Result<String> {
    let value = raw.trim();
    if value.is_empty() || value.chars().any(char::is_whitespace) {
        return Err(oauth_error(format!(
            "Mistral browser sign-in returned an invalid {context} URL"
        )));
    }
    if !value.starts_with(base) {
        return Err(oauth_error(format!(
            "Mistral browser sign-in returned a {context} URL outside the expected origin"
        )));
    }
    Ok(value.to_owned())
}

fn api_key_token_set(api_key: &str) -> Result<TokenSet> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(oauth_error(
            "Mistral browser sign-in exchange returned no API key",
        ));
    }
    let mut tokens = TokenSet::new(api_key);
    tokens.expires_at = Millis(i64::MAX / 4);
    tokens.token_type = "Bearer".to_owned();
    tokens
        .extra
        .insert("api_key".into(), Value::String(api_key.into()));
    Ok(tokens)
}

fn api_key_from_exchange_body(body: &str) -> Result<String> {
    let value = parse_json_object(body, "exchange")?;
    let api_key = value
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .ok_or_else(|| oauth_error("Mistral browser sign-in exchange returned no API key"))?;
    Ok(api_key.to_owned())
}

fn exchange_failure_message(status: u16, body: &str) -> String {
    if status == 403 {
        if let Ok(value) = serde_json::from_str::<Value>(body) {
            if value.get("error_code").and_then(Value::as_i64) == Some(9_004) {
                return "Your current workspace is not eligible for Mistral Vibe. Sign in again and select another workspace in the browser, or contact your administrator.".to_owned();
            }
        }
    }
    "Mistral browser sign-in exchange failed.".to_owned()
}

fn identity_from_whoami(body: &str) -> Result<AccountIdentity> {
    let value = parse_json_object(body, "whoami")?;
    let id = string_field(&value, "customer_id")
        .or_else(|| string_field(&value, "organization_id"))
        .or_else(|| string_field(&value, "user_id"))
        .or_else(|| string_field(&value, "id"))
        .ok_or_else(|| oauth_error("Mistral whoami response contains no account identifier"))?
        .to_owned();
    let plan = string_field(&value, "plan_name")
        .or_else(|| string_field(&value, "plan_type"))
        .unwrap_or("Mistral Vibe API")
        .to_owned();
    Ok(AccountIdentity {
        id,
        label: plan.clone(),
        email: None,
        plan: Some(plan),
    })
}

async fn create_browser_sign_in(pkce: &Pkce) -> Result<(String, String, String)> {
    let http = ImpersonatingHttp::new()?;
    let body = json!({
        "code_challenge": pkce.challenge(),
        "code_challenge_method": "S256",
    });
    let reply = http
        .post_json(
            &format!(
                "{}{CREATE_PROCESS_PATH}",
                mistral::BROWSER_AUTH_API_BASE_URL
            ),
            &[],
            body.to_string(),
        )
        .await
        .map_err(|e| oauth_error(format!("Mistral browser sign-in start request failed: {e}")))?;
    if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
        return Err(oauth_failure(failure.0, "mistral-vibe-api", failure.1));
    }
    let value = parse_json_object(&reply.body, "browser sign-in start")?;
    let process_id = string_field(&value, "process_id")
        .ok_or_else(|| oauth_error("Mistral browser sign-in start returned no process id"))?
        .to_owned();
    let sign_in_url = validated_url(
        string_field(&value, "sign_in_url")
            .ok_or_else(|| oauth_error("Mistral browser sign-in start returned no sign-in URL"))?,
        mistral::BROWSER_AUTH_BASE_URL,
        "sign-in",
    )?;
    let poll_url = validated_url(
        string_field(&value, "poll_url")
            .ok_or_else(|| oauth_error("Mistral browser sign-in start returned no poll URL"))?,
        mistral::BROWSER_AUTH_API_BASE_URL,
        "poll",
    )?;
    Ok((process_id, sign_in_url, poll_url))
}

async fn exchange_sign_in(
    process_id: &str,
    exchange_token: &str,
    code_verifier: &str,
) -> Result<TokenSet> {
    let http = ImpersonatingHttp::new()?;
    let body = json!({
        "exchange_token": exchange_token,
        "code_verifier": code_verifier,
    });
    let reply = http
        .post_json(
            &format!(
                "{}/vibe/sign-in/{}/exchange",
                mistral::BROWSER_AUTH_API_BASE_URL,
                flow::url_encode(process_id)
            ),
            &[],
            body.to_string(),
        )
        .await
        .map_err(|e| {
            oauth_error(format!(
                "Mistral browser sign-in exchange request failed: {e}"
            ))
        })?;
    if reply.status >= 400 {
        return Err(oauth_failure(
            crate::oauth::refresh::FailureClass::Permanent,
            "mistral-vibe-api",
            exchange_failure_message(reply.status, &reply.body),
        ));
    }
    let api_key = api_key_from_exchange_body(&reply.body)?;
    api_key_token_set(&api_key)
}

#[async_trait]
impl OAuthPlatform for MistralApi {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Mistral Vibe API"
    }

    fn description(&self) -> &'static str {
        "Mistral Vibe CLI browser sign-in, exchanging the completed sign-in for the platform API key."
    }

    fn begins_with_loopback(&self) -> bool {
        true
    }

    fn begins_with_screen_login(&self) -> bool {
        true
    }

    fn redirect_ports(&self) -> RedirectPorts {
        RedirectPorts {
            host: "127.0.0.1",
            primary: 8766,
            fallback: None,
            path: "/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        true
    }

    fn validates_redirect_port(&self) -> bool {
        true
    }

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, port: u16) -> Result<String> {
        super::mistral_oidc::OidcFlow.authorization_url(state, pkce, port)
    }

    async fn exchange_code(
        &self,
        _code: &str,
        _pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        Err(oauth_error(
            "Mistral Vibe API OIDC exchange requires the redirect state",
        ))
    }

    async fn exchange_code_with_state(
        &self,
        code: &str,
        state: &str,
        pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        super::mistral_oidc::OidcFlow
            .finish(code, state, pkce)
            .await
    }
    async fn screen_login_start(&self) -> Result<ScreenLogin> {
        let pkce = Pkce::generate();
        let (process_id, sign_in_url, poll_url) = create_browser_sign_in(&pkce).await?;
        let ticket = format!("{}\u{1E}{poll_url}", pkce.verifier());
        Ok(ScreenLogin::new(sign_in_url, process_id, ticket))
    }

    async fn screen_login_poll(&self, login: &ScreenLogin) -> Result<DevicePoll> {
        let (verifier, poll_url) = login.ticket().split_once('\u{1E}').ok_or_else(|| {
            oauth_error("Mistral browser sign-in ticket is missing its poll endpoint")
        })?;
        let http = ImpersonatingHttp::new()?;
        let reply = http
            .get(poll_url, &[("Accept", "application/json")])
            .await
            .map_err(|e| {
                oauth_error(format!("Mistral browser sign-in poll request failed: {e}"))
            })?;

        if reply.status == 410 {
            return Ok(DevicePoll::ExpiredToken);
        }
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, "mistral-vibe-api", failure.1));
        }

        let value = parse_json_object(&reply.body, "browser sign-in poll")?;
        match string_field(&value, "status") {
            Some("pending") => Ok(DevicePoll::Pending),
            Some("completed") => {
                let exchange_token = string_field(&value, "exchange_token")
                    .filter(|token| !token.is_empty())
                    .ok_or_else(|| {
                        oauth_error("Mistral browser sign-in completed without an exchange token")
                    })?
                    .to_owned();
                let tokens = exchange_sign_in(login.session(), &exchange_token, verifier).await?;
                Ok(DevicePoll::Success(tokens))
            }
            Some("expired") => Ok(DevicePoll::ExpiredToken),
            Some("denied") => Ok(DevicePoll::AccessDenied),
            Some("error") => Err(oauth_error(
                string_field(&value, "message")
                    .filter(|message| !message.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| "Mistral browser sign-in failed.".to_owned()),
            )),
            _ => Err(oauth_error(
                "Mistral browser sign-in returned an unknown state.",
            )),
        }
    }
    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let _ = refresh_token;
        Err(oauth_failure(
            crate::oauth::refresh::FailureClass::Permanent,
            "mistral-vibe-api",
            "Mistral Vibe API credentials need their previous token context to refresh; use refresh_with_context",
        ))
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        if super::mistral_oidc::is_oidc_credential(previous) {
            return super::mistral_oidc::OidcFlow
                .refresh(refresh_token, previous)
                .await;
        }
        Err(oauth_failure(
            crate::oauth::refresh::FailureClass::Permanent,
            "mistral-vibe-api",
            "Mistral Vibe API credentials are an extracted platform API key and cannot be refreshed; sign in again if the key is revoked",
        ))
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }

    fn credential_expiry(&self, tokens: &TokenSet) -> Millis {
        match tokens
            .extra
            .get(super::mistral_oidc::KEY_ID_TOKEN_EXPIRES_AT)
            .and_then(|v| v.as_i64())
            .map(Millis)
        {
            Some(id) if id < tokens.expires_at => id,
            _ => tokens.expires_at,
        }
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        if super::mistral_oidc::is_oidc_credential(tokens) {
            let tenant = super::mistral_oidc::tenant_of(tokens).ok_or_else(|| {
                oauth_error("OIDC credential is missing its workspace; sign in again")
            })?;
            let id_token = tokens
                .extra_str(super::mistral_oidc::KEY_ID_TOKEN)
                .ok_or_else(|| oauth_error("OIDC credential is missing its ID token"))?;
            return super::mistral_oidc::identity_from_id_token(id_token, &tenant);
        }
        let http = ImpersonatingHttp::new()?;
        let reply = http
            .get(
                &format!("{}{WHOAMI_PATH}", mistral::BROWSER_AUTH_API_BASE_URL),
                &[("authorization", &format!("Bearer {}", tokens.access_token))],
            )
            .await
            .map_err(|e| oauth_error(format!("Mistral whoami request failed: {e}")))?;
        if let Some(failure) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(failure.0, "mistral-vibe-api", failure.1));
        }
        identity_from_whoami(&reply.body)
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        if super::mistral_oidc::is_oidc_credential(tokens) {
            return super::mistral_oidc::oidc_credential_headers(tokens);
        }
        header("authorization", &format!("Bearer {}", tokens.access_token))
            .into_iter()
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[("user-agent", mistral::USER_AGENT)]
    }
}
