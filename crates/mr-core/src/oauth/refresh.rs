//! Proactive and forced credential refresh: single-flight admission, failure classification,
//! and vault persistence ordering.
//!
//! The three rules this file exists to enforce:
//!
//! 1. **One refresh per credential, ever in flight at a time.** Refresh tokens are frequently
//!    *single-use*: if two callers refresh concurrently, the second succeeds only because the
//!    first's rotation has already landed — and the winner's response invalidates the loser's
//!    stored token, leaving one half of the pair dead. Depending on the provider that either
//!    bricks the account until re-login or silently oscillates between two identities. The
//!    single-flight slot below makes concurrent callers await the in-flight refresh's result
//!    instead of starting a second one — including when the caller forced it after a 401.
//! 2. **Persist before reporting success.** The new tokens are written to the vault (and
//!    flushed) *before* `ensure_fresh` returns them: a success the store never heard about
//!    would show a green panel and a token set that dies with the next restart.
//! 3. **Classify, don't guess.** A transient failure (5xx, 429, network) keeps the stored
//!    tokens and imposes a short cooldown; a permanent one (`invalid_grant`, `invalid_client`,
//!    HTTP 401 — the refresh token is dead or was reused) hands the account to
//!    [`AccountState::AuthFailed`] with a long cooldown and a "log in again" message.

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

/// How long a failed refresh stops further attempts before the cooldown expires.
///
/// Short enough that a provider hiccup recovers within a human's attention span, long enough
/// that a rate-limited endpoint is not hammered by the panel's refresh-on-every-request.
pub const TRANSIENT_COOLDOWN: Duration = Duration::from_secs(30);

/// Cooldown after a permanent failure: the credential cannot work until a human re-authenticates
/// (or the account is replaced), so retrying more often than this only generates traffic.
pub const PERMANENT_COOLDOWN: Duration = Duration::from_secs(3600);

/// Window in which a *forced* refresh accepts the previous rotation's result instead of
/// starting another one. A forced call exists to repair an observed 401 — but if a rotation
/// completed moments ago, that 401 came from the token that has just been replaced, and
/// rotating again would burn a single-use refresh token for nothing.
pub const FORCE_DEDUP_WINDOW: Duration = Duration::from_secs(10);

/// Which kind of refresh failure this is — the decision everything else hangs off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureClass {
    /// The tokens themselves are probably still good; the *attempt* failed. Retry after a
    /// short cooldown with the stored credential untouched.
    Transient,
    /// The stored refresh token can never work again (expired, revoked, already used, or the
    /// client itself was rejected). The account needs a new login.
    Permanent,
}

impl FailureClass {
    /// `true` for [`FailureClass::Permanent`].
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

/// A refresh that did not happen, with enough structure for the panel to word it correctly.
///
/// This is deliberately *not* a plain `Error`: the caller (the conductor) has to choose between
/// "backing off, still signed in" and "this account needs a new login", and re-parsing an error
/// string for that decision would be a bug waiting to be reintroduced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefreshFailure {
    /// Retry now-and-later, or give up until a human intervenes.
    pub class: FailureClass,
    /// Which platform's refresh endpoint failed.
    pub platform: &'static str,
    /// Credential-free explanation. Permanent messages end with the panel's wording: the
    /// operator must be told to log in again.
    pub message: String,
}

