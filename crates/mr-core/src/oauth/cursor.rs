use std::time::Duration;

use async_trait::async_trait;
use http::{HeaderName, HeaderValue};
use rand::Rng as _;
use serde_json::Value;
use uuid::Uuid;

use super::flow::{Http, OAuthHttp};
use super::refresh::{endpoint_failure, oauth_failure, FailureClass};
use super::{
    header, jwt_payload, oauth_error, AccountIdentity, DevicePoll, OAuthPlatform, Pkce,
    RedirectPorts, Result, ScreenLogin, TokenSet,
};
use crate::error::Error;
use crate::ids::Millis;
use crate::published::cursor;

pub struct Cursor;

impl Cursor {
    pub const ID: &'static str = "cursor";
}

const REFRESH_ATTEMPTS: u32 = 3;

const REFRESH_BACKOFF_BASE: Duration = Duration::from_millis(300);

const RETRYABLE: [u16; 5] = [429, 500, 502, 503, 504];

const EXPIRY_SKEW_MS: i64 = 5 * 60 * 1000;

const FALLBACK_TTL_MS: i64 = 60 * 60 * 1000;

const CLIENT_VERSION: &str = "cli-2026.07.08-0c04a8a";

fn login_url(session: &str, challenge: &str) -> String {
    format!(
        "{}?challenge={challenge}&uuid={session}&mode=login&redirectTarget=cli",
        cursor::LOGIN
    )
}

fn poll_url(login: &ScreenLogin) -> String {
    format!(
        "{}?uuid={}&verifier={}",
        cursor::POLL,
        login.session(),
        login.ticket()
    )
}

enum Polled {
    Pending,
    Complete { access: String, refresh: String },
    Failed { message: String },
}

fn classify_poll(status: u16, body: &str) -> Polled {
    if status == 404 {
        return Polled::Pending;
    }
    if !(200..300).contains(&status) {
        return Polled::Failed {
            message: format!("Cursor auth poll failed: HTTP {status}"),
        };
    }
    match token_pair(body) {
        Ok((access, refresh)) => Polled::Complete { access, refresh },
        Err(error) => Polled::Failed {
            message: format!("Cursor auth response missing tokens ({error})"),
        },
    }
}

fn token_pair(body: &str) -> Result<(String, String)> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Cursor auth response is not JSON: {e}")))?;
    let access = value
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| oauth_error("accessToken missing"))?;
    let refresh = value
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| oauth_error("refreshToken missing"))?;
    Ok((access.to_string(), refresh.to_string()))
}

fn refreshed_pair(body: &str, previous_refresh: &str) -> Result<(String, String)> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Cursor refresh response is not JSON: {e}")))?;
    let access = value
        .get("accessToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| oauth_error("accessToken missing from refresh response"))?;
    let refresh = value
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .unwrap_or(previous_refresh);
    Ok((access.to_string(), refresh.to_string()))
}

fn expiry_of(access_token: &str, now: Millis) -> Millis {
    let exp_secs = jwt_payload(access_token).ok().and_then(|claims| {
        claims.get("exp").and_then(|exp| {
            exp.as_i64()
                .or_else(|| exp.as_f64().map(|secs| secs as i64))
        })
    });
    match exp_secs {
        Some(secs) => Millis(secs.saturating_mul(1000).saturating_sub(EXPIRY_SKEW_MS)),
        None => Millis(now.as_millis().saturating_add(FALLBACK_TTL_MS)),
    }
}

fn token_set(access: String, refresh: String, now: Millis) -> TokenSet {
    let expires_at = expiry_of(&access, now);
    let mut set = TokenSet::new(access);
    set.refresh_token = Some(refresh);
    set.expires_at = expires_at;
    set
}

fn identity_of(access_token: &str) -> Result<AccountIdentity> {
    let claims = jwt_payload(access_token)?;
    let email = claims
        .get("email")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .filter(|email| !email.is_empty());
    let id = claims
        .get("sub")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|sub| !sub.is_empty())
        .or_else(|| email.clone())
        .ok_or_else(|| {
            oauth_error("Cursor access token carries neither `sub` nor `email`; log in again")
        })?;
    Ok(AccountIdentity {
        label: email.clone().unwrap_or_else(|| id.clone()),
        id,
        email,
        plan: None,
    })
}

fn backoff(attempt: u32, base: Duration) -> Duration {
    let factor = 0.8 + rand::thread_rng().gen::<f64>() * 0.4;
    let scaled = base.as_secs_f64() * 2f64.powi(attempt as i32) * factor;
    Duration::from_secs_f64(scaled)
}

