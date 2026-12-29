use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::dialect::AccountState;
use crate::error::{Error, Result};
use crate::ids::Millis;
use crate::secret::Vault;

use super::{OAuthPlatform, TokenSet};

pub const TRANSIENT_COOLDOWN: Duration = Duration::from_secs(30);

pub const PERMANENT_COOLDOWN: Duration = Duration::from_secs(3600);

pub const FORCE_DEDUP_WINDOW: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    Transient,
    Permanent,
}

impl FailureClass {
    pub const fn is_permanent(self) -> bool {
        matches!(self, Self::Permanent)
    }
}

impl fmt::Display for FailureClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshFailure {
    pub class: FailureClass,
    pub platform: &'static str,
    pub message: String,
}

impl RefreshFailure {
    pub const fn account_state(&self) -> AccountState {
        match self.class {
            FailureClass::Transient => AccountState::Backoff,
            FailureClass::Permanent => AccountState::AuthFailed,
        }
    }
}

impl fmt::Display for RefreshFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "oauth {} refresh failed ({}): {}",
            self.platform, self.class, self.message
        )
    }
}

impl std::error::Error for RefreshFailure {}

pub(crate) fn oauth_failure(
    class: FailureClass,
    platform: &str,
    detail: impl fmt::Display,
) -> Error {
    let text = match class {
        FailureClass::Permanent => format!("oauth[permanent] {platform}: {detail}; log in again"),
        FailureClass::Transient => format!("oauth[transient] {platform}: {detail}"),
    };
    Error::InvalidState(text)
}

pub fn is_permanent(error: &Error) -> bool {
    classify(error).is_permanent()
}

pub(crate) fn classify(error: &Error) -> FailureClass {
    match error {
        Error::InvalidState(message) if message.starts_with("oauth[permanent]") => {
            FailureClass::Permanent
        }
        _ => FailureClass::Transient,
    }
}

pub fn classify_token_endpoint(status: u16, oauth_error_code: Option<&str>) -> FailureClass {
    match oauth_error_code {
        Some("invalid_grant") | Some("invalid_client") | Some("unauthorized_client")
        | Some("access_denied")
        | Some("unsupported_grant_type")
        | Some("incorrect_client_credentials")
        | Some("incorrect_device_code") => return FailureClass::Permanent,
        Some("authorization_pending") | Some("slow_down") | Some("temporarily_unavailable")
        | Some("server_error") | Some("rate_limit_exceeded") => {
            return FailureClass::Transient
        }
        Some(_) | None => {}
    }
    if status == 401 {
        return FailureClass::Permanent;
    }
    FailureClass::Transient
}

pub fn oauth_error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value.get("error")?.as_str().map(str::to_owned)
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

pub(crate) fn endpoint_failure(status: u16, body: &str) -> Option<(FailureClass, String)> {
    let parsed: Option<serde_json::Value> = serde_json::from_str(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let description = parsed
        .as_ref()
        .and_then(|value| value.get("error_description"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let success = (200..300).contains(&status);
    if success && code.is_none() {
        return None;
    }
    let class = classify_token_endpoint(status, code.as_deref());
    let detail = match (code, description) {
        (Some(code), Some(description)) => format!("{code}: {}", clip(&description)),
        (Some(code), None) => code,
        (None, _) => {
            let mut d = format!("HTTP {status}");
            let clipped = clip(body);
            if !clipped.is_empty() {
                d.push_str(&format!(" body={clipped:?}"));
            }
            d
        }
    };
    Some((class, clip(&detail).to_string()))
}

pub fn is_due(tokens: &TokenSet, now: Millis, lead: Duration) -> bool {
    is_due_at(tokens.expires_at, now, lead)
}

pub fn is_due_at(expiry: Millis, now: Millis, lead: Duration) -> bool {
    let lead_ms = i64::try_from(lead.as_millis()).unwrap_or(i64::MAX);
    expiry.remaining_ms_until(now) < lead_ms
}

pub trait CredentialStore: Send + Sync {
    fn load(&self, key: &str) -> Result<Option<TokenSet>>;
    fn save(&self, key: &str, tokens: &TokenSet) -> Result<()>;
    fn delete(&self, _key: &str) -> Result<()> {
        Ok(())
    }
    fn replace_if_current(
        &self,
        _key: &str,
        _expected: &TokenSet,
        _replacement: Option<&TokenSet>,
    ) -> Result<bool> {
        Err(crate::Error::Secret(
            "credential store does not support conditional writes".into(),
        ))
    }
    fn refresh_lock_directory(&self) -> Option<std::path::PathBuf> {
        None
    }
}

pub struct VaultStore {
    vault: StdMutex<Vault>,
}

impl VaultStore {
    pub fn new(vault: Vault) -> Self {
        Self {
            vault: StdMutex::new(vault),
        }
    }

    pub fn open_default() -> Result<Self> {
        Ok(Self::new(Vault::open_default()?))
    }
}

impl CredentialStore for VaultStore {
    fn refresh_lock_directory(&self) -> Option<std::path::PathBuf> {
        let vault = lock_std(&self.vault);
        (!vault.is_in_memory()).then(|| vault.directory().to_owned())
    }
    fn load(&self, key: &str) -> Result<Option<TokenSet>> {
        let mut vault = lock_std(&self.vault);
        vault.reload_from_disk()?;
        match vault.get(key)? {
            None => Ok(None),
            Some(raw) => {
                let tokens: TokenSet = serde_json::from_str(&raw)?;
                Ok(Some(tokens))
            }
        }
    }

    fn save(&self, key: &str, tokens: &TokenSet) -> Result<()> {
        let mut vault = lock_std(&self.vault);
        let encoded = serde_json::to_string(tokens)?;
        vault.put_and_flush(key, &encoded)?;
        Ok(())
    }

    fn replace_if_current(
        &self,
        key: &str,
        expected: &TokenSet,
        replacement: Option<&TokenSet>,
    ) -> Result<bool> {
        let encoded = replacement.map(serde_json::to_string).transpose()?;
        lock_std(&self.vault).compare_and_flush(key, encoded.as_deref(), |raw| {
            serde_json::from_str::<TokenSet>(raw).is_ok_and(|current| current == *expected)
        })
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut vault = lock_std(&self.vault);
        if vault.delete(key) {
            vault.flush()?;
        }
        Ok(())
    }
}

fn lock_std<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(unix)]
fn lock_refresh_file(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)?;
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0 {
            return Ok(file);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(not(unix))]
fn lock_refresh_file(_: &std::path::Path) -> std::io::Result<std::fs::File> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "cross-process credential refresh locking is unavailable",
    ))
}

