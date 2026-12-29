pub mod claude;
pub mod codex;
pub mod copilot;
pub mod cursor;
pub mod flow;
pub mod freecode;
pub mod migrate;
pub mod mistral_api;
pub use mistral_oidc::mistral_oidc_key_id_token;
pub mod reference;
pub mod refresh;
pub mod session;
pub mod zcode;

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use http::{HeaderName, HeaderValue};
use rand::rngs::OsRng;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest as _, Sha256};

use crate::error::{Error, Result};
use crate::ids::Millis;

pub(crate) fn oauth_error(detail: impl fmt::Display) -> Error {
    Error::InvalidState(format!("oauth: {detail}"))
}

pub fn login_verification_url(error: &Error) -> Option<String> {
    let Error::InvalidState(message) = error else {
        return None;
    };
    login_verification_url_from_text(message)
}

pub fn login_verification_url_from_text(message: &str) -> Option<String> {
    const MARKER: &str = "oauth[verification-required;";
    let rest = message.strip_prefix(MARKER).or_else(|| {
        message
            .find(MARKER)
            .and_then(|at| message.get(at + MARKER.len()..))
    })?;
    let (url, _) = rest.split_once(']')?;
    let url = url.trim();
    (url.starts_with("http://") || url.starts_with("https://")).then(|| url.to_owned())
}

pub fn login_needs_verification(error: &Error) -> bool {
    login_verification_url(error).is_some()
}

pub(crate) fn header(name: &'static str, value: &str) -> Option<(HeaderName, HeaderValue)> {
    let parsed_name = HeaderName::from_bytes(name.as_bytes()).ok()?;
    match HeaderValue::from_str(value) {
        Ok(value) => Some((parsed_name, value)),
        Err(_) => {
            tracing::warn!(
                header = name,
                "dropping OAuth header whose value is not valid HTTP header text"
            );
            None
        }
    }
}

pub(crate) const MAX_EXPIRES_IN_SECS: i64 = 10 * 365 * 24 * 3600;

pub(crate) fn expires_at_from_secs(expires_in: i64) -> Millis {
    Millis::now().plus_secs(expires_in.clamp(0, MAX_EXPIRES_IN_SECS))
}

pub(crate) fn jwt_payload(token: &str) -> Result<serde_json::Map<String, serde_json::Value>> {
    use base64::Engine as _;

    let payload = token
        .split('.')
        .nth(1)
        .ok_or_else(|| oauth_error("expected a JWT (header.payload.signature)"))?;
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .map_err(|_| oauth_error("JWT payload is not base64url"))?;
    serde_json::from_slice(&decoded).map_err(|_| oauth_error("JWT payload is not JSON"))
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenSet {
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default = "default_expires_at")]
    pub expires_at: Millis,
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default = "default_token_type")]
    pub token_type: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_token_type() -> String {
    "Bearer".to_string()
}

fn default_expires_at() -> Millis {
    Millis(0)
}

impl TokenSet {
    pub fn new(access_token: impl Into<String>) -> Self {
        Self {
            access_token: access_token.into(),
            refresh_token: None,
            expires_at: Millis(0),
            scopes: Vec::new(),
            token_type: default_token_type(),
            extra: Map::new(),
        }
    }

    pub fn is_expired(&self, now: Millis) -> bool {
        now.as_millis() >= self.expires_at.as_millis()
    }

    pub fn extra_str(&self, key: &str) -> Option<&str> {
        self.extra.get(key).and_then(Value::as_str)
    }
}