async fn poll_once(http: &dyn OAuthHttp, login: &ScreenLogin) -> Result<DevicePoll> {
    let reply = match http
        .get(&poll_url(login), &[("Accept", "application/json")])
        .await
    {
        Ok(reply) => reply,
        Err(_) => return Ok(DevicePoll::Pending),
    };
    Ok(match classify_poll(reply.status, &reply.body) {
        Polled::Pending => DevicePoll::Pending,
        Polled::Complete { access, refresh } => {
            DevicePoll::Success(token_set(access, refresh, Millis::now()))
        }
        Polled::Failed { message } => DevicePoll::Failed { message },
    })
}

async fn refresh_with(
    http: &dyn OAuthHttp,
    refresh_token: &str,
    base: Duration,
) -> Result<TokenSet> {
    let authorization = format!("Bearer {refresh_token}");
    let mut last: Option<Error> = None;
    for attempt in 0..REFRESH_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(backoff(attempt - 1, base)).await;
        }
        let reply = http
            .post_json(
                cursor::REFRESH,
                &[
                    ("Authorization", authorization.as_str()),
                    ("Accept", "application/json"),
                ],
                "{}".to_string(),
            )
            .await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                last = Some(oauth_failure(
                    FailureClass::Transient,
                    Cursor::ID,
                    format!("refresh attempt {} failed: {error}", attempt + 1),
                ));
                continue;
            }
        };
        match reply.status {
            200..=299 => {
                let (access, refresh) = refreshed_pair(&reply.body, refresh_token)?;
                return Ok(token_set(access, refresh, Millis::now()));
            }
            401 | 403 => {
                return Err(oauth_failure(
                    FailureClass::Permanent,
                    Cursor::ID,
                    format!("refresh rejected with HTTP {}", reply.status),
                ))
            }
            status if RETRYABLE.contains(&status) => {
                last = Some(oauth_failure(
                    FailureClass::Transient,
                    Cursor::ID,
                    format!(
                        "refresh attempt {}/{REFRESH_ATTEMPTS} got HTTP {status}",
                        attempt + 1
                    ),
                ));
            }
            status => {
                return Err(match endpoint_failure(status, &reply.body) {
                    Some((class, detail)) => oauth_failure(class, Cursor::ID, detail),
                    None => oauth_failure(
                        FailureClass::Transient,
                        Cursor::ID,
                        format!("refresh got HTTP {status}"),
                    ),
                });
            }
        }
    }
    Err(last
        .unwrap_or_else(|| oauth_failure(FailureClass::Transient, Cursor::ID, "refresh gave up")))
}

#[async_trait]
impl OAuthPlatform for Cursor {
    fn id(&self) -> &'static str {
        Self::ID
    }

    fn label(&self) -> &'static str {
        "Cursor"
    }

    fn description(&self) -> &'static str {
        "Sign in on cursor.com; the CLI polls until that page reports the login is done."
    }

    fn begins_with_loopback(&self) -> bool {
        false
    }

    fn begins_with_screen_login(&self) -> bool {
        true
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
        true
    }

    fn validates_redirect_port(&self) -> bool {
        false
    }

    fn authorization_url(&self, _state: &str, _pkce: Option<&Pkce>, _port: u16) -> Result<String> {
        Err(oauth_error(format!(
            "{}: no authorize URL — the browser-completion flow builds its own at {}",
            Self::ID,
            cursor::LOGIN
        )))
    }

    async fn exchange_code(
        &self,
        _code: &str,
        _pkce: Option<&Pkce>,
        _port: u16,
    ) -> Result<TokenSet> {
        Err(oauth_error(format!(
            "{}: there is no authorization code; the poll at {} delivers the tokens",
            Self::ID,
            cursor::POLL
        )))
    }

    async fn screen_login_start(&self) -> Result<ScreenLogin> {
        let pkce = Pkce::generate();
        let session = Uuid::new_v4().to_string();
        Ok(ScreenLogin::new(
            login_url(&session, pkce.challenge()),
            session,
            pkce.verifier(),
        ))
    }

    async fn screen_login_poll(&self, login: &ScreenLogin) -> Result<DevicePoll> {
        let http = Http::shared()?;
        poll_once(http, login).await
    }

    async fn refresh(&self, refresh_token: &str) -> Result<TokenSet> {
        let http = Http::shared()?;
        refresh_with(http, refresh_token, REFRESH_BACKOFF_BASE).await
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        identity_of(&tokens.access_token)
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let mut out = Vec::new();
        if let Some(h) = header("authorization", &format!("Bearer {}", tokens.access_token)) {
            out.push(h);
        }
        out
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &[
            ("connect-protocol-version", "1"),
            ("user-agent", "connect-es/1.6.1"),
            ("x-cursor-client-type", "cli"),
            ("x-cursor-client-version", CLIENT_VERSION),
        ]
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
}