#[derive(Clone)]
struct Cooldown {
    until: Millis,
    class: FailureClass,
    message: String,
    grant_fingerprint: [u8; 32],
}

fn grant_fingerprint(tokens: &TokenSet) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(tokens.access_token.len().to_le_bytes());
    digest.update(tokens.access_token.as_bytes());
    if let Some(refresh_token) = &tokens.refresh_token {
        digest.update([1]);
        digest.update(refresh_token.as_bytes());
    }
    digest.finalize().into()
}

pub struct Refresher {
    platform: &'static dyn OAuthPlatform,
    store: Arc<dyn CredentialStore>,
    now: fn() -> Millis,
    slots: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    generations: StdMutex<HashMap<String, u64>>,
    last_refreshed: StdMutex<HashMap<String, Millis>>,
    cooldowns: StdMutex<HashMap<String, Cooldown>>,
}

impl Refresher {
    pub fn new(platform: &'static dyn OAuthPlatform, store: Arc<dyn CredentialStore>) -> Self {
        Self::with_clock(platform, store, Millis::now)
    }

    pub fn with_clock(
        platform: &'static dyn OAuthPlatform,
        store: Arc<dyn CredentialStore>,
        now: fn() -> Millis,
    ) -> Self {
        Self {
            platform,
            store,
            now,
            slots: StdMutex::new(HashMap::new()),
            generations: StdMutex::new(HashMap::new()),
            last_refreshed: StdMutex::new(HashMap::new()),
            cooldowns: StdMutex::new(HashMap::new()),
        }
    }

