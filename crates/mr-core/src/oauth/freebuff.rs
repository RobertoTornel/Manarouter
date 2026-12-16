//! Freebuff: the Codebuff CLI's fingerprint login, and the bearer it produces.
//!
//! Ground truth: the Freebuff CLI (`npm install -g freebuff`,
//! `github.com/CodebuffAI/freebuff`) as ported in the reference router. Freebuff is the free,
//! ad-supported coding agent by Codebuff; its login is **not OAuth2** — it is the device-code
//! *shape* (create, open, poll, receive) built on a browser fingerprint id instead of an
//! RFC 8628 device code, which is why
//! [`DeviceAuthorization::user_code`](super::DeviceAuthorization::user_code) carries the
//! `auth_code` query value of the login link (the one thing in the flow that looks like a code)
//! or stays empty when the link carries none.
//!
//! ## Two hosts, one backend
//!
//! * Login runs on `https://freebuff.com`: `POST /api/auth/cli/code` with
//!   `{"fingerprintId": <uuid>}` answers `{loginUrl, fingerprintHash, expiresAt}`, the human
//!   opens `loginUrl` (the server echoes the request host into it, so the call must go to
//!   `freebuff.com` — `www.codebuff.com` would produce the wrong link), and
//!   `GET /api/auth/cli/status` is polled until it answers the user.
//! * Inference goes to `https://www.codebuff.com/api/v1` — a different host for the same
//!   backend, and the login's `authToken` is the bearer accepted there.
//!
//! ## The poll's pending answer is a 401
//!
//! While the browser sign-in has not finished, the status endpoint answers
//! `401 {"error":"Authentication failed"}` — a status that means *progress* here and nowhere
//! else. Treating it as a refusal would end every login at its first tick, so it is mapped to
//! [`DevicePoll::Pending`] explicitly, and a transport blip is pending too.
//!
//! ## What the tokens are
//!
//! The ready payload carries `user.authToken` — the request credential — plus identity fields.
//! There is **no refresh grant**: `refresh_token` is stored as `None`, and the token set's
//! expiry is written far future (`ACCESS_TTL_SECS`) because nobody has documented a lifetime.
//! `// UNCERTAIN:` the reply carries no expiry at all. The far-future clock is the honest
//! encoding of that: the refresher never proactively "refreshes" (there is nothing to refresh
//! with) a credential that still works, and a real death shows up as an upstream 401, whose
//! forced refresh then reports the one remedy this platform has — sign in again.

use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::time::Duration;
use uuid::Uuid;

use super::flow::Http;
use super::refresh::{oauth_failure, FailureClass};
use super::{
    header, oauth_error, AccountIdentity, DeviceAuthorization, DevicePoll, OAuthPlatform,
    RedirectPorts, TokenSet,
};
use crate::error::Result;
use crate::ids::Millis;

/// The Freebuff OAuth platform.
pub struct Freebuff;

impl Freebuff {
    /// Registry id, matching `oauth_platform` in `catalog/providers.toml`.
    pub const ID: &'static str = "freebuff";
}

/// The origin every login endpoint lives on. The server builds `loginUrl` from the host it was
/// called on, so this must stay `https://freebuff.com`: the same call to `www.codebuff.com`
/// would produce a login link the browser flow never completes.
const LOGIN_ORIGIN: &str = "https://freebuff.com";

/// Creates a login code. `POST`, JSON body `{"fingerprintId": …}`.
const CODE_PATH: &str = "/api/auth/cli/code";

/// Polls a login code. `GET` with the triple as query parameters.
const STATUS_PATH: &str = "/api/auth/cli/status";

/// The client the login endpoints expect to see. The official CLI sends a `codebuff-cli/<semver>`
/// user agent; a mismatched client shape is the kind of thing a fingerprinting login would
/// refuse, so the login calls name the CLI rather than this router.
const LOGIN_USER_AGENT: &str = "codebuff-cli/0.2.39";

/// The user agent the inference surface expects. Recorded in the catalogue's fingerprint headers
/// too — the golden-header test keeps the two byte-identical.
const INFERENCE_USER_AGENT: &str = "ai-sdk/openai-compatible/1.0/codebuff";
/// The official CLI stops polling after five minutes; the server's codes live longer, but a
/// window nobody can finish inside is a worse failure than one they must restart.
const DEFAULT_FLOW_SECS: u64 = 300;

