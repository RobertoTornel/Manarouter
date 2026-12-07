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

use super::flow::{url_encode, Http, OAuthHttp};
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

/// The client identity one token call presents: Google's published colab-cli client, or the
/// client named by the grant itself.
///
/// A refresh has to present the same client that minted the refresh token. The published
/// colab-cli client is the one this router's login uses, so it is the default; an operator who
/// minted a grant in their own Cloud project stores that project's client with the grant instead,
/// and refreshing with the published one would be answered `invalid_client` — a permanent
/// failure that reads like a dead refresh token when it is only a mismatched client.
pub struct ColabClient {
    client_id: String,
    client_secret: String,
}

impl std::fmt::Debug for ColabClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The secret half is never printed: this type is built from a stored grant, and a
        // derived Debug would put it in whatever log a `{:?}` reaches.
        f.debug_struct("ColabClient")
            .field("client_id", &self.client_id)
            .finish_non_exhaustive()
    }
}

impl ColabClient {
    /// Google's published colab-cli installed-app client.
    pub fn published() -> Self {
        Self {
            client_id: crate::published::COLAB_CLI_CLIENT_ID.to_owned(),
            client_secret: crate::published::COLAB_CLI_CLIENT_SECRET.to_owned(),
        }
    }

    /// A client identity carried by the grant.
    ///
    /// A half-filled pair is refused rather than completed from the published client: the two
    /// halves have to belong to one client, and mixing them produces the `invalid_client`
    /// failure this constructor exists to avoid.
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

    /// The client id, for the operator-facing messages that have to name which client refused.
    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    fn client_secret(&self) -> &str {
        &self.client_secret
    }
}

/// A token set as a grant document describes it, or as a token call just produced it.
///
/// Two callers need the same conversion in opposite directions: the conductor reads a stored
/// grant (which records a Google expiry as an absolute instant) into a [`TokenSet`] before
/// handing it to the refresh, and writes the refreshed [`TokenSet`] back as a document. Keeping
/// the field names in one place is what stops "the document spells it expires_at" from being
/// knowledge only one module holds.
pub fn token_set_from_grant(
    access_token: &str,
    refresh_token: Option<&str>,
    expires_at_ms: Option<i64>,
    scopes: Vec<String>,
) -> TokenSet {
    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = refresh_token.map(str::to_owned);
    // A document with no recorded expiry is treated as already expired: refreshing a live token
    // costs one call, and trusting an unknown one sends a dead bearer upstream.
    tokens.expires_at = crate::ids::Millis(expires_at_ms.unwrap_or(0));
    tokens.scopes = scopes;
    tokens
}