impl RefreshFailure {
    /// The account state this failure asks the conductor to apply.
    ///
    /// Transient → `Backoff` (short cooldown, still signed in); permanent → `AuthFailed`
    /// ("log in again" in the panel).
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

/// Build a classified failure as the crate's `Error`.
///
/// # Why the class travels in the message
///
/// `crate::error::Error` is a fixed enum this module may not extend, and the platform trait's
/// `refresh` returns it. The classification therefore rides along as a machine-readable marker
/// at the head of an `InvalidState` message — `oauth[permanent] …` / `oauth[transient] …` —
/// decoded by [`classify`] at the single point where it matters. The marker doubles as the
/// first thing an operator reads, and permanent messages end with the required
/// "log in again".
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

/// Decode the class a platform stamped onto an [`Error`].
///
/// Everything unmarked is transient — transport failures, JSON decode failures and flow errors
/// all leave the stored tokens intact, and treating them as "the token is dead" would sign an
/// account out over a provider 500.
/// Whether `error` says the stored credential can never be refreshed again.
///
/// The conductor has to make the same choice [`Refresher`] makes — back off and retry a live
/// credential, or tell the operator to sign in again — for a refresh it drives itself: the Colab
/// lane resolves its own grant document instead of going through a `Refresher`, because that
/// document is the lane's contract and not an account's token record. Exposing the classifier
/// keeps the bracketed class marker in the message a private encoding detail rather than a string
/// a second crate re-parses.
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

/// Classify a token-endpoint failure from its HTTP status and its OAuth error code, if the
/// body carried one.
///
/// The code wins over the status because providers answer with 200 + `{"error": …}` as often as
/// with a real 4xx, and the *code* is what says whether the credential can ever work again:
///
/// * `invalid_grant` / `invalid_client` (and the device flow's `access_denied`) — permanent:
///   the refresh token expired, was revoked, was already used, or the client itself was
///   rejected. Re-login is the only remedy. (Codex's manager draws the same line: invalid
///   grant on 400, and any 401, are permanent; everything else is retryable.)
/// * HTTP 401 without a code — permanent, same reason: the presented credential was refused.
/// * 408 / 429 / 5xx / network / anything unknown — transient: the tokens are untouched.
/// * HTTP 400 with an *unknown* code — transient, deliberately: Codex treats only
///   `invalid_grant` on 400 as fatal, and signing an account out over an unrecognised code
///   would be worse than retrying it for 30 seconds.
pub fn classify_token_endpoint(status: u16, oauth_error_code: Option<&str>) -> FailureClass {
    match oauth_error_code {
        Some("invalid_grant") | Some("invalid_client") | Some("unauthorized_client")
        | Some("access_denied")
        // RFC 6749 §5.2 and GitHub's documented spellings of the same permanent conditions:
        // a wrong grant type or wrong client credentials cannot start working on their own,
        // and a dead device code is dead. Retrying them would burn single-use state.
        | Some("unsupported_grant_type")
        | Some("incorrect_client_credentials")
        | Some("incorrect_device_code") => return FailureClass::Permanent,
        // Codes that exist to say "ask again later" — the flow's own vocabulary.
        Some("authorization_pending") | Some("slow_down") | Some("temporarily_unavailable")
        | Some("server_error") | Some("rate_limit_exceeded") => {
            return FailureClass::Transient
        }
        // Unknown code: fall through to the status.
        Some(_) | None => {}
    }
    if status == 401 {
        return FailureClass::Permanent;
    }
    // 408, 429, 5xx, plain 400 without an identifiable fatal code, 0 (never got a status).
    FailureClass::Transient
}

/// Pull `error` out of a JSON token-endpoint body.
///
/// Tolerant on purpose: bodies that are not JSON, or that carry no `error` field, yield `None`
/// and the caller classifies on status alone. The value is a protocol enum, never echo
/// material, so it is safe to put into a message later.
pub fn oauth_error_code(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    value.get("error")?.as_str().map(str::to_owned)
}

/// Truncate a provider-supplied message so one hostile `error_description` cannot flood the
/// panel or the log (same 200-char ceiling the callback pages use).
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

/// Inspect a token-endpoint reply: `None` means success, `Some` carries the classified
/// failure. Shared by every platform that speaks OAuth's JSON error shape.
///
/// * A JSON `error` field decides even on HTTP 200 — providers answer both ways —
/// * the OAuth error code, not the bare status, decides whether the credential is dead
///   (`classify_token_endpoint`),
/// * the whole message is clipped, so a hostile `error_description` cannot flood the panel
///   by splitting itself across fields.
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

/// Whether `tokens` need a proactive refresh at `now`, given a platform's refresh lead.
///
/// `expires_at - now < lead` — strictly, so a token that expires *exactly* at the lead boundary
/// is not yet worth a round trip. Already-expired tokens report a remaining time of zero,
/// which is always `< lead`, so they are always due.
pub fn is_due(tokens: &TokenSet, now: Millis, lead: Duration) -> bool {
    is_due_at(tokens.expires_at, now, lead)
}

/// [`is_due`](fn.is_due.html) against an explicit expiry instant.
///
/// The platform's [`credential_expiry`](OAuthPlatform::credential_expiry) decides which clock
/// actually governs the credential — for Mistral's Vibe API that is the ID token's expiry, not
/// the access token's — so the refresher evaluates this, not [`is_due`](fn.is_due.html) directly.
pub fn is_due_at(expiry: Millis, now: Millis, lead: Duration) -> bool {
    let lead_ms = i64::try_from(lead.as_millis()).unwrap_or(i64::MAX);
    expiry.remaining_ms_until(now) < lead_ms
}

/// Durable storage for OAuth credentials.
///
/// The token material is durable in the vault — encryption at rest, a 0600 key, atomic flush — while
/// the non-secret metadata lives in the `oauth_credential` table of [`crate::store`]. Implementations
/// must make `save` atomic from the caller's view: either the new tokens are durable or the old ones
/// are still there, never a torn state.
pub trait CredentialStore: Send + Sync {
    /// Load the credential under `key`, if one exists.
    fn load(&self, key: &str) -> Result<Option<TokenSet>>;
    /// Persist `tokens` under `key` and flush to disk before returning.
    fn save(&self, key: &str, tokens: &TokenSet) -> Result<()>;
    /// Remove the credential under `key`, flushing the deletion before returning.
    fn delete(&self, _key: &str) -> Result<()> {
        Ok(())
    }
    /// Atomically replace a matching grant. Stores without atomic support must refuse the write.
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
    /// Directory for cross-process refresh locks, if the store is shared between processes.
    fn refresh_lock_directory(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// The [`Vault`]-backed store. The vault needs `&mut` for writes, so it sits behind a mutex;
/// the single-flight admission in [`Refresher`] serialises writes per credential anyway.
pub struct VaultStore {
    vault: StdMutex<Vault>,
}

impl VaultStore {
    /// Wrap an already-open vault.
    pub fn new(vault: Vault) -> Self {
        Self {
            vault: StdMutex::new(vault),
        }
    }

    /// Open the default vault location.
    pub fn open_default() -> Result<Self> {
        Ok(Self::new(Vault::open_default()?))
    }
}

impl CredentialStore for VaultStore {
    fn refresh_lock_directory(&self) -> Option<std::path::PathBuf> {
        let vault = lock_std(&self.vault);
        // The degraded in-memory vault has no directory; a relative lock path would land in the
        // working directory.
        (!vault.is_in_memory()).then(|| vault.directory().to_owned())
    }
    fn load(&self, key: &str) -> Result<Option<TokenSet>> {
        // A poisoned mutex means *some* holder panicked while holding it; the vault data
        // itself is unaffected (writes are atomic temp+rename), so recovering is safe — and
        // panicking here would abort the process anyway (`panic = "abort"`).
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

/// `Mutex::lock` without `unwrap`: poisoning only means another thread panicked mid-critical-
/// section, and with `panic = "abort"` there are no other threads left to worry about — the
/// data behind it is what matters.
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
        // The open file owns the lock until the refresh completes and this guard is dropped.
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
    /// The grant that failed. A sign-in can replace it under the same credential id.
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

/// Refreshes credentials on behalf of the relay: proactive (before expiry), forced (after a
/// 401), single-flight, classified, persisted-before-success.
///
/// One `Refresher` serves one platform — the platform is fixed at construction so that
/// [`ensure_fresh`](Refresher::ensure_fresh) can keep the brief's `(credential_id, force)`
/// signature while still knowing whose endpoint to call.
pub struct Refresher {
    platform: &'static dyn OAuthPlatform,
    store: Arc<dyn CredentialStore>,
    now: fn() -> Millis,
    /// One `tokio::sync::Mutex` per credential: waiters queue here instead of issuing a
    /// second refresh.
    slots: StdMutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// How many refreshes have completed for a credential. A caller records the generation
    /// *before* queueing; if it moved by the time the slot is acquired, someone else already
    /// produced fresh tokens and this caller returns those — the mechanism that collapses N
    /// concurrent forced calls into one network refresh.
    generations: StdMutex<HashMap<String, u64>>,
    /// When the last successful refresh landed, for [`FORCE_DEDUP_WINDOW`]'s check.
    last_refreshed: StdMutex<HashMap<String, Millis>>,
    cooldowns: StdMutex<HashMap<String, Cooldown>>,
}

impl Refresher {
    /// Build a refresher using the system clock.
    pub fn new(platform: &'static dyn OAuthPlatform, store: Arc<dyn CredentialStore>) -> Self {
        Self::with_clock(platform, store, Millis::now)
    }

    /// Build a refresher with an injected clock — the refresh-lead and cooldown arithmetic is
    /// tested against fixed instants instead of wall time.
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

    /// The platform this refresher serves.
    pub fn platform(&self) -> &'static dyn OAuthPlatform {
        self.platform
    }

    /// Current generation for a credential (0 when never refreshed).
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

    /// Did a successful refresh land for this credential within the dedup window?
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

    /// Make sure `credential`'s access token is usable at the next request, refreshing it when
    /// it is due, and always when `force` is set.
    ///
    /// * **Proactive:** refresh when `expires_at - now < platform.refresh_lead()`.
    /// * **Forced (401 repair):** refresh even when the token looks fresh — an observed 401
    ///   outranks our local clock — and bypass cooldowns, because the upstream's refusal is
    ///   better evidence than our classification. Still single-flight: a forced call queued
    ///   behind someone else's just-completed refresh returns *that* result rather than
    ///   starting a second rotation.
    /// * **Classified:** returns [`RefreshFailure`] rather than a bare error so the caller can
    ///   distinguish "back off" from "log in again" without parsing strings.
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

        // Refresh tokens rotate, and the relay, the conductor and the CLI run as independent
        // processes over the same vault, so their per-process mutexes are insufficient: two
        // processes that both find a grant due would each spend the same single-use refresh
        // token, and the loser would sign the account out. Hold a separate advisory lock over the
        // read, exchange, and durable write.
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
                // Freecode has always required the lock. Elsewhere a platform without advisory
                // locks degrades to the in-process slot rather than refusing to refresh at all.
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

        // Someone else refreshed while we waited on the slot: their persisted result is the
        // answer, whatever we were about to do. This is what makes N concurrent callers
        // (force or not) collapse into one network refresh.
        if self.generation(credential) > generation_seen {
            return Ok(tokens);
        }

        let now = (self.now)();
        // Which clock governs is the platform's call: Mistral's Vibe credential is its ~15-minute
        // ID token, so scheduling on the access token would present an expired ID token for most
        // of the hour.
        let expiry = self.platform.credential_expiry(&tokens);
        let due = is_due_at(expiry, now, self.platform.refresh_lead());
        if !force && !due {
            return Ok(tokens);
        }
        // Forced and not due, but a rotation just landed: the 401 that forced this call came
        // from the token that rotation already replaced — accepting its result rather than
        // burning another single-use refresh token.
        if force && !due && self.recently_refreshed(credential, now) {
            return Ok(tokens);
        }

        // Cooldowns shape *non-forced* attempts; `force` carries fresh evidence (an observed
        // 401) that outranks our own classification — except for a permanent failure on a
        // credential that is still due: that refresh token is provably dead, and re-presenting
        // it on every 401 would burn attempts until a human logs in again. (Tokens that
        // suddenly look *fresh* next to a stale cooldown mean a re-login landed; the fall-
        // through below lets a forced rotation proceed instead of serving a cached verdict.)
        // A sign-in writes a new token set under the same credential. The cooldown was taken
        // against the *old* tokens; when the stored token no longer matches the one the failure
        // was observed with, the verdict is about a credential that no longer exists.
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
                        // Tokens are intact and the endpoint is (recently) unhappy: hand back
                        // what we have and let the cooldown run its course.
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
            // Nothing to refresh with: this credential can only ever be replaced by a login.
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
                    // Delete only the grant that was just refused. A sign-in (or another
                    // process's rotation) may have replaced it while the request was in flight,
                    // and deleting that replacement would destroy a working credential.
                    let _ = self.store.replace_if_current(credential, &tokens, None);
                    lock_std(&self.last_refreshed).remove(credential);
                }
                self.remember_failure(credential, &refresh_failure, (self.now)(), &tokens);
                return Err(refresh_failure);
            }
        };

        // Ordering trap: persist BEFORE reporting success. A single-use refresh token has just
        // been spent — if the write fails and we returned these tokens anyway, the panel would
        // show green while the stored credential (the only one that survives a restart) holds
        // a token that no longer works. We report the save failure instead, classified
        // transient: for a provider with reusable refresh tokens the next attempt recovers,
        // and for a single-use one the next attempt lands on `invalid_grant` and the account
        // moves to `AuthFailed` — both honest, neither a silent lie.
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
