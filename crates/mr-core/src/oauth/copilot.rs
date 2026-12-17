//! GitHub Copilot: the GitHub device-code flow, then a short-lived session token minted from
//! the long-lived GitHub token.
//!
//! Ground truth: `.research/oauth.md` §3 and `docs/13-oauth-copilot.md`. The client id is
//! [`crate::published::COPILOT_CLIENT_ID`]; there is no client secret.
//!
//! Shape of the credential: the GitHub token arrives once via the device flow and then rides
//! as the **refresh** credential — Copilot has no OAuth refresh grant (§3.6), so
//! [`refresh`](OAuthPlatform::refresh) re-mints the session token from it, and
//! [`account_identity`](OAuthPlatform::account_identity) reads the GitHub profile with it.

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

/// The Copilot platform.
pub struct Copilot;

impl Copilot {
    /// Registry id, matching `oauth_platform` in `catalog/providers.toml`.
    pub const ID: &'static str = "github-copilot";
}

/// Poll interval when the device response omits `interval` — RFC 8628's default, which is
/// also GitHub's own.
const DEFAULT_POLL_INTERVAL_SECS: u64 = 5;

/// Device-code lifetime when the response omits `expires_in` (GitHub uses 900 s).
const DEFAULT_DEVICE_LIFETIME_SECS: u64 = 900;

/// Session lifetime when the mint response carries no usable expiry: thirty minutes, the
/// observed `expires_at - now`. An unknown expiry must read as "refresh soon", never as
/// "never".
const DEFAULT_SESSION_SECS: i64 = 1800;

/// §3.4: the last-resort API host when neither `endpoints.api` nor a parseable `proxy-ep`
/// is present.
const DEFAULT_API_HOST: &str = "https://api.githubcopilot.com";

/// §3.1: the grant type for polling the device endpoint — a URN, not `authorization_code`.
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// §3.3: the mint endpoint pins its **own** API-version header. The catalogue's
/// `x-github-api-version: 2025-04-01` is a different header on a different host (inference
/// vs. minting); the two must not be "helpfully" unified. Versions are date-shaped
/// (`YYYY-MM-DD`) and GitHub rejects a version it does not publish - but only on
/// AUTHENTICATED requests, so an unauthenticated probe cannot certify a capture. The
/// `2026-08-01` pin ("captured by the working quota probe") never existed, and it broke the
/// copilot login's very first authenticated mint with HTTP 400. The constant is shared with
/// the quota reader and the account-identity lookup, and it must be one of GitHub's
/// published versions (see docs.github.com/en/rest/about-the-rest-api/api-versions).
const MINT_API_VERSION: &str = crate::quota::github::GITHUB_API_VERSION;

/// §3.1: the device-code request body — exactly these two fields. The paired secret that
/// sits next to this client id in the language-server bundle (§3.2) must **not** be sent:
/// the device flow does not use one, and shipping it would turn a public identifier into a
/// leaked credential.
fn device_request_body() -> String {
    json!({
        "client_id": COPILOT_CLIENT_ID,
        "scope": "read:user",
    })
    .to_string()
}

/// §3.1: one poll of the token endpoint.
fn poll_request_body(device_code: &str) -> String {
    json!({
        "client_id": COPILOT_CLIENT_ID,
        "device_code": device_code,
        "grant_type": DEVICE_GRANT,
    })
    .to_string()
}

/// Parse the device-code response (§3.1). `expires_in` and `interval` arrive in **seconds**
/// and become [`Duration`]s once, here — no caller can mistake either for milliseconds.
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

