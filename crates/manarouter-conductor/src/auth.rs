use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use argon2::password_hash::{
    rand_core::OsRng, PasswordHash, PasswordHasher, PasswordVerifier, SaltString,
};
use argon2::Argon2;
use rand::RngCore;
use subtle::ConstantTimeEq;

pub const SESSION_TTL: Duration = Duration::from_secs(16 * 60 * 60);
pub const SESSION_COOKIE: &str = "manarouter_session";
pub const LOGIN_FAILURE_DELAY_MS: u64 = 200;

const LOGIN_MAX_FAILURES: usize = 10;
const LOGIN_WINDOW_SECS: u64 = 60;

#[derive(Debug, Default)]
pub struct LoginRateLimiter {
    inner: Mutex<HashMap<IpAddr, LoginAttempts>>,
}

#[derive(Debug, Default)]
struct LoginAttempts {
    failures: Vec<Instant>,
    pending: usize,
}

impl LoginRateLimiter {
    pub(crate) fn admit(&self, ip: IpAddr) -> Option<LoginAttempt<'_>> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        guard.retain(|_, attempts| {
            attempts
                .failures
                .retain(|&time| now.duration_since(time) < Duration::from_secs(LOGIN_WINDOW_SECS));
            attempts.pending != 0 || !attempts.failures.is_empty()
        });
        let attempts = guard.entry(ip).or_default();
        if attempts.pending + attempts.failures.len() >= LOGIN_MAX_FAILURES {
            return None;
        }
        attempts.pending += 1;
        Some(LoginAttempt {
            limiter: self,
            ip,
            verified: false,
        })
    }

    pub(crate) fn clear(&self, ip: IpAddr) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(attempts) = guard.get_mut(&ip) {
            attempts.failures.clear();
        }
    }
}

pub(crate) struct LoginAttempt<'a> {
    limiter: &'a LoginRateLimiter,
    ip: IpAddr,
    pub(crate) verified: bool,
}

impl Drop for LoginAttempt<'_> {
    fn drop(&mut self) {
        let mut guard = self.limiter.inner.lock().unwrap_or_else(|e| e.into_inner());
        let attempts = guard.get_mut(&self.ip).expect("pending login reservation");
        attempts.pending -= 1;
        if !self.verified {
            attempts.failures.push(Instant::now());
        }
    }
}

pub fn login_limiter() -> &'static LoginRateLimiter {
    static LIMITER: std::sync::OnceLock<LoginRateLimiter> = std::sync::OnceLock::new();
    LIMITER.get_or_init(LoginRateLimiter::default)
}

pub fn hash_password(plain: &str) -> Result<String, AuthError> {
    if plain.is_empty() {
        return Err(AuthError::EmptyPassword);
    }
    let salt = SaltString::generate(&mut OsRng);
    Argon2::default()
        .hash_password(plain.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|_| AuthError::HashFailed)
}

pub fn verify_password(plain: &str, stored_phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored_phc) else {
        tracing::error!("stored password hash is malformed; no password can match it");
        return false;
    };
    Argon2::default()
        .verify_password(plain.as_bytes(), &parsed)
        .is_ok()
}

pub fn is_loopback(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    trimmed.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn is_remote_exposed(bind_host: &str) -> bool {
    !is_loopback(bind_host)
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("password must not be empty")]
    EmptyPassword,
    #[error("could not hash the password")]
    HashFailed,
}

#[derive(Debug, Default)]
pub struct Sessions {
    inner: Mutex<HashMap<[u8; 32], Session>>,
}

#[derive(Debug, Clone, Copy)]
struct Session {
    expires_at: u64,
}

impl Sessions {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn issue(&self) -> String {
        let mut raw = [0u8; 32];
        OsRng.fill_bytes(&mut raw);
        let token = hex_encode(&raw);
        let now = unix_now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.expires_at > now);
        guard.insert(
            raw,
            Session {
                expires_at: now + SESSION_TTL.as_secs(),
            },
        );
        token
    }

    pub fn verify(&self, token: &str) -> bool {
        let Some(raw) = hex_decode_32(token) else {
            return false;
        };
        let now = unix_now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.expires_at > now);
        let mut found = false;
        for (k, v) in guard.iter_mut() {
            if bool::from(k.ct_eq(&raw)) {
                v.expires_at = now + SESSION_TTL.as_secs();
                found = true;
            }
        }
        found
    }

    pub fn revoke(&self, token: &str) {
        let Some(raw) = hex_decode_32(token) else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|k, _| !bool::from(k.ct_eq(&raw)));
    }

    pub fn revoke_all(&self) {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub fn len(&self) -> usize {
        let now = unix_now();
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, s| s.expires_at > now);
        guard.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Debug, Clone)]
