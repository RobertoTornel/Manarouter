//! # colab.rs — the Google consumer Colab OAuth platform
//!
//! Consumer Colab (`colaboratory.googleapis.com`) is reached with one OAuth grant for a personal
//! Google account. This platform performs exactly that sign-in — Google's published
//! installed-app flow — and hands the resulting token set to the conductor, which writes the
//! grant document the lane reads (see `colab_api::ColabGrantDocument`). It is a *lane*
//! platform: it never becomes a chat provider, and the conductor's Colab completion path stores
//! the grant at the lane's vault id instead of creating a provider account.
//!
//! ## The client identity
//!
//! Google's own `colab-cli` publishes its installed-app client in
//! `googlecolab/google-colab-cli` (`src/colab_cli/oauth_config.json`, Apache-2.0): a client id
//! in the `764086051850` signed-in-services project, an installed-app secret (public by
//! design, the same class as the Antigravity and gemini-cli secrets), and the redirect
//! `http://localhost` — any loopback port, which is why the listener binds ephemeral.
//!
//! ## Scopes
//!
//! The CLI requests `openid`, userinfo email/profile, `cloud-platform`, `colaboratory` and
//! `drive.file`. The lane's own surface needs only the `colaboratory` pair, but the runtime
//! endpoints answer with the same identity the CLI presents, and `colaboratory` read-only is
//! part of the same grant — so the request carries the CLI's set, and the lane pre-flights its
//! writes against the scopes actually returned.

use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use std::time::Duration;

use super::flow::{url_encode, Http};
use super::refresh::{endpoint_failure, oauth_failure};
use super::{
    expires_at_from_secs, oauth_error, AccountIdentity, OAuthPlatform, Pkce, RedirectPorts,
    TokenSet,
};
use crate::error::Result;

/// Stable machine id. The lane and the panel both name it.
pub const COLAB_PLATFORM_ID: &str = "colab";

/// Google's token endpoint — the same one every Google platform here uses.
const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

/// The authorize URL is shared with the other Google platforms.
const GOOGLE_AUTHORIZE_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";

/// The scopes Google's colab-cli requests (see the module docs).
const COLAB_SCOPES: &[&str] = &[
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/colaboratory",
    "https://www.googleapis.com/auth/drive.file",
];

/// The `User-Agent` Google's token endpoint requires (see Antigravity's note on the same
/// requirement). It names the family the client belongs to, not a template.
const TOKEN_USER_AGENT: &str = "colab-cli/manarouter";

/// The consumer Colab OAuth platform.
pub struct Colab;

impl Colab {
    pub const ID: &'static str = COLAB_PLATFORM_ID;

    pub const fn new() -> Self {
        Self
    }

    /// The published client id of Google's colab-cli installed-app client.
    fn client_id(&self) -> &'static str {
        crate::published::COLAB_CLI_CLIENT_ID
    }

    /// The installed-app secret (public by design — see the module docs).
    fn client_secret(&self) -> &'static str {
        crate::published::COLAB_CLI_CLIENT_SECRET
    }

    /// The redirect for a bound ephemeral port: `http://localhost:<port>/callback`.
    ///
    /// colab-cli's published redirect is `http://localhost` — Google's installed-app class,
    /// which matches any port — so the listener binds port 0 and the redirect names the port it
    /// actually got. `/callback` is this router's own capture path, the same one every loopback
    /// platform uses.
    fn loopback_redirect(port: u16) -> String {
        format!("http://localhost:{port}/callback")
    }
}

fn scopes_default() -> Vec<String> {
    COLAB_SCOPES.iter().map(|s| (*s).to_owned()).collect()
}

