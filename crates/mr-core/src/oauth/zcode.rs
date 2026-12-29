use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use serde_json::{json, Value};
use std::time::Duration;

use super::flow::Http;
use super::refresh::{oauth_failure, FailureClass};
use super::{
    header, oauth_error, AccountIdentity, DeviceAuthorization, DevicePoll, OAuthPlatform,
    RedirectPorts, TokenSet,
};
use crate::error::Result;
use crate::ids::Millis;

pub struct Zcode;

impl Zcode {
    pub const ID: &'static str = "zcode";
}

const ORIGIN: &str = "https://zcode.z.ai";

const INIT_PATH: &str = "/api/v1/oauth/cli/init";

const POLL_PATH: &str = "/api/v1/oauth/cli/poll";

const BUSINESS_LOGIN: &str = "https://api.z.ai/api/auth/z/login";

const PROVIDER: &str = "zai";

const DEFAULT_FLOW_SECS: u64 = 300;

const DEFAULT_INTERVAL_SECS: u64 = 2;

const ACCESS_TTL_SECS: i64 = 3600;

const REFRESH_LEAD_SECS: u64 = 300;

#[async_trait]
impl OAuthPlatform for Zcode {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Z Code"
    }

    fn description(&self) -> &'static str {
        "Sign in at zcode.z.ai: the app's CLI flow creates a login link, then the router polls \
         until the browser finishes."
    }

    fn begins_with_loopback(&self) -> bool {
        false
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
            "{}: no authorize URL from a port — the login link comes from the CLI init call",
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

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let http = Http::shared()?;
        let client = client_id();
        let reply = http
            .post_json(
                &format!("{ORIGIN}{INIT_PATH}"),
                &[
                    ("Accept", "application/json"),
                    ("Authorization", &format!("Bearer {client}")),
                ],
                init_request_body(),
            )
            .await?;
        parse_init(reply.status, &reply.body, &client)
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let (flow_id, client) = split_device_code(&authorization.device_code)?;
        let http = Http::shared()?;
        let reply = match http
            .get(
                &poll_url(flow_id),
                &[
                    ("Accept", "application/json"),
                    ("Authorization", &format!("Bearer {client}")),
                ],
            )
            .await
        {
            Ok(reply) => reply,
            Err(_) => return Ok(DevicePoll::Pending),
        };
        parse_poll(reply.status, &reply.body)
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        let body = json!({ "token": refresh_token }).to_string();
        let reply = http
            .post_json(
                BUSINESS_LOGIN,
                &[("Accept", "application/json")],
                body.to_owned(),
            )
            .await
            .map_err(|error| {
                oauth_failure(
                    FailureClass::Transient,
                    Self::ID,
                    format!("the Z.ai token exchange is unreachable: {error}"),
                )
            })?;
        let class = match reply.status {
            401 | 403 => FailureClass::Permanent,
            status if (500..600).contains(&status) || status == 408 || status == 429 => {
                FailureClass::Transient
            }
            _ => FailureClass::Permanent,
        };
        match parse_business_login(reply.status, &reply.body) {
            Ok(access_token) => Ok(TokenSet {
                access_token,
                refresh_token: Some(refresh_token.to_owned()),
                expires_at: Millis::now().plus_secs(ACCESS_TTL_SECS),
                scopes: Vec::new(),
                token_type: "Bearer".to_string(),
                extra: serde_json::Map::new(),
            }),
            Err(detail) => Err(oauth_failure(class, Self::ID, detail)),
        }
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let mut tokens = self.refresh(refresh_token).await?;
        for key in ["user_id", "user_name", "email", "plan", "provider"] {
            if let Some(value) = previous.extra.get(key) {
                tokens.extra.insert(key.to_string(), value.clone());
            }
        }
        Ok(tokens)
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        Ok(identity_from_tokens(tokens))
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        header("x-api-key", &tokens.access_token)
            .into_iter()
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[("anthropic-version", "2023-06-01")]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(REFRESH_LEAD_SECS)
    }
}