pub struct PanelAuth {
    pub bind_host: String,
    pub password_hash: Option<String>,
    pub allow_remote_without_password: bool,
    pub sessions: Arc<Sessions>,
}

impl PanelAuth {
    pub fn resolve(
        bind_host: &str,
        password_hash: Option<String>,
        allow_remote_without_password: bool,
    ) -> Result<Self, AuthError> {
        let remote = !is_loopback(bind_host);
        if remote && password_hash.is_none() && !allow_remote_without_password {
            return Err(AuthError::EmptyPassword);
        }
        if remote && password_hash.is_none() {
            tracing::warn!(
                host = bind_host,
                "the control plane is bound to a non-loopback address with NO password; \
                 anyone who can reach this port can read and change your configuration. \
                 Set a password, or bind to 127.0.0.1."
            );
        }
        Ok(Self {
            bind_host: bind_host.to_owned(),
            password_hash,
            allow_remote_without_password,
            sessions: Arc::new(Sessions::new()),
        })
    }

    pub fn password_required(&self) -> bool {
        self.password_hash.is_some()
    }

    pub fn login(&self, password: &str) -> Option<String> {
        let stored = self.password_hash.as_deref()?;
        verify_password(password, stored).then(|| self.sessions.issue())
    }

    pub fn permits(&self, token: Option<&str>) -> bool {
        if !self.password_required()
            && (is_loopback(&self.bind_host) || self.allow_remote_without_password)
        {
            return true;
        }
        token.is_some_and(|t| self.sessions.verify(t))
    }
}

pub fn cookie_value<'a>(header: &'a str, name: &str) -> Option<&'a str> {
    header.split(';').find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        (k == name).then_some(v)
    })
}

pub fn origin_is_acceptable(
    origin: Option<&str>,
    referer: Option<&str>,
    request_host: Option<&str>,
    port: u16,
) -> bool {
    let Some(value) = origin.or(referer) else {
        return true;
    };
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        80
    } else if scheme.eq_ignore_ascii_case("https") {
        443
    } else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let (host, port_part) = split_host_port(authority);
    if is_loopback(host) {
        return match port_part {
            None => default_port == port,
            Some(p) => p.parse::<u16>().is_ok_and(|p| p == port),
        };
    }
    let Some(request_host) = request_host else {
        return false;
    };
    let (srv_host, srv_port) = split_host_port(request_host);
    if !host.eq_ignore_ascii_case(srv_host) {
        return false;
    }
    match (port_part, srv_port) {
        (Some(a), Some(b)) => {
            a.parse::<u16>().ok() == b.parse::<u16>().ok() && a.parse::<u16>().is_ok()
        }
        (None, None) => true,
        _ => false,
    }
}

pub fn host_is_acceptable(request_host: Option<&str>, bind_host: &str, peer_present: bool) -> bool {
    let Some(raw) = request_host else {
        return !peer_present;
    };
    let (host, _) = split_host_port(raw);
    if host.is_empty() {
        return false;
    }
    if is_loopback(host) {
        return true;
    }
    let normalized = host.trim().trim_start_matches('[').trim_end_matches(']');
    if let Ok(IpAddr::V4(v4)) = normalized.parse::<IpAddr>() {
        let octets = v4.octets();
        if octets[0] == 100 && (64..=127).contains(&octets[1]) {
            return true;
        }
    }
    if normalized.to_ascii_lowercase().ends_with(".ts.net") {
        return true;
    }
    if !is_loopback(bind_host) {
        let configured = bind_host
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']');
        if normalized.eq_ignore_ascii_case(configured) {
            return true;
        }
    }
    false
}

fn split_host_port(authority: &str) -> (&str, Option<&str>) {
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    if let Some(close) = authority.find(']') {
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        return (host, rest.strip_prefix(':'));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => (h, Some(p)),
        _ => (authority, None),
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn hex_decode_32(s: &str) -> Option<[u8; 32]> {
    if s.len() != 64 {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_val(bytes[i * 2])?;
        let lo = hex_val(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_admission_counts_pending_attempts_and_completed_failures() {
        let limiter = LoginRateLimiter::default();
        let ip = IpAddr::from([127, 0, 0, 1]);
        let mut pending: Vec<_> = (0..LOGIN_MAX_FAILURES)
            .map(|_| limiter.admit(ip).unwrap())
            .collect();
        assert!(limiter.admit(ip).is_none());

        drop(pending.pop());
        assert!(limiter.admit(ip).is_none());
        pending.pop().unwrap().verified = true;
        pending.push(limiter.admit(ip).unwrap());
        assert!(limiter.admit(ip).is_none());

        limiter.clear(ip);
        pending.push(limiter.admit(ip).unwrap());
        assert!(limiter.admit(ip).is_none());
    }
}