/// Parse one Google token response into a token set, keeping the previous refresh token when the
/// response omits one (Google only returns it on consent grants).
fn token_set_from(body: &str, previous_refresh: Option<&str>) -> Result<TokenSet> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|_| oauth_error("Google token response is not JSON"))?;
    let access_token = value
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| oauth_error("Google token response has no access_token"))?;
    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = value
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .or_else(|| previous_refresh.map(str::to_owned));
    let expires_in = value
        .get("expires_in")
        .and_then(serde_json::Value::as_i64)
        .unwrap_or(3600);
    tokens.expires_at = expires_at_from_secs(expires_in);
    tokens.scopes = value
        .get("scope")
        .and_then(serde_json::Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(scopes_default);
    tokens.token_type = value
        .get("token_type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Bearer")
        .to_owned();
    // The ID token, when the grant carries one (it does with `openid` requested): the lane
    // never reads it, but keeping it costs nothing and mirrors the other platforms.
    if let Some(id_token) = value.get("id_token").and_then(serde_json::Value::as_str) {
        tokens.extra.insert(
            "colab_id_token".to_owned(),
            serde_json::Value::String(id_token.to_owned()),
        );
    }
    Ok(tokens)
}

#[async_trait]
impl OAuthPlatform for Colab {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Google Colab"
    }

    fn description(&self) -> &'static str {
        "Consumer Google Colab: the browser lands back on a local loopback port, and the grant          is stored for the Colab GPU lane. Not a chat provider."
    }

    fn begins_with_loopback(&self) -> bool {
        true
    }

    fn redirect_ports(&self) -> RedirectPorts {
        // colab-cli's redirect is `http://localhost` with Google matching any port, so bind
        // ephemeral and derive the redirect from the port actually bound.
        RedirectPorts {
            host: "localhost",
            primary: 0,
            fallback: None,
            path: "/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        // Installed-app clients bind the code to the session with PKCE; colab-cli's own flow
        // does the same through google_auth_oauthlib.
        true
    }

    fn validates_redirect_port(&self) -> bool {
        // There is no fixed port to validate: the redirect is derived from the bound port.
        false
    }

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, port: u16) -> Result<String> {
        let Some(pkce) = pkce else {
            return Err(oauth_error("Colab authorization requires PKCE"));
        };
        let scope = COLAB_SCOPES.join(" ");
        let mut url = format!(
            "{}?client_id={}&response_type=code&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&access_type=offline",
            GOOGLE_AUTHORIZE_ENDPOINT,
            url_encode(self.client_id()),
            url_encode(&Self::loopback_redirect(port)),
            url_encode(&scope),
            url_encode(pkce.challenge()),
            url_encode(state),
        );
        // Google returns a refresh token only on the first grant for a client+account, so an
        // explicit consent prompt is what makes a re-login renewable (same reason Antigravity
        // sends it).
        url.push_str("&prompt=consent");
        Ok(url)
    }

    async fn exchange_code(&self, code: &str, pkce: Option<&Pkce>, port: u16) -> Result<TokenSet> {
        let Some(pkce) = pkce else {
            return Err(oauth_error("Colab authorization requires PKCE"));
        };
        let redirect = Self::loopback_redirect(port);
        let pairs = [
            ("client_id", self.client_id()),
            ("client_secret", self.client_secret()),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", pkce.verifier()),
        ];
        let reply = Http::shared()?
            .post_form(
                GOOGLE_TOKEN_ENDPOINT,
                &[("user-agent", TOKEN_USER_AGENT)],
                &pairs,
            )
            .await?;
        if let Some((class, detail)) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(class, Self::ID, detail));
        }
        token_set_from(&reply.body, None)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let previous = TokenSet::new("");
        self.refresh_with_context(refresh_token, &previous).await
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        // The trait passes the stored set so a platform can carry state across a rotation.
        // Google repeats the refresh token when it issues a new one, and the module passes the
        // old one through when it does not, so nothing here reads `previous`.
        _previous: &TokenSet,
    ) -> Result<TokenSet> {
        let pairs = [
            ("client_id", self.client_id()),
            ("client_secret", self.client_secret()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ];
        let reply = Http::shared()?
            .post_form(
                GOOGLE_TOKEN_ENDPOINT,
                &[("user-agent", TOKEN_USER_AGENT)],
                &pairs,
            )
            .await?;
        if let Some((class, detail)) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(class, Self::ID, detail));
        }
        token_set_from(&reply.body, Some(refresh_token))
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let authorization = format!("Bearer {}", tokens.access_token);
        let reply = Http::shared()?
            .get(
                "https://www.googleapis.com/oauth2/v2/userinfo",
                &[("Authorization", authorization.as_str())],
            )
            .await?;
        if let Some((class, detail)) = endpoint_failure(reply.status, &reply.body) {
            return Err(oauth_failure(class, Self::ID, detail));
        }
        let value: serde_json::Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("Google userinfo response is not JSON"))?;
        let id = value
            .get("id")
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("sub").and_then(serde_json::Value::as_str))
            .filter(|id| !id.is_empty())
            .ok_or_else(|| oauth_error("Google userinfo response has no stable account id"))?;
        let email = value
            .get("email")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned);
        let label = value
            .get("name")
            .and_then(serde_json::Value::as_str)
            .or(email.as_deref())
            .unwrap_or(id)
            .to_owned();
        Ok(AccountIdentity {
            id: id.to_owned(),
            label,
            email,
            plan: None,
        })
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let mut out = Vec::new();
        if let Some(h) = super::header("authorization", &format!("Bearer {}", tokens.access_token))
        {
            out.push(h);
        }
        out
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        // The lane's own calls add nothing beyond the bearer; there is no catalogue provider for
        // this platform, so there is nothing to mirror.
        &[]
    }

    fn refresh_lead(&self) -> Duration {
        // Google access tokens live one hour; refresh five minutes out (the same lead the
        // Antigravity and Codex platforms use).
        Duration::from_secs(300)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_authorization_url_carries_the_published_client_and_lane_scopes() {
        let pkce = Pkce::generate();
        let url = Colab
            .authorization_url("st-123", Some(&pkce), 49152)
            .unwrap();
        assert!(url.starts_with(GOOGLE_AUTHORIZE_ENDPOINT));
        assert!(url.contains("client_id=764086051850"));
        assert!(url.contains("redirect_uri=http%3A%2F%2Flocalhost%3A49152%2Fcallback"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("access_type=offline"));
        assert!(url.contains("prompt=consent"));
        assert!(url.contains(url_encode("https://www.googleapis.com/auth/colaboratory").as_str()));
    }

    #[test]
    fn pkce_is_required_for_colab_authorization() {
        assert!(Colab.authorization_url("st", None, 49152).is_err());
        assert!(Colab.requires_pkce());
    }

    #[test]
    fn a_token_response_without_a_refresh_token_keeps_the_previous_one_on_refresh() {
        let body = r#"{"access_token":"at","expires_in":3600,"token_type":"Bearer"}"#;
        let parsed = token_set_from(body, Some("rt-old")).unwrap();
        assert_eq!(parsed.refresh_token.as_deref(), Some("rt-old"));
        assert_eq!(parsed.access_token, "at");
        let fresh = token_set_from(
            r#"{"access_token":"at","refresh_token":"rt-new","expires_in":3600,"token_type":"Bearer","scope":"https://www.googleapis.com/auth/colaboratory"}"#,
            None,
        )
        .unwrap();
        assert_eq!(fresh.refresh_token.as_deref(), Some("rt-new"));
        assert_eq!(
            fresh.scopes,
            vec!["https://www.googleapis.com/auth/colaboratory"]
        );
    }

    #[test]
    fn the_platform_is_a_loopback_pkce_platform_without_a_fixed_port() {
        let colab = Colab;
        assert!(colab.begins_with_loopback());
        assert!(!colab.validates_redirect_port());
        let ports = colab.redirect_ports();
        assert_eq!(ports.primary, 0);
        assert_eq!(ports.host, "localhost");
        assert_eq!(ports.path, "/callback");
    }
}