impl fmt::Debug for TokenSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("TokenSet");
        debug.field(
            "access_token",
            &format_args!("***({} bytes)", self.access_token.len()),
        );
        match &self.refresh_token {
            Some(token) => {
                debug.field("refresh_token", &format_args!("***({} bytes)", token.len()));
            }
            None => {
                debug.field("refresh_token", &None::<&str>);
            }
        }
        let extra_keys: Vec<&str> = self.extra.keys().map(String::as_str).collect();
        debug
            .field("expires_at", &self.expires_at)
            .field("scopes", &self.scopes)
            .field("token_type", &self.token_type)
            .field("extra_keys", &extra_keys)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountIdentity {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Pkce {
    verifier: String,
    challenge: String,
}

impl Pkce {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        OsRng.fill_bytes(&mut bytes);
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = Self::s256(&verifier);
        Self {
            verifier,
            challenge,
        }
    }

    pub fn from_verifier(verifier: impl Into<String>) -> Result<Self> {
        let verifier = verifier.into();
        let len = verifier.len();
        let ok = (43..=128).contains(&len)
            && verifier
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
        if !ok {
            return Err(oauth_error(format!(
                "pkce verifier rejected: RFC 7636 requires 43-128 unreserved characters \
                 (A-Za-z0-9-._~), got {len} bytes"
            )));
        }
        let challenge = Self::s256(&verifier);
        Ok(Self {
            verifier,
            challenge,
        })
    }

    pub fn s256(verifier: &str) -> String {
        let digest = Sha256::digest(verifier.as_bytes());
        URL_SAFE_NO_PAD.encode(digest)
    }

    pub fn verifier(&self) -> &str {
        &self.verifier
    }

    pub fn challenge(&self) -> &str {
        &self.challenge
    }
}

impl fmt::Debug for Pkce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pkce")
            .field(
                "verifier",
                &format_args!("***({} chars)", self.verifier.len()),
            )
            .field("challenge", &self.challenge)
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedirectPorts {
    pub host: &'static str,
    pub primary: u16,
    pub fallback: Option<u16>,
    pub path: &'static str,
}

impl RedirectPorts {
    pub fn candidates(&self) -> Vec<u16> {
        let mut ports = vec![self.primary];
        if let Some(fallback) = self.fallback {
            ports.push(fallback);
        }
        ports
    }

    pub fn redirect_uri(&self, port: u16) -> String {
        format!("http://{}:{}{}", self.host, port, self.path)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DeviceAuthorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub expires_in: Duration,
    pub interval: Duration,
}

impl fmt::Debug for DeviceAuthorization {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = f.debug_struct("DeviceAuthorization");
        debug.field(
            "device_code",
            &format_args!("***({} bytes)", self.device_code.len()),
        );
        debug
            .field("user_code", &self.user_code)
            .field("verification_uri", &self.verification_uri)
            .field(
                "verification_uri_complete",
                &self.verification_uri_complete.as_deref(),
            )
            .field("expires_in", &self.expires_in)
            .field("interval", &self.interval)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum DevicePoll {
    Pending,
    SlowDown,
    Waiting {
        interval_seconds: u64,
        slow_down: bool,
    },
    Success(TokenSet),
    ExpiredToken,
    AccessDenied,
    Failed {
        message: String,
    },
}

impl DevicePoll {
    pub const fn is_continue(&self) -> bool {
        matches!(self, Self::Pending | Self::SlowDown | Self::Waiting { .. })
    }

    pub const fn is_refusal(&self) -> bool {
        matches!(self, Self::AccessDenied)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ScreenLogin {
    pub url: String,
    session: String,
    ticket: String,
}

impl ScreenLogin {
    pub fn new(
        url: impl Into<String>,
        session: impl Into<String>,
        ticket: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            session: session.into(),
            ticket: ticket.into(),
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    pub fn ticket(&self) -> &str {
        &self.ticket
    }
}

impl fmt::Debug for ScreenLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScreenLogin")
            .field("url", &self.url)
            .field("session", &self.session)
            .field("ticket", &format_args!("***({} chars)", self.ticket.len()))
            .finish()
    }
}

#[async_trait]
pub trait OAuthPlatform: Send + Sync {
    fn id(&self) -> &'static str;

    fn label(&self) -> &'static str;

    fn description(&self) -> &'static str;

    fn begins_with_loopback(&self) -> bool;

    fn paste_redirect_uri(&self) -> Option<&'static str> {
        None
    }

    fn supports_device_flow(&self) -> bool {
        !self.begins_with_loopback()
            && !self.begins_with_screen_login()
            && self.paste_redirect_uri().is_none()
    }

    fn redirect_ports(&self) -> RedirectPorts;

    fn requires_pkce(&self) -> bool;