/// Classify one poll reply, with every protocol outcome kept distinct (the enum's own
/// contract). `None` means **approved**: a GitHub `access_token` is in the body and the
/// caller should mint.
///
/// The four protocol outcomes (`authorization_pending`, `slow_down`, `expired_token`,
/// `access_denied`) are the human's progress or refusal and never become errors. Everything
/// else: a transport-level / server-level blip keeps the flow polling — RFC 8628 §3.5 tells
/// the client to continue, and the device code has minutes left — while a client-side
/// rejection stops immediately with a credential-free message instead of looping to the
/// deadline. Messages are built from the OAuth error code and clipped `error_description`
/// only; the device code itself is never echoed.
fn poll_classify(status: u16, body: &str) -> Option<DevicePoll> {
    if let Some(code) = oauth_error_code(body) {
        let outcome = match code.as_str() {
            "authorization_pending" => DevicePoll::Pending,
            "slow_down" => DevicePoll::SlowDown,
            "expired_token" => DevicePoll::ExpiredToken,
            "access_denied" => DevicePoll::AccessDenied,
            _ => {
                // Not one of the protocol's four. Retryable server conditions keep polling;
                // anything else (bad device code, wrong client, unsupported grant) is dead
                // now, not at the deadline.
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
    // Non-2xx without a JSON error field (an HTML proxy page, an empty 502).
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
    // 2xx with no JSON error field: either the approval (fall through to mint) or a body
    // that never carries a token — which the success path reports without leaking its
    // contents. A non-JSON 2xx (an HTML proxy page) is the latter, not an approval.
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

/// Derive the inference API host (§3.4), in the language server's precedence:
/// `endpoints.api` when present, else `proxy-ep` from the opaque session token with its
/// `proxy.` prefix swapped for `api.`, else the literal default. The MAC after the token's
/// first `:` is never looked at.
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

/// Parse the Copilot mint response (§3.3) into the credential we persist.
///
/// * `expires_at` is a unix timestamp in **seconds** — §3.4's correction: reading it as
///   milliseconds yields 1970. It is clamped so an absurd value cannot park expiry in the
///   far future (where nothing would ever refresh it).
/// * `refresh_token` is the GitHub token that was used to mint — the mint response has no
///   refresh grant of its own, and the refresher carries this one forward on rotation.
/// * `copilot_plan` is **not** a real response field (§3.3): the language server synthesises
///   it from `sku`, and so do we.
fn mint_tokens(body: &str, github_token: &str, now: Millis) -> Result<TokenSet> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Copilot token response is not JSON: {e}")))?;
    let session = value
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("Copilot token response has no token"))?;

    let expires_at = match value.get("expires_at").and_then(Value::as_i64) {
        // Absolute server clock, preferred — it survives local clock skew.
        Some(unix_secs) if unix_secs > 0 => {
            let max_unix = (now.0 / 1000).saturating_add(super::MAX_EXPIRES_IN_SECS);
            Millis(unix_secs.min(max_unix).saturating_mul(1000))
        }
        // §3.7: what VS Code computes — `now + refresh_in + 60`.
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

/// Mint a Copilot session token from a long-lived GitHub token (§3.3) — used both after the
/// device flow's approval and by [`refresh`](OAuthPlatform::refresh).
async fn mint(http: &Http, github_token: &str) -> Result<TokenSet> {
    let authorization = format!("Bearer {github_token}");
    let reply = http
        .get(
            github::COPILOT_TOKEN,
            &[
                ("Authorization", authorization.as_str()),
                ("X-GitHub-Api-Version", MINT_API_VERSION),
                ("Accept", "application/json"),
                // The same captured identity the quota probe presents: GitHub REST refuses
                // UA-less requests before auth is even considered.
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

/// Build the identity from `GET https://api.github.com/user` (§3.6), pure and testable.
fn identity_from(body: &str, plan: Option<&str>) -> Result<AccountIdentity> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("GitHub user response is not JSON: {e}")))?;
    let login = value
        .get("login")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("GitHub user response has no login"))?;
    // The numeric id survives renames; the login is the human-readable label.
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
        // Inert: the device flow has no redirect URI. Callers must check
        // `begins_with_loopback()` before reading this.
        RedirectPorts {
            host: "",
            primary: 0,
            fallback: None,
            path: "",
        }
    }

    fn requires_pkce(&self) -> bool {
        // No redirect, hence no code to bind.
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

    /// §3.1: ask GitHub for a device code and a user code. No client secret — the device
    /// flow does not use one.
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

    /// One poll: classify the reply (pure, [`poll_classify`]) and, on approval, mint the
    /// session token. A transport error is a blip, not a refusal — the code still has
    /// minutes of life, so keep polling rather than failing the whole flow.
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
            // A transport blip mid-poll is not a refusal: the device code still has minutes
            // of life and RFC 8628 §3.5 says keep polling.
            Err(_) => return Ok(DevicePoll::Pending),
            Ok(reply) => reply,
        };
        match poll_classify(reply.status, &reply.body) {
            Some(outcome) => Ok(outcome),
            // Approved: the GitHub token came back. A mint failure here surfaces as a
            // classified error rather than a false "denied" — the human did approve.
            None => {
                let github_token = github_token_of(&reply.body)?;
                Ok(DevicePoll::Success(mint(http, &github_token).await?))
            }
        }
    }

    /// §3.6: Copilot has no OAuth refresh grant — the session token is **re-minted** from
    /// the long-lived GitHub token that rides as the refresh credential. The mint response
    /// carries no `refresh_token`; the refresher keeps the old one, so this credential stays
    /// re-mintable for as long as the GitHub token lives.
    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        mint(http, refresh_token).await
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        // The GitHub token is the refresh credential (see `refresh` above); this is the one
        // place it is sent, to GitHub's own API.
        let github_token = tokens
            .refresh_token
            .as_deref()
            .ok_or_else(|| oauth_error("GitHub token missing — log in again"))?;
        let http = Http::shared()?;
        let authorization = format!("Bearer {github_token}");
        let reply = http
            .get(
                // GitHub's identity endpoint; `crate::published` ships no constant for it.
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
        // The session token minted from the GitHub token — never the GitHub token itself.
        // Every other request header (`Editor-Version`, `Copilot-Integration-Id`, the
        // user-agent family) comes from `fingerprint_headers` below, which the relay applies as
        // the floor under provider headers; the catalogue records the same values.
        if let Some(h) = header("authorization", &format!("Bearer {}", tokens.access_token)) {
            out.push(h);
        }
        out
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        // Byte-identical to the catalogue's `[providers.headers]` — enforced by the registry
        // test, which now also pins `Editor-Version` so its global-list membership cannot drift.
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
        // The session token lives ~1800 s and VS Code refreshes 300 s before expiry.
        Duration::from_secs(300)
    }
}

/// Pull the GitHub token out of a successful poll body (kept separate so `poll_classify`
/// stays pure).
fn github_token_of(body: &str) -> Result<String> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("GitHub poll response is not JSON: {e}")))?;
    value
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| oauth_error("GitHub poll response has no access_token"))
}
