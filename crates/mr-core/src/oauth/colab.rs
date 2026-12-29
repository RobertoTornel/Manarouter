use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use std::time::Duration;

use super::flow::{url_encode, Http, OAuthHttp};
use super::refresh::{endpoint_failure, oauth_failure};
use super::{
    expires_at_from_secs, oauth_error, AccountIdentity, OAuthPlatform, Pkce, RedirectPorts,
    TokenSet,
};
use crate::error::Result;

pub const COLAB_PLATFORM_ID: &str = "colab";

const GOOGLE_TOKEN_ENDPOINT: &str = "https://oauth2.googleapis.com/token";

const GOOGLE_AUTHORIZE_ENDPOINT: &str = "https://accounts.google.com/o/oauth2/v2/auth";

const COLAB_SCOPES: &[&str] = &[
    "openid",
    "https://www.googleapis.com/auth/userinfo.email",
    "https://www.googleapis.com/auth/userinfo.profile",
    "https://www.googleapis.com/auth/cloud-platform",
    "https://www.googleapis.com/auth/colaboratory",
    "https://www.googleapis.com/auth/drive.file",
];

const TOKEN_USER_AGENT: &str = "colab-cli/manarouter";

pub struct ColabClient {
    client_id: String,
    client_secret: String,
}

impl std::fmt::Debug for ColabClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ColabClient")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl ColabClient {
    pub fn published() -> Self {
        Self {
            client_id: crate::published::COLAB_CLI_CLIENT_ID.to_owned(),
            client_secret: crate::published::COLAB_CLI_CLIENT_SECRET.to_owned(),
        }
    }

    pub fn new(client_id: &str, client_secret: &str) -> Result<Self> {
        let (client_id, client_secret) = (client_id.trim(), client_secret.trim());
        if client_id.is_empty() || client_secret.is_empty() {
            return Err(oauth_error(
                "a grant that names its own OAuth client needs both the client id and the client secret; a refresh cannot borrow one half from Google's published colab-cli client",
            ));
        }
        Ok(Self {
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
        })
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    fn client_secret(&self) -> &str {
        &self.client_secret
    }
}

pub fn token_set_from_grant(
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at_ms: Option<i64>,
    scopes: Vec<String>,
) -> TokenSet {
    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = refresh_token.map(str::to_owned);
    tokens.expires_at = crate::ids::Millis(expires_at_ms.unwrap_or(0));
    tokens.scopes = scopes;
    tokens
}

pub struct Colab;

impl Default for Colab {
    fn default() -> Self {
        Self
    }
}

impl Colab {
    pub const ID: &'static str = COLAB_PLATFORM_ID;

    pub const fn new() -> Self {
        Self
    }

    fn client_id(&self) -> &'static str {
        crate::published::COLAB_CLI_CLIENT_ID
    }

    pub async fn refresh_with(
        &self,
        http: &dyn OAuthHttp,
        client: &ColabClient,
        refresh_token: &str,
    ) -> Result<TokenSet> {
        let pairs = [
            ("client_id", client.client_id()),
            ("client_secret", client.client_secret()),
            ("refresh_token", refresh_token),
            ("grant_type", "refresh_token"),
        ];
        let reply = http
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

    pub async fn exchange_code_with(
        &self,
        http: &dyn OAuthHttp,
        code: &str,
        pkce: Option<&Pkce>,
        port: u16,
    ) -> Result<TokenSet> {
        let Some(pkce) = pkce else {
            return Err(oauth_error("Colab authorization requires PKCE"));
        };
        let redirect = Self::loopback_redirect(port);
        let client = ColabClient::published();
        let pairs = [
            ("client_id", client.client_id()),
            ("client_secret", client.client_secret()),
            ("code", code),
            ("grant_type", "authorization_code"),
            ("redirect_uri", redirect.as_str()),
            ("code_verifier", pkce.verifier()),
        ];
        let reply = http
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

    fn loopback_redirect(port: u16) -> String {
        format!("http://localhost:{port}/callback")
    }
}

fn scopes_default() -> Vec<String> {
    COLAB_SCOPES.iter().map(|s| (*s).to_owned()).collect()
}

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
        RedirectPorts {
            host: "localhost",
            primary: 0,
            fallback: None,
            path: "/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        true
    }

    fn validates_redirect_port(&self) -> bool {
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
        url.push_str("&prompt=consent");
        Ok(url)
    }

    async fn exchange_code(&self, code: &str, pkce: Option<&Pkce>, port: u16) -> Result<TokenSet> {
        self.exchange_code_with(Http::shared()?, code, pkce, port)
            .await
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let previous = TokenSet::new("");
        self.refresh_with_context(refresh_token, &previous).await
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        _previous: &TokenSet,
    ) -> Result<TokenSet> {
        self.refresh_with(Http::shared()?, &ColabClient::published(), refresh_token)
            .await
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
        &[]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
}