/// Floor on the flow window: a server that answers a nonsense or already-past `expiresAt` still
/// gets the operator a full default window rather than an instantly expired code.
const MIN_FLOW_SECS: u64 = 60;

/// Poll spacing the reference client uses. The session layer enforces a 1 s floor.
const POLL_INTERVAL_SECS: u64 = 5;

/// Assumed access-token lifetime; see the module docs. Deliberately the longest clamp the token
/// machinery allows (`MAX_EXPIRES_IN_SECS`), because the reply carries no expiry and there is no
/// refresh grant: an early clock would have the refresher declare a working token dead.
const ACCESS_TTL_SECS: i64 = 10 * 365 * 24 * 3600;

/// Proactive refresh window. Never fires in practice — the stored set has no refresh token and
/// its expiry is far future — but the registry requires a positive lead.
const REFRESH_LEAD_SECS: u64 = 300;

#[async_trait]
impl OAuthPlatform for Freebuff {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Freebuff"
    }

    fn description(&self) -> &'static str {
        "Sign in at freebuff.com: the panel opens the CLI login link and polls until the browser \
         finishes. There is no refresh grant, so an expired credential is repaired by signing in \
         again."
    }

    fn begins_with_loopback(&self) -> bool {
        false
    }

    fn redirect_ports(&self) -> RedirectPorts {
        // Inert: nothing is bound locally. Callers must check `begins_with_loopback()` first.
        RedirectPorts {
            host: "",
            primary: 0,
            fallback: None,
            path: "",
        }
    }

    fn requires_pkce(&self) -> bool {
        // The flow has no redirect back to us and no code we redeem.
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
            "{}: no authorize URL from a port — the login link comes from the login-code call",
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
            "{}: there is no authorization code to redeem; the flow is polled instead",
            Self::ID
        )))
    }

    /// Create the login code: a fresh fingerprint id, the CLI-shaped `POST`, and a reply naming
    /// the browser page and how long the operator has.
    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let http = Http::shared()?;
        let fingerprint_id = Uuid::new_v4().to_string();
        let reply = http
            .post_json(
                &format!("{LOGIN_ORIGIN}{CODE_PATH}"),
                &[
                    ("Accept", "application/json"),
                    ("User-Agent", LOGIN_USER_AGENT),
                ],
                code_request_body(&fingerprint_id),
            )
            .await?;
        parse_start(reply.status, &reply.body, &fingerprint_id)
    }

    /// One poll. A transport blip is progress-neutral ([`DevicePoll::Pending`]): the flow lives
    /// for minutes and the next tick will ask again.
    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let flow = split_device_code(&authorization.device_code)?;
        let http = Http::shared()?;
        let reply = match http
            .get(
                &status_url(&flow),
                &[
                    ("Accept", "application/json"),
                    ("User-Agent", LOGIN_USER_AGENT),
                ],
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => return Ok(DevicePoll::Pending),
        };
        parse_poll(reply.status, &reply.body)
    }

    /// There is no refresh grant to present. Unreachable through
    /// [`refresh::Refresher`](super::refresh::Refresher) (which refuses a token set with no
    /// refresh token before calling here), and the message names the only remedy.
    async fn refresh(&self, _refresh_token: &str) -> Result<TokenSet> {
        Err(oauth_failure(
            FailureClass::Permanent,
            Self::ID,
            "the Freebuff login carries no refresh grant; sign in again to mint a fresh token"
                .to_string(),
        ))
    }

    /// Identity from the fields the ready payload carried, falling back to the platform name.
    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        Ok(identity_from_tokens(tokens))
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        header("authorization", &format!("Bearer {}", tokens.access_token))
            .into_iter()
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[("User-Agent", INFERENCE_USER_AGENT)]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(REFRESH_LEAD_SECS)
    }
}

/// The `POST /api/auth/cli/code` body: exactly one field. The account is chosen in the browser.
fn code_request_body(fingerprint_id: &str) -> String {
    json!({ "fingerprintId": fingerprint_id }).to_string()
}

/// The triple a poll must present, carried opaquely through
/// [`DeviceAuthorization::device_code`](super::DeviceAuthorization::device_code) as JSON.
struct FingerprintFlow {
    fingerprint_id: String,
    fingerprint_hash: String,
    /// Epoch milliseconds, verbatim from the login-code reply; the status endpoint wants the
    /// same value back.
    expires_at: i64,
}