fn client_id() -> String {
    use rand::RngCore as _;
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn init_request_body() -> String {
    json!({ "provider": PROVIDER }).to_string()
}

fn poll_url(flow_id: &str) -> String {
    format!("{ORIGIN}{POLL_PATH}/{flow_id}")
}

fn device_code(flow_id: &str, client: &str) -> String {
    format!("{flow_id}\n{client}")
}

fn split_device_code(code: &str) -> Result<(&str, &str)> {
    match code.split_once('\n') {
        Some((flow_id, client)) if valid_flow_id(flow_id) && !client.is_empty() => {
            Ok((flow_id, client))
        }
        _ => Err(oauth_error(format!(
            "{}: the stored login flow is malformed; start the login again",
            Zcode::ID
        ))),
    }
}

fn valid_flow_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
}

fn parse_init(status: u16, body: &str, client: &str) -> Result<DeviceAuthorization> {
    let value = envelope(status, body, "create a login flow")?;
    let data = value
        .get("data")
        .filter(|data| data.is_object())
        .ok_or_else(|| oauth_error(format!("{}: the login reply has no data", Zcode::ID)))?;
    let flow_id = string_field(data, "flow_id")?;
    if !valid_flow_id(&flow_id) {
        return Err(oauth_error(format!(
            "{}: the login flow id is not a usable identifier",
            Zcode::ID
        )));
    }
    let authorize_url = string_field(data, "authorize_url")?;
    if !authorize_url.starts_with("https://") {
        return Err(oauth_error(format!(
            "{}: the authorize URL is not https",
            Zcode::ID
        )));
    }
    if !authorize_url.contains("state=") {
        return Err(oauth_error(format!(
            "{}: the authorize URL carries no state",
            Zcode::ID
        )));
    }
    let expires_at = data
        .get("expires_at")
        .and_then(Value::as_i64)
        .ok_or_else(|| oauth_error(format!("{}: the login reply has no expiry", Zcode::ID)))?;
    let now_secs = Millis::now().as_millis() / 1000;
    if expires_at <= now_secs {
        return Err(oauth_error(format!(
            "{}: the login flow expired before it started",
            Zcode::ID
        )));
    }
    let flow_secs = (expires_at - now_secs) as u64;
    let interval_secs = data
        .get("poll_interval_sec")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_INTERVAL_SECS)
        .max(1);
    Ok(DeviceAuthorization {
        device_code: device_code(&flow_id, client),
        user_code: String::new(),
        verification_uri: authorize_url.clone(),
        verification_uri_complete: None,
        expires_in: Duration::from_secs(flow_secs.min(DEFAULT_FLOW_SECS)),
        interval: Duration::from_secs(interval_secs),
    })
}