    fn validates_redirect_port(&self) -> bool;

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, port: u16) -> Result<String>;

    fn authorization_url_with_secret(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        port: u16,
    ) -> Result<(String, Option<String>)> {
        Ok((self.authorization_url(state, pkce, port)?, None))
    }

    async fn exchange_code(&self, code: &str, pkce: Option<&Pkce>, port: u16) -> Result<TokenSet>;

    async fn exchange_code_with_secret(
        &self,
        code: &str,
        state: &str,
        pkce: Option<&Pkce>,
        port: u16,
        _secret: Option<&str>,
    ) -> Result<TokenSet> {
        self.exchange_code_with_state(code, state, pkce, port).await
    }

    async fn exchange_code_with_state(
        &self,
        code: &str,
        _state: &str,
        pkce: Option<&Pkce>,
        port: u16,
    ) -> Result<TokenSet> {
        self.exchange_code(code, pkce, port).await
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet>;

    async fn logout(&self, _tokens: &TokenSet) -> bool {
        false
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        _previous: &TokenSet,
    ) -> Result<TokenSet> {
        self.refresh(refresh_token).await
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity>;

    async fn complete_login(&self, _tokens: &mut TokenSet) -> Result<()> {
        Ok(())
    }

    async fn complete_login_with(
        &self,
        tokens: &mut TokenSet,
        _http: &dyn flow::OAuthHttp,
    ) -> Result<()> {
        self.complete_login(tokens).await
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)>;

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)];

    fn refresh_lead(&self) -> Duration;

    fn credential_expiry(&self, tokens: &TokenSet) -> Millis {
        tokens.expires_at
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        Err(oauth_error(format!(
            "{} does not use the device-code flow",
            self.id()
        )))
    }

    async fn device_start_with_secret(&self) -> Result<(DeviceAuthorization, Option<String>)> {
        Ok((self.device_start().await?, None))
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let _ = authorization;
        Err(oauth_error(format!(
            "{} does not use the device-code flow",
            self.id()
        )))
    }

    async fn device_poll_with_secret(
        &self,
        authorization: &DeviceAuthorization,
        _secret: Option<&str>,
    ) -> Result<DevicePoll> {
        self.device_poll(authorization).await
    }

    fn begins_with_screen_login(&self) -> bool {
        false
    }

    async fn screen_login_start(&self) -> Result<ScreenLogin> {
        Err(oauth_error(format!(
            "{} does not use the browser-completion flow",
            self.id()
        )))
    }

    async fn screen_login_poll(&self, login: &ScreenLogin) -> Result<DevicePoll> {
        let _ = login;
        Err(oauth_error(format!(
            "{} does not use the browser-completion flow",
            self.id()
        )))
    }
}

use claude::Claude;
use codex::Codex;
use copilot::Copilot;
use cursor::Cursor;
use freecode::Freecode;
use mistral_api::MistralApi;
mod colab;
mod mistral_oidc;
pub use colab::{token_set_from_grant, Colab, ColabClient, COLAB_PLATFORM_ID};
use zcode::Zcode;

static CLAUDE: Claude = Claude;
static COLAB: Colab = Colab::new();
static CODEX: Codex = Codex;
static COPILOT: Copilot = Copilot;
static CURSOR: Cursor = Cursor;
static FREECODE: Freecode = Freecode;
static MISTRAL_API: MistralApi = MistralApi;
static ZCODE: Zcode = Zcode;

static PLATFORMS: [&'static dyn OAuthPlatform; 8] = [
    &CODEX,
    &COPILOT,
    &CURSOR,
    &FREECODE,
    &MISTRAL_API,
    &ZCODE,
    &CLAUDE,
    &COLAB,
];

pub fn is_retired(id: &str) -> bool {
    crate::dialect::Dialect::retirement_by_id(id).is_some()
}

pub const LANE_PLATFORMS: &[&str] = &[colab::COLAB_PLATFORM_ID];

pub fn platforms() -> &'static [&'static dyn OAuthPlatform] {
    &PLATFORMS
}

pub fn platform(id: &str) -> Option<&'static dyn OAuthPlatform> {
    platforms().iter().copied().find(|p| p.id() == id)
}