fn device_code(flow: &FingerprintFlow) -> String {
    json!({
        "fingerprintId": flow.fingerprint_id,
        "fingerprintHash": flow.fingerprint_hash,
        "expiresAt": flow.expires_at,
    })
    .to_string()
}

fn split_device_code(code: &str) -> Result<FingerprintFlow> {
    let value: Value = serde_json::from_str(code).map_err(|_| {
        oauth_error(format!(
            "{}: the stored login flow is malformed; start the login again",
            Freebuff::ID
        ))
    })?;
    let fingerprint_id = string_field(&value, "fingerprintId")?;
    let fingerprint_hash = string_field(&value, "fingerprintHash")?;
    // Both parts become query parameters, so a value that could change the query's meaning must
    // not reach the URL.
    if !valid_fingerprint_part(&fingerprint_id) || !valid_fingerprint_part(&fingerprint_hash) {
        return Err(oauth_error(format!(
            "{}: the stored login flow is malformed; start the login again",
            Freebuff::ID
        )));
    }
    let expires_at = value.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    Ok(FingerprintFlow {
        fingerprint_id,
        fingerprint_hash,
        expires_at,
    })
}

/// A fingerprint id or hash is an opaque token; accept only characters that cannot change the
/// meaning of the query string they are placed in.
fn valid_fingerprint_part(part: &str) -> bool {
    !part.is_empty()
        && part.len() <= 128
        && part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn status_url(flow: &FingerprintFlow) -> String {
    format!(
        "{LOGIN_ORIGIN}{STATUS_PATH}?fingerprintId={}&fingerprintHash={}&expiresAt={}",
        flow.fingerprint_id, flow.fingerprint_hash, flow.expires_at
    )
}

/// Parse the login-code reply into the authorization the session layer polls.
fn parse_start(
    status: u16,
    body: &str,
    requested_fingerprint: &str,
) -> Result<DeviceAuthorization> {
    let value: Value = serde_json::from_str(body).map_err(|_| {
        oauth_error(format!(
            "{}: the login-code reply is not JSON",
            Freebuff::ID
        ))
    })?;
    if !(200..300).contains(&status) {
        return Err(oauth_error(format!(
            "{}: the login-code request answered HTTP {status}",
            Freebuff::ID
        )));
    }
    let fingerprint_hash = string_field(&value, "fingerprintHash")?;
    if !valid_fingerprint_part(&fingerprint_hash) {
        return Err(oauth_error(format!(
            "{}: the login-code reply carries an unusable fingerprint hash",
            Freebuff::ID
        )));
    }
    // The server echoes the id back; take its spelling when it is a usable token, ours otherwise.
    let fingerprint_id = match value.get("fingerprintId").and_then(Value::as_str) {
        Some(id) if valid_fingerprint_part(id) => id.to_owned(),
        _ => requested_fingerprint.to_owned(),
    };
    let login_url = string_field(&value, "loginUrl")?;
    if !login_url.starts_with("https://") {
        return Err(oauth_error(format!(
            "{}: the login URL is not https",
            Freebuff::ID
        )));
    }
    let expires_at = value.get("expiresAt").and_then(Value::as_i64).unwrap_or(0);
    let now_ms = Millis::now().as_millis();
    let expires_in = if expires_at > now_ms {
        let secs = ((expires_at - now_ms) / 1000) as u64;
        secs.clamp(MIN_FLOW_SECS, DEFAULT_FLOW_SECS)
    } else {
        // A missing or already-past expiry must not hand the operator a dead code: fall back to
        // the full default window, which is the official CLI's own deadline.
        DEFAULT_FLOW_SECS
    };
    let auth_code = auth_code_from_url(&login_url);
    Ok(DeviceAuthorization {
        device_code: device_code(&FingerprintFlow {
            fingerprint_id,
            fingerprint_hash,
            expires_at,
        }),
        // The `auth_code` the login link carries — shown for reference, never typed anywhere:
        // the link itself is the instruction.
        user_code: auth_code,
        verification_uri: login_url.clone(),
        verification_uri_complete: Some(login_url),
        expires_in: Duration::from_secs(expires_in),
        interval: Duration::from_secs(POLL_INTERVAL_SECS),
    })
}

/// The `auth_code` query value of a login link, if it carries one.
fn auth_code_from_url(url: &str) -> String {
    url.split(['?', '&'])
        .find_map(|pair| pair.strip_prefix("auth_code="))
        .unwrap_or_default()
        .split('&')
        .next()
        .unwrap_or_default()
        .to_string()
}

/// Classify one poll reply.
///
/// The status code decides before the body is read: **401 is the pending answer** ("the device
/// is still waiting for the browser sign-in"), a 5xx is a server hiccup worth another tick, and
/// any other 4xx means this code will never complete. A 2xx body without a usable token is
/// pending too — the reference client polls until a `user` payload appears, whatever else the
/// reply carries.
fn parse_poll(status: u16, body: &str) -> Result<DevicePoll> {
    if status == 401 || status >= 500 {
        return Ok(DevicePoll::Pending);
    }
    if (400..500).contains(&status) {
        return Ok(DevicePoll::ExpiredToken);
    }
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let user = value.get("user").filter(|user| user.is_object());
    let token = user
        .and_then(|user| user.get("authToken"))
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty());
    match (user, token) {
        (Some(user), Some(token)) => Ok(DevicePoll::Success(token_set_from_user(user, token))),
        _ => Ok(DevicePoll::Pending),
    }
}