    pub fn platform(&self) -> &'static dyn OAuthPlatform {
        self.platform
    }

    fn generation(&self, credential: &str) -> u64 {
        *lock_std(&self.generations).get(credential).unwrap_or(&0)
    }

    fn bump_generation(&self, credential: &str) {
        let mut generations = lock_std(&self.generations);
        *generations.entry(credential.to_owned()).or_insert(0) += 1;
    }

    fn slot_for(&self, credential: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut slots = lock_std(&self.slots);
        slots
            .entry(credential.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn cooldown(&self, credential: &str) -> Option<Cooldown> {
        lock_std(&self.cooldowns).get(credential).cloned()
    }

    fn recently_refreshed(&self, credential: &str, now: Millis) -> bool {
        let last = lock_std(&self.last_refreshed).get(credential).copied();
        match last {
            None => false,
            Some(at) => now.is_before(
                at.plus_millis(i64::try_from(FORCE_DEDUP_WINDOW.as_millis()).unwrap_or(i64::MAX)),
            ),
        }
    }

    fn remember_failure(
        &self,
        credential: &str,
        failure: &RefreshFailure,
        now: Millis,
        tokens: &TokenSet,
    ) {
        let wait = match failure.class {
            FailureClass::Transient => TRANSIENT_COOLDOWN,
            FailureClass::Permanent => PERMANENT_COOLDOWN,
        };
        lock_std(&self.cooldowns).insert(
            credential.to_owned(),
            Cooldown {
                until: now.plus_millis(i64::try_from(wait.as_millis()).unwrap_or(i64::MAX)),
                class: failure.class,
                message: failure.message.clone(),
                grant_fingerprint: grant_fingerprint(tokens),
            },
        );
    }

    pub async fn ensure_fresh(
        &self,
        credential: &str,
        force: bool,
    ) -> std::result::Result<TokenSet, RefreshFailure> {
        let generation_seen = self.generation(credential);
        let slot = self.slot_for(credential);
        let _in_flight = slot.lock().await;

        let failure = |message: String| RefreshFailure {
            class: FailureClass::Transient,
            platform: self.platform.id(),
            message,
        };

        let freecode = self.platform.id() == "freecode";
        let prior = if force {
            self.store
                .load(credential)
                .map_err(|e| failure(format!("stored credential could not be read: {e}")))?
        } else {
            None
        };
        let _process_lock = if let Some(dir) = self.store.refresh_lock_directory() {
            use sha2::{Digest, Sha256};
            let name = format!(
                "oauth-refresh-{:x}.lock",
                Sha256::digest(credential.as_bytes())
            );
            let path = dir.join(name);
            match tokio::task::spawn_blocking(move || lock_refresh_file(&path))
                .await
                .map_err(|_| failure("could not acquire credential refresh lock".into()))?
            {
                Ok(file) => Some(file),
                Err(e) if !freecode && e.kind() == std::io::ErrorKind::Unsupported => None,
                Err(e) => {
                    return Err(failure(format!(
                        "could not acquire credential refresh lock: {e}"
                    )))
                }
            }
        } else {
            None
        };

        let tokens = self
            .store
            .load(credential)
            .map_err(|e| failure(format!("stored credential could not be read: {e}")))?
            .ok_or_else(|| failure(format!("no credential is stored under {credential}")))?;

        if prior
            .as_ref()
            .is_some_and(|before| grant_fingerprint(before) != grant_fingerprint(&tokens))
        {
            return Ok(tokens);
        }

        if self.generation(credential) > generation_seen {
            return Ok(tokens);
        }

        let now = (self.now)();
        let expiry = self.platform.credential_expiry(&tokens);
        let due = is_due_at(expiry, now, self.platform.refresh_lead());
        if !force && !due {
            return Ok(tokens);
        }
        if force && !due && self.recently_refreshed(credential, now) {
            return Ok(tokens);
        }

        let tokens = if let Some(cooldown) = self.cooldown(credential) {
            if cooldown.grant_fingerprint != grant_fingerprint(&tokens) {
                lock_std(&self.cooldowns).remove(credential);
                tokens
            } else if now.is_before(cooldown.until) {
                match cooldown.class {
                    FailureClass::Permanent if due => {
                        return Err(RefreshFailure {
                            class: FailureClass::Permanent,
                            platform: self.platform.id(),
                            message: cooldown.message,
                        });
                    }
                    FailureClass::Transient if !force => {
                        return Ok(tokens);
                    }
                    _ => tokens,
                }
            } else {
                tokens
            }
        } else {
            tokens
        };

        let Some(refresh_token) = tokens.refresh_token.clone() else {
            let refresh_failure = RefreshFailure {
                class: FailureClass::Permanent,
                platform: self.platform.id(),
                message: format!("credential {credential} has no refresh token; log in again"),
            };
            self.remember_failure(credential, &refresh_failure, now, &tokens);
            return Err(refresh_failure);
        };

        let refreshed = match self
            .platform
            .refresh_with_context(&refresh_token, &tokens)
            .await
        {
            Ok(fresh) => fresh,

            Err(error) => {
                let refresh_failure = RefreshFailure {
                    class: classify(&error),
                    platform: self.platform.id(),
                    message: error.to_string(),
                };
                if refresh_failure.class.is_permanent()
                    && refresh_failure.message.contains("invalid_grant")
                {
                    let _ = self.store.replace_if_current(credential, &tokens, None);
                    lock_std(&self.last_refreshed).remove(credential);
                }
                self.remember_failure(credential, &refresh_failure, (self.now)(), &tokens);
                return Err(refresh_failure);
            }
        };

        if let Err(error) = self
            .store
            .replace_if_current(credential, &tokens, Some(&refreshed))
            .and_then(|updated| {
                if updated {
                    Ok(())
                } else {
                    Err(crate::Error::Secret(
                        "credential changed during refresh".into(),
                    ))
                }
            })
        {
            let refresh_failure = RefreshFailure {
                class: FailureClass::Transient,
                platform: self.platform.id(),
                message: format!(
                    "refresh succeeded but the credential could not be saved ({error}); \
                     the stored token set may now be stale — log in again if this repeats"
                ),
            };
            self.remember_failure(credential, &refresh_failure, (self.now)(), &tokens);
            return Err(refresh_failure);
        }

        self.bump_generation(credential);
        lock_std(&self.last_refreshed).insert(credential.to_owned(), (self.now)());
        lock_std(&self.cooldowns).remove(credential);
        Ok(refreshed)
    }
}