fn parse_poll(status: u16, body: &str) -> Result<DevicePoll> {
    if status == 408 || status == 429 {
        return Ok(DevicePoll::Pending);
    }
    if (400..500).contains(&status) {
        return Ok(DevicePoll::ExpiredToken);
    }
    let value = envelope(status, body, "poll the login flow")?;
    let data = value.get("data").filter(|data| data.is_object());
    let state = data
        .and_then(|data| data.get("status"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match state {
        "pending" => Ok(DevicePoll::Pending),
        "failed" => Ok(DevicePoll::AccessDenied),
        "ready" => match data {
            Some(data) => Ok(DevicePoll::Success(token_set_from_ready(data)?)),
            None => Err(oauth_error(format!(
                "{}: the login says ready but carries no data",
                Zcode::ID
            ))),
        },
        _ => match data
            .and_then(|data| data.get("token"))
            .and_then(Value::as_str)
        {
            Some(_) => Ok(DevicePoll::Success(token_set_from_ready(
                data.expect("checked above"),
            )?)),
            None => Ok(DevicePoll::Pending),
        },
    }
}

fn token_set_from_ready(data: &Value) -> Result<TokenSet> {
    let zai = data.get("zai").and_then(Value::as_object);
    let bigmodel = data.get("bigmodel").and_then(Value::as_object);
    let jwt = data.get("token").and_then(Value::as_str);
    let access = zai
        .and_then(|zai| zai.get("access_token"))
        .and_then(Value::as_str)
        .or_else(|| {
            bigmodel
                .and_then(|bm| bm.get("access_token"))
                .and_then(Value::as_str)
        })
        .or_else(|| {
            bigmodel
                .and_then(|bm| bm.get("accessToken"))
                .and_then(Value::as_str)
        })
        .or(jwt)
        .ok_or_else(|| {
            oauth_error(format!(
                "{}: the login completed but no access token came back",
                Zcode::ID
            ))
        })?;
    let refresh = bigmodel
        .and_then(|bm| bm.get("refresh_token"))
        .and_then(Value::as_str)
        .or(jwt)
        .filter(|refresh| *refresh != access)
        .map(str::to_owned);
    let mut extra = serde_json::Map::new();
    extra.insert("provider".to_string(), Value::String(PROVIDER.to_string()));
    if let Some(user) = data.get("user").and_then(Value::as_object) {
        for (from, to) in [
            ("id", "user_id"),
            ("name", "user_name"),
            ("email", "email"),
            ("plan", "plan"),
        ] {
            if let Some(value) = user.get(from).and_then(Value::as_str) {
                extra.insert(to.to_string(), Value::String(value.to_string()));
            }
        }
    }
    Ok(TokenSet {
        access_token: access.to_string(),
        refresh_token: refresh,
        expires_at: Millis::now().plus_secs(ACCESS_TTL_SECS),
        scopes: Vec::new(),
        token_type: "Bearer".to_string(),
        extra,
    })
}

fn parse_business_login(status: u16, body: &str) -> std::result::Result<String, String> {
    if !(200..300).contains(&status) {
        return Err(format!("the Z.ai token exchange answered HTTP {status}"));
    }
    let value: Value = serde_json::from_str(body).map_err(|_| {
        "the Z.ai token exchange answered with something that is not JSON".to_string()
    })?;
    if let Some(code) = value.get("code").and_then(Value::as_i64) {
        if code != 0 {
            return Err(format!(
                "the Z.ai token exchange refused the login (code {code})"
            ));
        }
    }
    value
        .pointer("/data/access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "the Z.ai token exchange returned no access token".to_string())
}

fn envelope(status: u16, body: &str, action: &str) -> Result<Value> {
    let value: Value = serde_json::from_str(body).map_err(|_| {
        oauth_error(format!(
            "{}: {action} answered with something that is not JSON",
            Zcode::ID
        ))
    })?;
    if !(200..300).contains(&status) {
        return Err(oauth_error(format!(
            "{}: {action} answered HTTP {status}",
            Zcode::ID
        )));
    }
    match value.get("code").and_then(Value::as_i64) {
        Some(0) | None => Ok(value),
        Some(code) => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("no message");
            Err(oauth_error(format!(
                "{}: {action} was refused (code {code}: {})",
                Zcode::ID,
                clip(message)
            )))
        }
    }
}

fn string_field(data: &Value, name: &str) -> Result<String> {
    data.get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| oauth_error(format!("{}: the login reply has no {name}", Zcode::ID)))
}

fn clip(text: &str) -> &str {
    if text.len() <= 200 {
        return text;
    }
    let mut end = 200;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn identity_from_tokens(tokens: &TokenSet) -> AccountIdentity {
    let field = |key: &str| {
        tokens
            .extra
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let id = field("user_id").unwrap_or_else(|| "zcode-account".to_string());
    let label = field("user_name")
        .or_else(|| field("email"))
        .unwrap_or_else(|| format!("Z Code ({id})"));
    AccountIdentity {
        id,
        label,
        email: field("email"),
        plan: field("plan"),
    }
}