/// Build the token set from the ready payload's `user` object.
fn token_set_from_user(user: &Value, token: &str) -> TokenSet {
    let mut extra = serde_json::Map::new();
    for (from, to) in [
        ("id", "user_id"),
        ("name", "user_name"),
        ("email", "email"),
        ("fingerprintId", "fingerprint_id"),
    ] {
        if let Some(value) = user.get(from).and_then(Value::as_str) {
            extra.insert(to.to_string(), Value::String(value.to_string()));
        }
    }
    if let Some(credits) = user.get("credits") {
        extra.insert("credits".to_string(), credits.clone());
    }
    TokenSet {
        access_token: token.to_string(),
        // No refresh grant exists; the token is replaced by signing in again.
        refresh_token: None,
        expires_at: Millis::now().plus_secs(ACCESS_TTL_SECS),
        scopes: Vec::new(),
        token_type: "Bearer".to_string(),
        extra,
    }
}

fn string_field(data: &Value, name: &str) -> Result<String> {
    data.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| oauth_error(format!("{}: the login reply has no {name}", Freebuff::ID)))
}

/// Identity from the fields the ready payload carried, falling back to the platform name.
fn identity_from_tokens(tokens: &TokenSet) -> AccountIdentity {
    let field = |key: &str| {
        tokens
            .extra
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let id = field("user_id").unwrap_or_else(|| "freebuff-account".to_string());
    let label = field("user_name")
        .or_else(|| field("email"))
        .unwrap_or_else(|| format!("Freebuff ({id})"));
    AccountIdentity {
        id,
        label,
        email: field("email"),
        plan: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start_body(expires_at: i64) -> String {
        json!({
            "fingerprintId": "fp-echoed",
            "fingerprintHash": "hash-abc_123",
            "loginUrl": "https://freebuff.com/login?auth_code=XYZ789",
            "expiresAt": expires_at
        })
        .to_string()
    }

    fn ready_body() -> String {
        json!({
            "user": {
                "id": "u-1",
                "name": "Ada",
                "email": "ada@example.com",
                "authToken": "auth-token-value",
                "fingerprintId": "fp-1",
                "credits": 42
            }
        })
        .to_string()
    }

    // ----- the start call -------------------------------------------------

    #[test]
    fn the_code_body_names_exactly_the_fingerprint() {
        let body: Value = serde_json::from_str(&code_request_body("fp-1")).unwrap();
        assert_eq!(body, json!({"fingerprintId": "fp-1"}));
    }

    #[test]
    fn a_good_start_reply_becomes_a_pollable_authorization() {
        let expires_at = Millis::now().as_millis() + 120_000;
        let authorization = parse_start(200, &start_body(expires_at), "fp-requested").unwrap();
        let flow = split_device_code(&authorization.device_code).unwrap();
        // The server's echoed id wins; the hash and expiry ride along for the poll.
        assert_eq!(flow.fingerprint_id, "fp-echoed");
        assert_eq!(flow.fingerprint_hash, "hash-abc_123");
        assert_eq!(flow.expires_at, expires_at);
        assert_eq!(authorization.user_code, "XYZ789");
        assert_eq!(
            authorization.verification_uri,
            "https://freebuff.com/login?auth_code=XYZ789"
        );
        assert_eq!(
            authorization.verification_uri_complete.as_deref(),
            Some("https://freebuff.com/login?auth_code=XYZ789")
        );
        assert_eq!(
            authorization.interval,
            Duration::from_secs(POLL_INTERVAL_SECS)
        );
        assert_eq!(authorization.expires_in, Duration::from_secs(120));
    }

    #[test]
    fn an_unusable_start_reply_is_refused() {
        let base = |patch: Value| {
            let mut data = json!({
                "fingerprintHash": "hash-1",
                "loginUrl": "https://freebuff.com/login?auth_code=x",
                "expiresAt": Millis::now().as_millis() + 60_000
            });
            for (key, value) in patch.as_object().unwrap() {
                data[key] = value.clone();
            }
            data.to_string()
        };
        assert!(parse_start(
            200,
            &base(json!({"loginUrl": "http://freebuff.com/x"})),
            "fp"
        )
        .is_err());
        assert!(parse_start(200, &base(json!({"loginUrl": ""})), "fp").is_err());
        assert!(parse_start(
            200,
            &base(json!({"fingerprintHash": "../etc/passwd"})),
            "fp"
        )
        .is_err());
        assert!(parse_start(401, &base(json!({})), "fp").is_err());
        assert!(parse_start(200, "not json", "fp").is_err());
    }

    #[test]
    fn a_missing_or_past_expiry_falls_back_to_the_default_window() {
        let base = |expires_at: Value| {
            json!({
                "fingerprintHash": "hash-1",
                "loginUrl": "https://freebuff.com/login",
                "expiresAt": expires_at
            })
            .to_string()
        };
        let missing = parse_start(200, &base(Value::Null), "fp").unwrap();
        assert_eq!(missing.expires_in, Duration::from_secs(DEFAULT_FLOW_SECS));
        let past = parse_start(200, &base(json!(1)), "fp").unwrap();
        assert_eq!(past.expires_in, Duration::from_secs(DEFAULT_FLOW_SECS));
    }

    #[test]
    fn an_echoed_id_that_cannot_be_a_query_parameter_is_dropped() {
        let body = json!({
            "fingerprintId": "a b&c=d",
            "fingerprintHash": "hash-1",
            "loginUrl": "https://freebuff.com/login",
            "expiresAt": Millis::now().as_millis() + 60_000
        })
        .to_string();
        let authorization = parse_start(200, &body, "fp-requested").unwrap();
        let flow = split_device_code(&authorization.device_code).unwrap();
        assert_eq!(
            flow.fingerprint_id, "fp-requested",
            "our own id is used instead"
        );
    }

    // ----- the poll ------------------------------------------------------

    #[test]
    fn the_pending_answer_is_a_401_and_stays_pending() {
        assert_eq!(
            parse_poll(401, r#"{"error":"Authentication failed"}"#).unwrap(),
            DevicePoll::Pending
        );
        // A server hiccup is worth another tick, not a dead login.
        assert_eq!(parse_poll(503, "overloaded").unwrap(), DevicePoll::Pending);
        // A 2xx that does not (yet) name a user is pending too.
        assert_eq!(
            parse_poll(200, r#"{"error":"authorization_pending"}"#).unwrap(),
            DevicePoll::Pending
        );
        assert_eq!(parse_poll(200, "not json").unwrap(), DevicePoll::Pending);
    }

    #[test]
    fn a_terminal_poll_ends_the_login() {
        assert_eq!(parse_poll(404, "{}").unwrap(), DevicePoll::ExpiredToken);
        assert_eq!(parse_poll(403, "{}").unwrap(), DevicePoll::ExpiredToken);
    }

    #[test]
    fn a_ready_poll_carries_the_auth_token_and_the_identity() {
        let outcome = parse_poll(200, &ready_body()).unwrap();
        let DevicePoll::Success(tokens) = outcome else {
            panic!("expected success, got {outcome:?}");
        };
        assert_eq!(tokens.access_token, "auth-token-value");
        assert_eq!(tokens.refresh_token, None, "no refresh grant exists");
        assert_eq!(tokens.extra["user_id"], "u-1");
        assert_eq!(tokens.extra["user_name"], "Ada");
        assert_eq!(tokens.extra["email"], "ada@example.com");
        let identity = identity_from_tokens(&tokens);
        assert_eq!(identity.id, "u-1");
        assert_eq!(identity.label, "Ada");
        assert_eq!(identity.email.as_deref(), Some("ada@example.com"));
    }

    #[test]
    fn a_ready_poll_without_a_token_is_not_a_login() {
        let body = json!({"user": {"id": "u-1"}}).to_string();
        assert_eq!(parse_poll(200, &body).unwrap(), DevicePoll::Pending);
    }

    // ----- the stored device code ---------------------------------------

    #[test]
    fn the_device_code_round_trips_and_refuses_a_malformed_one() {
        let flow = FingerprintFlow {
            fingerprint_id: "fp-1".to_string(),
            fingerprint_hash: "hash-1".to_string(),
            expires_at: 123456,
        };
        let code = device_code(&flow);
        let parsed = split_device_code(&code).unwrap();
        assert_eq!(parsed.fingerprint_id, "fp-1");
        assert_eq!(parsed.fingerprint_hash, "hash-1");
        assert_eq!(parsed.expires_at, 123456);
        assert!(split_device_code("not json").is_err());
        assert!(
            split_device_code(r#"{"fingerprintId":"fp-1"}"#).is_err(),
            "no hash"
        );
        assert!(
            split_device_code(r#"{"fingerprintId":"a?b","fingerprintHash":"h","expiresAt":1}"#)
                .is_err(),
            "query injection refused"
        );
        assert!(
            split_device_code(r#"{"fingerprintId":"fp-1","fingerprintHash":"","expiresAt":1}"#)
                .is_err(),
            "empty hash refused"
        );
    }

    #[test]
    fn the_status_url_is_built_from_validated_parts() {
        let flow = FingerprintFlow {
            fingerprint_id: "fp-1".to_string(),
            fingerprint_hash: "hash-1".to_string(),
            expires_at: 42,
        };
        assert_eq!(
            status_url(&flow),
            "https://freebuff.com/api/auth/cli/status?fingerprintId=fp-1&fingerprintHash=hash-1&expiresAt=42"
        );
    }

    // ----- the credential and its (non-)refresh --------------------------

    #[test]
    fn the_credential_is_the_bearer_the_inference_host_expects() {
        let tokens = TokenSet::new("auth-token-value");
        let headers = Freebuff.apply_credential(&tokens);
        assert_eq!(headers.len(), 1);
        assert_eq!(headers[0].0.as_str(), "authorization");
        assert_eq!(headers[0].1, "Bearer auth-token-value");
    }

    #[test]
    fn the_fingerprint_is_the_inference_user_agent() {
        assert_eq!(
            Freebuff.fingerprint_headers(),
            &[("User-Agent", INFERENCE_USER_AGENT)]
        );
        assert_eq!(Freebuff.id(), "freebuff");
        assert!(!Freebuff.begins_with_loopback());
        assert!(Freebuff.supports_device_flow());
        assert!(!Freebuff.requires_pkce());
        assert!(Freebuff.refresh_lead() > Duration::ZERO);
    }

    #[tokio::test]
    async fn a_refresh_is_refused_as_permanent_because_no_grant_exists() {
        let error = Freebuff.refresh("whatever").await.unwrap_err();
        assert!(error.to_string().contains("no refresh grant"), "{error}");
    }

    #[test]
    fn the_flow_debug_never_prints_the_fingerprint_hash() {
        let expires_at = Millis::now().as_millis() + 60_000;
        let authorization = parse_start(200, &start_body(expires_at), "fp-requested").unwrap();
        let debug = format!("{authorization:?}");
        // The fingerprint hash is the poll's secret half; it travels inside the masked
        // `device_code` and must never appear in a log line. The auth code in `user_code` and
        // the login URL are public by design — the panel shows both.
        assert!(!debug.contains("hash-abc_123"), "{debug}");
    }

    #[test]
    fn the_auth_code_is_read_from_the_link_without_touching_other_params() {
        assert_eq!(
            auth_code_from_url("https://freebuff.com/login?auth_code=A1&next=/x"),
            "A1"
        );
        assert_eq!(auth_code_from_url("https://freebuff.com/login"), "");
    }
}
