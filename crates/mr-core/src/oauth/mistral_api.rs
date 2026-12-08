//! Mistral Vibe API: the Vibe CLI browser sign-in, in the connector's own terms.
//!
//! api.mistral.ai does not accept Mistral's Ory access or ID tokens: the earlier
//! loopback-PKCE implementation always minted a login that the API rejected with
//! "Invalid API Key". The installed Vibe CLI signs in differently. Its
//! BrowserSignInService generates an S256 PKCE verifier, creates a browser sign-in
//! process at https://console.mistral.ai/api/vibe/sign-in, lets the human sign in
//! on Mistral's own page, polls that process, and exchanges a single-use
//! exchange_token plus the verifier for a real {"api_key": "..."} payload. The
//! resulting API key is then used as the ordinary Mistral API credential. There is
//! no Ory token to send and no refresh-token grant: a stored extracted API key is
//! presented directly as a bearer credential, and a revoked key simply needs a new
//! browser sign-in.
//!
//! The sign-in URLs are validated against the CLI's published browser/API base
//! URLs, following its gateway. The private API key is never logged.
//!
//! # Two credential shapes, one platform
//!
//! The CLI 3.2.0 also supports a plain OIDC login (its auth_oidc module) whose
//! credential is a signed ID token rather than an extracted API key. Both flows
//! live under this platform id because they are the same provider and the same
//! login page; the difference is which credential the exchange yields. The OIDC
//! half is [super::mistral_oidc], which this type delegates to whenever a flow
//! reaches its loopback redirect. An account is one or the other, decided by what
//! its stored token set carries, and nothing about the API-key path changes.
//!
//! Which billing bucket a request spends is decided by the request **body's**
//! `metadata` block, not by which of the two credentials is presented: the API key
//! with the CLI's metadata draws `vibe_budget` (measured live 2026-12-08 — a
//! `200` that moved `vibe_budget` while `api_budget` stayed untouched), and
//! without that metadata any credential answers `402
//! billing_api_budget_exhausted` once the org's API credits are spent. The ID
//! token, meanwhile, has never been recorded completing a request on the REST
//! surface (`401 "Invalid API Key"` in every probe), which is why the conductor
//! defaults this platform's sign-in to the screen flow and the relay adds the
//! metadata itself (`inject_vibe_metadata` in the relay).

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

/// The Mistral Vibe API OAuth platform: browser sign-in plus API-key exchange.
pub struct MistralApi;

impl MistralApi {
    /// Registry id, matching oauth_platform on the mistral-vibe-api catalogue entry.
    pub const ID: &'static str = "mistral-vibe-api";
}

const CREATE_PROCESS_PATH: &str = "/vibe/sign-in";

/// Path of Mistral's whoami endpoint relative to the console API base. The CLI joins
/// console root plus "/api/vibe/whoami" — one /api, not two: base "/api" plus this path.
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

/// Validate a URL returned by the sign-in start reply against the origin the CLI
/// itself trusts. A malicious or misconfigured console answer must not be able to
/// point the panel at an arbitrary page or exfiltrate the verifier.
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

/// Convert the exchange reply's {"api_key": "..."} payload into a stored credential.
/// A platform API key is not an expiring OAuth token: the expiry stays at the
/// zero sentinel (unknown), so the refresher never tries to renew it, and there is
/// no refresh token. The key rides both in access_token and, mirrored, in
/// extra["api_key"] for tooling that inspects the credential shape.
fn api_key_token_set(api_key: &str) -> Result<TokenSet> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(oauth_error(
            "Mistral browser sign-in exchange returned no API key",
        ));
    }
    let mut tokens = TokenSet::new(api_key);
    // The extracted key does not expire: pin expiry far in the future so the refresher
    // classifies it as fresh (a zero sentinel reads as always-due and would fail every
    // request with no refresh token to renew it).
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

/// The CLI maps a 403 with error_code 9004 to a workspace-eligibility message.
/// Mirror that so the panel says something the operator can act on.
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