/// The consumer Colab OAuth platform.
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

    /// The published client id of Google's colab-cli installed-app client.
    fn client_id(&self) -> &'static str {
        crate::published::COLAB_CLI_CLIENT_ID
    }

    /// Redeem a refresh token against the Google token endpoint.
    ///
    /// The transport and the client identity are parameters because the conductor owns the
    /// stored grant: it knows which client minted it, and it needs a seam a test can drive
    /// without a network. Every caller inside this crate that has no stored context — the
    /// generic refresh path — goes through `refresh` and therefore the published client.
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

    /// Redeem an authorization code, with the transport injected for tests.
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
        // The trait passes the stored set so a platform can carry state across a rotation.
        // Google repeats the refresh token when it issues a new one, and the module passes the
        // old one through when it does not, so nothing here reads `previous`.
        _previous: &TokenSet,
    ) -> Result<TokenSet> {
        // The generic path has no stored grant to read a client identity from, so it presents
        // the published one — which is the client every login through this router uses.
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
    use super::super::flow::form_body;
    use super::super::flow::HttpReply;
    use super::*;
    use std::sync::Mutex;

    /// A transport that replays a script and records the form bodies it was given.
    ///
    /// The script is the only place a token-endpoint answer comes from, so these tests exercise
    /// the real request the refresh builds without a network and without a credential.
    struct ScriptedHttp {
        replies: Mutex<Vec<std::result::Result<HttpReply, String>>>,
        urls: Mutex<Vec<String>>,
        bodies: Mutex<Vec<String>>,
    }

    impl ScriptedHttp {
        fn new(replies: Vec<std::result::Result<HttpReply, String>>) -> Self {
            Self {
                replies: Mutex::new(replies),
                urls: Mutex::new(Vec::new()),
                bodies: Mutex::new(Vec::new()),
            }
        }

        fn bodies(&self) -> Vec<String> {
            self.bodies.lock().map(|b| b.clone()).unwrap_or_default()
        }
    }

    #[async_trait]
    impl OAuthHttp for ScriptedHttp {
        async fn post_form(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            pairs: &[(&str, &str)],
        ) -> Result<HttpReply> {
            if let Ok(mut urls) = self.urls.lock() {
                urls.push(url.to_string());
            }
            if let Ok(mut bodies) = self.bodies.lock() {
                bodies.push(form_body(pairs));
            }
            next(&self.replies)
        }

        async fn post_json(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _body: String,
        ) -> Result<HttpReply> {
            Err(oauth_error("the Colab flow never posts JSON"))
        }

        async fn get(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<HttpReply> {
            Err(oauth_error("the Colab flow never gets"))
        }
    }

    fn next(queue: &Mutex<Vec<std::result::Result<HttpReply, String>>>) -> Result<HttpReply> {
        match queue.lock().ok().and_then(|mut q| {
            if q.is_empty() {
                None
            } else {
                Some(q.remove(0))
            }
        }) {
            Some(Ok(reply)) => Ok(reply),
            Some(Err(message)) => Err(oauth_error(message)),
            None => Err(oauth_error("script exhausted")),
        }
    }

    fn reply(status: u16, body: &str) -> std::result::Result<HttpReply, String> {
        Ok(HttpReply {
            status,
            body: body.to_string(),
            content_type: Some("application/json".to_string()),
        })
    }

    fn blip() -> std::result::Result<HttpReply, String> {
        Err("connection reset".to_string())
    }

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

    // --- the refresh path ---------------------------------------------------

    #[tokio::test]
    async fn a_refresh_presents_the_published_client_and_keeps_the_refresh_token() {
        // Google answers a refresh with a new access token and no new refresh token; dropping
        // the old one would leave a grant that can be refreshed exactly once.
        let http = ScriptedHttp::new(vec![reply(
            200,
            r#"{"access_token":"fresh-access","expires_in":3599,"token_type":"Bearer","scope":"https://www.googleapis.com/auth/colaboratory"}"#,
        )]);
        let tokens = Colab
            .refresh_with(&http, &ColabClient::published(), "stored-refresh-token")
            .await
            .expect("a 200 refresh succeeds");
        assert_eq!(tokens.access_token, "fresh-access");
        assert_eq!(
            tokens.refresh_token.as_deref(),
            Some("stored-refresh-token")
        );
        assert_eq!(
            tokens.scopes,
            vec!["https://www.googleapis.com/auth/colaboratory".to_string()]
        );
        assert!(tokens.expires_at.as_millis() > crate::ids::now_millis());
        let body = http.bodies().join("\n");
        assert!(body.contains("grant_type=refresh_token"), "{body}");
        assert!(
            body.contains(&format!(
                "client_id={}",
                crate::published::COLAB_CLI_CLIENT_ID
            )),
            "the refresh has to present the client the grant was minted for: {body}"
        );
    }

    #[tokio::test]
    async fn a_refresh_names_the_grant_client_when_the_grant_carries_one() {
        // An operator who minted their grant in their own Cloud project stores that project's
        // client with it. Refreshing with Google's published client would be answered
        // invalid_client, which the operator would read as a dead refresh token.
        let http = ScriptedHttp::new(vec![reply(
            200,
            r#"{"access_token":"fresh-access","expires_in":3600}"#,
        )]);
        let client = ColabClient::new("own-client-id", "own-client-secret").expect("a full pair");
        Colab
            .refresh_with(&http, &client, "stored-refresh-token")
            .await
            .expect("a 200 refresh succeeds");
        let body = http.bodies().join("\n");
        assert!(body.contains("client_id=own-client-id"), "{body}");
        assert!(
            !body.contains(crate::published::COLAB_CLI_CLIENT_ID),
            "the published client must not be mixed into another client's refresh: {body}"
        );
    }

    #[test]
    fn a_half_named_client_is_refused_rather_than_completed_from_the_published_one() {
        let error = ColabClient::new("own-client-id", "  ").expect_err("a secret is required");
        assert!(format!("{error}").contains("client secret"), "{error}");
        let error = ColabClient::new("", "own-client-secret").expect_err("an id is required");
        assert!(format!("{error}").contains("client id"), "{error}");
    }

    #[tokio::test]
    async fn a_dead_refresh_token_is_classified_permanent_and_says_to_log_in_again() {
        // Google's answer for a revoked or expired refresh token. It is permanent: no amount of
        // retrying mints an access token, so the message has to name the human action.
        let http = ScriptedHttp::new(vec![reply(
            400,
            r#"{"error":"invalid_grant","error_description":"Token has been expired or revoked."}"#,
        )]);
        let error = Colab
            .refresh_with(&http, &ColabClient::published(), "stored-refresh-token")
            .await
            .expect_err("a revoked grant cannot be refreshed");
        let text = format!("{error}");
        assert!(text.contains("oauth[permanent]"), "{text}");
        assert!(text.contains("log in again"), "{text}");
        assert!(crate::oauth::refresh::is_permanent(&error));
    }

    #[tokio::test]
    async fn a_transport_blip_stays_transient() {
        // The credential is probably fine; only the attempt failed, so the caller must not send
        // the operator to a login page over a dropped connection.
        let http = ScriptedHttp::new(vec![blip()]);
        let error = Colab
            .refresh_with(&http, &ColabClient::published(), "stored-refresh-token")
            .await
            .expect_err("a blip fails the attempt");
        assert!(!crate::oauth::refresh::is_permanent(&error));
    }

    #[test]
    fn a_stored_grant_becomes_the_token_set_the_refresh_reads() {
        let tokens = token_set_from_grant(
            "stored-access",
            Some("stored-refresh"),
            Some(4_102_444_800_000),
            vec!["https://www.googleapis.com/auth/colaboratory".to_string()],
        );
        assert_eq!(tokens.access_token, "stored-access");
        assert_eq!(tokens.refresh_token.as_deref(), Some("stored-refresh"));
        assert_eq!(tokens.expires_at.as_millis(), 4_102_444_800_000);
        // A document with no expiry is spent, not trusted.
        assert_eq!(
            token_set_from_grant("a", None, None, Vec::new())
                .expires_at
                .as_millis(),
            0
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