/// Map Mistral's whoami reply to our account identity. The endpoint is plan and
/// tenant data, not OIDC userinfo: the customer id is the stable account key and
/// the plan name is the label. The email is not exposed by this endpoint.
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

    /// Both flows start at a browser, but only one comes home: the *screen* login finishes on
    /// Mistral's own page and is polled, while the *OIDC* login redirects to the fixed 8766
    /// loopback port. Declaring loopback true is what lets the panel offer the OIDC flow at all
    /// (the session layer refuses every platform that does not bind a loopback redirect). The
    /// default stays `screen` - the conductor prefers a screen flow when a platform has both -
    /// so existing operators see no change.
    fn begins_with_loopback(&self) -> bool {
        true
    }

    fn begins_with_screen_login(&self) -> bool {
        true
    }

    fn redirect_ports(&self) -> RedirectPorts {
        // The OIDC half binds the CLI's registered 8766. There is no fallback: the issuer
        // compares the redirect URI byte for byte, so a second port would be a flow that
        // cannot complete. The screen login ignores these values entirely.
        RedirectPorts {
            host: "127.0.0.1",
            primary: 8766,
            fallback: None,
            path: "/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        // Both flows use S256: the screen login mints its own verifier in
        // `screen_login_start`, and the OIDC half requires the one the session layer
        // generates here.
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
        // The OIDC exchange needs the `state` (the nonce is bound to it), so it is reached
        // through `exchange_code_with_state` only. Reaching this method means a caller dropped
        // the state, which would make the nonce check meaningless.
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
        // The registry stores only the halves a screen login really needs; the poll
        // endpoint is server-minted, so it rides inside the private ticket half,
        // split from the verifier by a control separator.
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
        // `refresh_with_context` is the only refresh entry the session layer calls for this
        // platform; this bare form exists for the trait's tests. An OIDC credential must be
        // refreshed with its stored context (the previous token set carries the subject and
        // nonce the new ID token is checked against), and an API key cannot be refreshed at
        // all, so both shapes refuse here with the reason spelled out.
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
            // The OIDC grant refreshes normally: a new access token, a rotated ID token,
            // validated against the stored subject and nonce. The tenant headers ride along
            // unchanged from the previous token set.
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
        // The OIDC access token lives 3600 s and its refresh token rotates on every use, so a
        // lead equal to the whole lifetime would rotate on the first call after every sign-in —
        // one network hiccup away from an invalid_grant loop. Refresh five minutes out instead:
        // a proactive rotation then still lands well before expiry.
        Duration::from_secs(300)
    }

    fn credential_expiry(&self, tokens: &TokenSet) -> Millis {
        // Requests present the ID token, which lives only ~15 minutes — far shorter than the
        // 3600 s access token `expires_at` tracks. Refresh scheduling must chase the shorter
        // clock, or every request between the access-token refreshes carries an ID token the
        // upstream has already expired.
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
        // An OIDC credential's identity is already inside the ID token, whose signature the
        // exchange verified. The console endpoints below only accept API keys: sending a user
        // token there answers 401 "Unauthorized" and used to fail every OIDC sign-in.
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
            // The OIDC credential speaks with the ID token plus the tenant headers the
            // workspace walk pinned at sign-in; the API key is never sent.
            return super::mistral_oidc::oidc_credential_headers(tokens);
        }
        header("authorization", &format!("Bearer {}", tokens.access_token))
            .into_iter()
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        // The exact identity `vibe.utils.http.get_user_agent("mistral")` sends for Mistral
        // completions in the official package.
        &[("user-agent", mistral::USER_AGENT)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_fingerprint_is_the_official_vibe_user_agent() {
        // The platform upstream gates on the identity `vibe.utils.http.get_user_agent("mistral")`
        // builds: `mistral-client-python/` + `Mistral-Vibe/<version>`. Drifting
        // this value turns every account into a client Mistral has never seen.
        assert_eq!(
            MistralApi.fingerprint_headers(),
            &[("user-agent", mistral::USER_AGENT)]
        );
        assert_eq!(
            mistral::USER_AGENT,
            "mistral-client-python/Mistral-Vibe/3.2.1"
        );
    }

    #[test]
    fn credential_expiry_chases_the_id_token_clock() {
        // Requests present the ID token, so its ~15-minute expiry — not the access token's
        // hour — is the clock refresh scheduling must honour.
        let mut tokens = TokenSet::new("id-presenter");
        tokens.expires_at = Millis(1_000).plus_secs(3600);
        tokens.extra.insert(
            crate::oauth::mistral_oidc::KEY_ID_TOKEN_EXPIRES_AT.into(),
            json!(Millis(1_000).plus_secs(899).as_millis()),
        );
        assert_eq!(
            MistralApi.credential_expiry(&tokens),
            Millis(1_000).plus_secs(899)
        );

        // Without a recorded ID-token expiry (an API-key token set), the access token governs.
        let mut bare = TokenSet::new("id-presenter");
        bare.expires_at = Millis(1_000).plus_secs(3600);
        assert_eq!(MistralApi.credential_expiry(&bare), bare.expires_at);

        // A later ID-token expiry never pushes past the access token's own.
        let mut late = tokens.clone();
        late.extra.insert(
            crate::oauth::mistral_oidc::KEY_ID_TOKEN_EXPIRES_AT.into(),
            json!(Millis(1_000).plus_secs(7200).as_millis()),
        );
        assert_eq!(MistralApi.credential_expiry(&late), late.expires_at);
    }

    #[test]
    fn an_api_key_maps_to_a_bearer_token_set_without_an_expiry_or_refresh_token() {
        let tokens = api_key_token_set("mistral-api-key").unwrap();
        assert_eq!(tokens.access_token, "mistral-api-key");
        assert!(tokens.refresh_token.is_none());
        // No expiry: far-future pin so the refresher never treats the key as due.
        assert!(tokens.expires_at.as_millis() > 1_000_000_000_000);
        assert_eq!(
            tokens.extra.get("api_key").and_then(Value::as_str),
            Some("mistral-api-key"),
        );
        let headers = MistralApi.apply_credential(&tokens);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].1.to_str().unwrap(), "Bearer mistral-api-key");
    }

    #[test]
    fn an_exchange_response_extracts_the_api_key() {
        let body = r#"{"api_key":"mistral-api-key"}"#;
        assert_eq!(api_key_from_exchange_body(body).unwrap(), "mistral-api-key");
    }

    #[test]
    fn an_empty_exchange_response_is_an_error() {
        assert!(api_key_from_exchange_body(r#"{"api_key":""}"#).is_err());
        assert!(api_key_from_exchange_body(r#"{}"#).is_err());
    }

    #[test]
    fn a_workspace_not_eligible_failure_is_surfaced_in_plain_language() {
        let body = r#"{"error_code":9004}"#;
        assert!(exchange_failure_message(403, body).contains("workspace"));
    }

    #[test]
    fn whoami_fields_map_to_account_identity() {
        let body = json!({
            "customer_id": "cust_123",
            "plan_name": "Pro",
            "organization_id": "org_123",
            "api_base": "https://api.mistral.ai/v1",
        })
        .to_string();
        let identity = identity_from_whoami(&body).unwrap();
        assert_eq!(identity.id, "cust_123");
        assert_eq!(identity.label, "Pro");
        assert_eq!(identity.plan.as_deref(), Some("Pro"));
        assert!(identity.email.is_none());
    }

    #[test]
    fn a_sign_in_url_outside_the_expected_origin_is_rejected() {
        assert!(validated_url(
            "https://evil.example/x",
            "https://console.mistral.ai",
            "sign-in"
        )
        .is_err());
        assert!(validated_url(
            "https://console.mistral.ai/sign-in",
            "https://console.mistral.ai",
            "sign-in"
        )
        .is_ok());
    }
}
