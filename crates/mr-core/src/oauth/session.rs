use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{oneshot, Mutex, Notify};

use super::flow::{Callback, Loopback};
use super::{DeviceAuthorization, DevicePoll, OAuthPlatform, Pkce, ScreenLogin, TokenSet};

const SESSION_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_SESSIONS: usize = 64;
const SCREEN_POLL_START: Duration = Duration::from_secs(1);
const SCREEN_POLL_GROWTH: f32 = 1.2;
const SCREEN_POLL_MAX: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingError {
    Gone,
    Busy,
    Mismatch,
}

#[derive(Clone)]
pub struct OAuthSessions {
    sessions: Arc<Mutex<HashMap<String, Pending>>>,
    status: Arc<Mutex<HashMap<String, (SessionStatus, tokio::time::Instant)>>>,
    manual: Arc<Mutex<HashMap<String, Arc<ManualSlot>>>>,
}

struct ManualSlot {
    provider_id: String,
    state: String,
    pkce_bound: bool,
    port: u16,
    callback: Mutex<Option<Callback>>,
    notify: tokio::sync::Notify,
    expires: tokio::time::Instant,
}

#[derive(Clone, Debug)]
pub enum SessionStatus {
    Pending,
    Done(Box<super::AccountIdentity>),
    Failed(String),
}

struct Pending {
    platform: &'static dyn OAuthPlatform,
    kind: PendingKind,
    expires: tokio::time::Instant,
    provider_id: String,
    last_polled: Option<tokio::time::Instant>,
    interval: Duration,
    busy: bool,
    stop: Arc<Notify>,
}

impl Pending {
    fn committing(&self) -> bool {
        self.busy && !matches!(self.kind, PendingKind::InProgress(_))
    }

    fn has_grant(&self) -> bool {
        matches!(
            self.kind,
            PendingKind::BrowserComplete {
                identity: Some(_),
                ..
            } | PendingKind::Device {
                result: Some(_),
                ..
            } | PendingKind::Screen {
                result: Some(_),
                ..
            }
        )
    }
}

enum PendingKind {
    Browser {
        state: String,
        pkce: Option<Pkce>,
        secret: Option<String>,
        listener: Loopback,
    },
    BrowserComplete {
        tokens: TokenSet,
        identity: Option<super::AccountIdentity>,
    },
    Paste {
        state: String,
        pkce: Option<Pkce>,
        secret: Option<String>,
    },
    InProgress(oneshot::Receiver<()>),
    Device {
        authorization: DeviceAuthorization,
        secret: Option<String>,
        result: Option<TokenSet>,
    },
    Screen {
        login: ScreenLogin,
        result: Option<TokenSet>,
    },
}

#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum PollResult {
    Pending {
        retry_after_seconds: u64,
    },
    SlowDown {
        interval_seconds: u64,
    },
    Complete {
        tokens: TokenSet,
        identity: super::AccountIdentity,
    },
    Failed {
        message: String,
    },
}

impl OAuthSessions {
    pub fn new() -> Self {
        Self {
            sessions: Arc::new(Mutex::new(HashMap::new())),
            status: Arc::new(Mutex::new(HashMap::new())),
            manual: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn start_browser(
        &self,
        platform: &'static dyn OAuthPlatform,
        provider_id: String,
    ) -> Result<(String, String), String> {
        if !platform.begins_with_loopback() {
            return Err(if platform.begins_with_screen_login() {
                "platform is finished on the provider's own page, not by redirecting back here"
                    .to_string()
            } else {
                "platform requires device-code authorization".to_string()
            });
        }
        self.ensure_capacity().await?;
        self.discard_superseded(&provider_id, platform.id()).await;
        let listener = Loopback::bind(
            platform.redirect_ports(),
            platform.validates_redirect_port(),
        )
        .await
        .map_err(safe_error)?;
        let state = super::flow::new_state();
        let pkce = platform.requires_pkce().then(Pkce::generate);
        let redirect_port = listener.port();
        let (url, secret) = platform
            .authorization_url_with_secret(&state, pkce.as_ref(), redirect_port)
            .map_err(safe_error)?;
        let expires = tokio::time::Instant::now() + SESSION_TTL;
        let id = self
            .insert(Pending {
                platform,
                kind: PendingKind::Browser {
                    state: state.clone(),
                    pkce,
                    secret,
                    listener,
                },
                expires,
                provider_id: provider_id.clone(),
                last_polled: None,
                interval: Duration::from_secs(5),
                busy: false,
                stop: Arc::new(Notify::new()),
            })
            .await?;
        self.set_status(&id, SessionStatus::Pending, SESSION_TTL)
            .await;
        self.manual.lock().await.insert(
            id.clone(),
            Arc::new(ManualSlot {
                provider_id,
                state,
                pkce_bound: platform.requires_pkce(),
                port: redirect_port,
                callback: Mutex::new(None),
                notify: tokio::sync::Notify::new(),
                expires,
            }),
        );
        Ok((id, url))
    }

    pub async fn start_paste(
        &self,
        platform: &'static dyn OAuthPlatform,
        provider_id: String,
    ) -> Result<(String, String), String> {
        if platform.paste_redirect_uri().is_none() {
            return Err("platform cannot be finished by pasting a code".into());
        }
        self.ensure_capacity().await?;
        self.discard_superseded(&provider_id, platform.id()).await;
        let state = super::flow::new_state();
        let pkce = platform.requires_pkce().then(Pkce::generate);
        let (url, secret) = platform
            .authorization_url_with_secret(&state, pkce.as_ref(), 0)
            .map_err(safe_error)?;
        let expires = tokio::time::Instant::now() + SESSION_TTL;
        let id = self
            .insert(Pending {
                platform,
                kind: PendingKind::Paste {
                    state: state.clone(),
                    pkce,
                    secret,
                },
                expires,
                provider_id: provider_id.clone(),
                last_polled: None,
                interval: Duration::from_secs(5),
                busy: false,
                stop: Arc::new(Notify::new()),
            })
            .await?;
        self.manual.lock().await.insert(
            id.clone(),
            Arc::new(ManualSlot {
                provider_id,
                state,
                pkce_bound: platform.requires_pkce(),
                port: 0,
                callback: Mutex::new(None),
                notify: tokio::sync::Notify::new(),
                expires,
            }),
        );
        self.set_status(&id, SessionStatus::Pending, SESSION_TTL)
            .await;
        Ok((id, url))
    }

    async fn discard_superseded(&self, provider_id: &str, platform_id: &str) {
        let stale: Vec<_> = self
            .sessions
            .lock()
            .await
            .iter()
            .filter(|(_, pending)| {
                pending.provider_id == provider_id && pending.platform.id() == platform_id
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in stale {
            self.cancel(&id, provider_id).await;
        }
    }

    pub async fn cancel(&self, id: &str, provider_id: &str) -> bool {
        let mut sessions = self.sessions.lock().await;
        let Some(pending) = sessions
            .get(id)
            .filter(|pending| pending.provider_id == provider_id)
        else {
            return false;
        };
        if pending.committing() {
            return false;
        }
        pending.stop.notify_one();
        let kind = sessions.remove(id).expect("matched session").kind;
        self.manual.lock().await.remove(id);
        self.status.lock().await.remove(id);
        drop(sessions);
        if let PendingKind::InProgress(released) = kind {
            let _ = released.await;
        }
        true
    }

    pub async fn start_device(
        &self,
        platform: &'static dyn OAuthPlatform,
        provider_id: String,
    ) -> Result<(String, DeviceAuthorization), String> {
        if !platform.supports_device_flow() {
            return Err(if platform.begins_with_screen_login() {
                "platform is finished on the provider's own page, so there is no code to enter"
                    .to_string()
            } else {
                "platform requires browser redirect authorization".to_string()
            });
        }
        self.ensure_capacity().await?;
        let (authorization, secret) = platform
            .device_start_with_secret()
            .await
            .map_err(safe_error)?;
        let expires = tokio::time::Instant::now() + authorization.expires_in.min(SESSION_TTL);
        let interval = authorization
            .interval
            .max(Duration::from_secs(1))
            .min(SESSION_TTL);
        let id = self
            .insert(Pending {
                platform,
                kind: PendingKind::Device {
                    authorization: authorization.clone(),
                    secret,
                    result: None,
                },
                expires,
                provider_id,
                last_polled: None,
                interval,
                busy: false,
                stop: Arc::new(Notify::new()),
            })
            .await?;
        Ok((id, authorization))
    }

    pub async fn start_screen(
        &self,
        platform: &'static dyn OAuthPlatform,
        provider_id: String,
    ) -> Result<(String, String), String> {
        if !platform.begins_with_screen_login() {
            return Err("platform is not finished in the browser".into());
        }
        self.ensure_capacity().await?;
        self.discard_superseded(&provider_id, platform.id()).await;
        let login = platform.screen_login_start().await.map_err(safe_error)?;
        let url = login.url.clone();
        let expires = tokio::time::Instant::now() + SESSION_TTL;
        let id = self
            .insert(Pending {
                platform,
                kind: PendingKind::Screen {
                    login,
                    result: None,
                },
                expires,
                provider_id,
                last_polled: None,
                interval: SCREEN_POLL_START,
                busy: false,
                stop: Arc::new(Notify::new()),
            })
            .await?;
        Ok((id, url))
    }

    async fn ensure_capacity(&self) -> Result<(), String> {
        let now = tokio::time::Instant::now();
        let live = {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, pending| pending.expires > now);
            sessions.len()
        };
        self.manual
            .lock()
            .await
            .retain(|_, slot| slot.expires > now);
        self.status
            .lock()
            .await
            .retain(|_, (_, expires)| *expires > now);
        if live >= MAX_SESSIONS {
            return Err("too many pending OAuth sessions; finish or restart one".into());
        }
        Ok(())
    }

    async fn insert(&self, pending: Pending) -> Result<String, String> {
        let mut sessions = self.sessions.lock().await;
        let now = tokio::time::Instant::now();
        sessions.retain(|_, pending| pending.expires > now);
        if sessions.len() >= MAX_SESSIONS {
            return Err("too many pending OAuth sessions; finish or restart one".into());
        }
        let id = super::flow::new_state();
        sessions.insert(id.clone(), pending);
        Ok(id)
    }

    pub async fn validate_binding(
        &self,
        id: &str,
        provider_id: &str,
        platform_id: &str,
    ) -> Result<(), BindingError> {
        let sessions = self.sessions.lock().await;
        let Some(pending) = sessions.get(id) else {
            return Err(BindingError::Gone);
        };
        if pending.expires <= tokio::time::Instant::now() {
            return Err(BindingError::Gone);
        }
        if pending.busy {
            return Err(BindingError::Busy);
        }
        if pending.provider_id != provider_id || pending.platform.id() != platform_id {
            return Err(BindingError::Mismatch);
        }
        Ok(())
    }

    async fn set_status(&self, id: &str, kind: SessionStatus, ttl: Duration) {
        self.status
            .lock()
            .await
            .insert(id.to_owned(), (kind, tokio::time::Instant::now() + ttl));
    }

    pub async fn login_status(&self, id: &str) -> Option<SessionStatus> {
        let status = self.status.lock().await;
        let (kind, expires) = status.get(id)?;
        if *expires <= tokio::time::Instant::now() {
            return None;
        }
        Some(kind.clone())
    }

    pub async fn callback_parked(&self, id: &str, provider_id: &str) -> bool {
        let manual = self.manual.lock().await;
        let Some(slot) = manual.get(id) else {
            return false;
        };
        let parked = slot.callback.lock().await;
        slot.provider_id == provider_id && parked.is_some()
    }

    pub async fn submit_redirect(
        &self,
        id: &str,
        provider_id: &str,
        pasted: &str,
    ) -> Result<(), String> {
        let slot = self.manual.lock().await.get(id).cloned();
        let slot = slot.ok_or_else(|| {
            "this sign-in is no longer waiting for a browser redirect (it may have finished or \
             expired); start it again"
                .to_string()
        })?;
        if slot.provider_id != provider_id {
            return Err("OAuth session provider binding does not match".into());
        }
        if tokio::time::Instant::now() >= slot.expires {
            return Err("this sign-in expired; start it again".into());
        }
        let parsed = super::flow::parse_pasted_redirect(pasted)?;
        let state =
            match parsed.state {
                Some(state) if super::flow::state_matches(&slot.state, &state) => state,
                Some(_) => return Err(
                    "that redirect belongs to a different sign-in attempt — its state parameter \
                     does not match this session; paste the URL from the attempt you just started"
                        .into(),
                ),
                None if slot.pkce_bound => slot.state.clone(),
                None => return Err(
                    "the pasted value has no state parameter, and this platform's flow does not \
                     bind the code to this sign-in on its own, so the two cannot be tied together; \
                     paste the whole URL from the browser's address bar"
                        .into(),
                ),
            };
        let mut parked = slot.callback.lock().await;
        if parked.is_some() {
            return Err("a redirect was already submitted for this sign-in".into());
        }
        *parked = Some(Callback {
            code: parsed.code,
            state,
            port: slot.port,
        });
        drop(parked);
        slot.notify.notify_one();
        Ok(())
    }

    pub async fn finish_browser(
        &self,
        id: &str,
        provider_id: &str,
    ) -> Result<(TokenSet, super::AccountIdentity), String> {
        let (pending, _release) = self.take(id, provider_id).await?;
        let stop = pending.stop.clone();
        let result = run_operation(
            &stop,
            pending.expires,
            self.finish_browser_inner(id, pending),
        )
        .await;
        let mut sessions = self.sessions.lock().await;
        if let Some(entry) = sessions
            .get(id)
            .filter(|entry| Arc::ptr_eq(&entry.stop, &stop))
        {
            if entry.busy {
                sessions.remove(id);
            }
            self.manual.lock().await.remove(id);
            let status = match &result {
                Ok((_, identity)) => SessionStatus::Done(Box::new(identity.clone())),
                Err(message) => SessionStatus::Failed(message.clone()),
            };
            self.set_status(id, status, SESSION_TTL).await;
        }
        result
    }

    async fn finish_browser_inner(
        &self,
        id: &str,
        mut pending: Pending,
    ) -> Result<(TokenSet, super::AccountIdentity), String> {
        if let PendingKind::BrowserComplete { tokens, identity } = &pending.kind {
            if let Some(identity) = identity {
                let result = (tokens.clone(), identity.clone());
                self.reinsert(id.to_owned(), pending).await?;
                return Ok(result);
            }
            let mut tokens = tokens.clone();
            let platform = pending.platform;
            if let Err(error) = platform.complete_login(&mut tokens).await {
                pending.kind = PendingKind::BrowserComplete {
                    tokens,
                    identity: None,
                };
                self.reinsert(id.to_owned(), pending).await?;
                return Err(safe_error(error));
            }
            let identity = match platform.account_identity(&tokens).await {
                Ok(identity) => identity,
                Err(error) => {
                    self.reinsert(id.to_owned(), pending).await?;
                    return Err(safe_error(error));
                }
            };
            pending.kind = PendingKind::BrowserComplete {
                tokens: tokens.clone(),
                identity: Some(identity.clone()),
            };
            pending.busy = false;
            self.reinsert(id.to_owned(), pending).await?;
            return Ok((tokens, identity));
        }
        let (state, pkce, secret, callback) = match pending.kind {
            PendingKind::Browser {
                state,
                pkce,
                secret,
                listener,
            } => {
                let slot = self.manual.lock().await.get(id).cloned();
                let callback: Callback = match slot {
                    Some(slot) => {
                        let notified = slot.notify.notified();
                        tokio::select! {
                            result = listener.await_callback(&state, pending.platform.label(), SESSION_TTL) => {
                                match result {
                                    Ok(callback) => callback,
                                    Err(error) => return Err(safe_error(error)),
                                }
                            }
                            _ = notified => {
                                let pasted = slot.callback.lock().await.take();
                                pasted.ok_or_else(|| {
                                    "the pasted redirect could not be read".to_string()
                                })?
                            }
                        }
                    }
                    None => listener
                        .await_callback(&state, pending.platform.label(), SESSION_TTL)
                        .await
                        .map_err(safe_error)?,
                };
                (state, pkce, secret, callback)
            }
            PendingKind::Paste {
                state,
                pkce,
                secret,
            } => {
                let slot = self.manual.lock().await.get(id).cloned().ok_or_else(|| {
                    "this sign-in is no longer waiting for a pasted code (it may have finished or \
                     expired); start it again"
                        .to_string()
                })?;
                let notified = slot.notify.notified();
                let parked = slot.callback.lock().await.take();
                let callback = match parked {
                    Some(callback) => callback,
                    None => {
                        tokio::time::timeout(SESSION_TTL, notified)
                            .await
                            .map_err(|_| {
                                "the sign-in expired before a code was pasted".to_string()
                            })?;
                        let pasted = slot.callback.lock().await.take();
                        pasted.ok_or_else(|| "the pasted code could not be read".to_string())?
                    }
                };
                (state, pkce, secret, callback)
            }
            _ => return Err("OAuth session is not waiting for a redirect".into()),
        };
        let tokens = match pending
            .platform
            .exchange_code_with_secret(
                &callback.code,
                &state,
                pkce.as_ref(),
                callback.port,
                secret.as_deref(),
            )
            .await
        {
            Ok(tokens) => tokens,
            Err(error) => {
                return Err(safe_error(error));
            }
        };
        let mut tokens = tokens;
        if let Err(error) = pending.platform.complete_login(&mut tokens).await {
            pending.kind = PendingKind::BrowserComplete {
                tokens,
                identity: None,
            };
            self.reinsert(id.to_owned(), pending).await?;
            return Err(safe_error(error));
        }
        let identity = match pending.platform.account_identity(&tokens).await {
            Ok(identity) => identity,
            Err(error) => {
                pending.kind = PendingKind::BrowserComplete {
                    tokens,
                    identity: None,
                };
                self.reinsert(id.to_owned(), pending).await?;
                return Err(safe_error(error));
            }
        };
        pending.kind = PendingKind::BrowserComplete {
            tokens: tokens.clone(),
            identity: Some(identity.clone()),
        };
        self.reinsert(id.to_owned(), pending).await?;
        Ok((tokens, identity))
    }

    pub async fn poll_device(&self, id: &str, provider_id: &str) -> Result<PollResult, String> {
        self.poll(id, provider_id, false).await
    }

    pub async fn poll_screen(&self, id: &str, provider_id: &str) -> Result<PollResult, String> {
        self.poll(id, provider_id, true).await
    }

    async fn poll(&self, id: &str, provider_id: &str, screen: bool) -> Result<PollResult, String> {
        let (pending, _release) = self.take(id, provider_id).await?;
        let stop = pending.stop.clone();
        let result = run_operation(&stop, pending.expires, self.poll_inner(id, pending, screen)).await;
        let mut sessions = self.sessions.lock().await;
        if sessions
            .get(id)
            .is_some_and(|entry| entry.busy && Arc::ptr_eq(&entry.stop, &stop))
        {
            sessions.remove(id);
        }
        result
    }

    async fn poll_inner(
        &self,
        id: &str,
        mut pending: Pending,
        screen: bool,
    ) -> Result<PollResult, String> {
        let cached_tokens = match (&pending.kind, screen) {
            (PendingKind::Device { result, .. }, false) => result.clone(),
            (PendingKind::Screen { result, .. }, true) => result.clone(),
            _ => {
                self.reinsert(id.to_owned(), pending).await?;
                return Err(if screen {
                    "OAuth session is not a browser-completion login"
                } else {
                    "OAuth session is not a device flow"
                }
                .into());
            }
        };
        if let Some(tokens) = cached_tokens {
            let identity = match pending.platform.account_identity(&tokens).await {
                Ok(identity) => identity,
                Err(error) => {
                    self.reinsert(id.to_owned(), pending).await?;
                    return Err(safe_error(error));
                }
            };
            self.reinsert(id.to_owned(), pending).await?;
            return Ok(PollResult::Complete { tokens, identity });
        }
        let now = tokio::time::Instant::now();
        if let Some(last) = pending.last_polled {
            if now < last + pending.interval {
                let wait = (last + pending.interval - now).as_secs().max(1);
                self.reinsert(id.to_owned(), pending).await?;
                return Ok(PollResult::Pending {
                    retry_after_seconds: wait,
                });
            }
        }
        pending.last_polled = Some(now);
        if screen {
            pending.interval = grow_screen_interval(pending.interval);
        }
        let outcome = match &pending.kind {
            PendingKind::Device {
                authorization,
                secret,
                ..
            } => {
                pending
                    .platform
                    .device_poll_with_secret(authorization, secret.as_deref())
                    .await
            }
            PendingKind::Screen { login, .. } => pending.platform.screen_login_poll(login).await,
            _ => unreachable!(),
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                self.reinsert(id.to_owned(), pending).await?;
                return Err(safe_error(error));
            }
        };
        let adjust = |d: Duration| if screen { grow_screen_interval(d) } else { d };
        match outcome {
            DevicePoll::Pending => {
                let retry_after_seconds = pending.interval.as_secs();
                self.reinsert(id.to_owned(), pending).await?;
                Ok(PollResult::Pending {
                    retry_after_seconds,
                })
            }
            DevicePoll::SlowDown => {
                pending.interval = adjust(pending.interval.saturating_add(Duration::from_secs(5)));
                pending.last_polled = Some(tokio::time::Instant::now());
                let interval_seconds = pending.interval.as_secs();
                self.reinsert(id.to_owned(), pending).await?;
                Ok(PollResult::SlowDown { interval_seconds })
            }
            DevicePoll::Waiting {
                interval_seconds,
                slow_down,
            } => {
                let requested = Duration::from_secs(interval_seconds.max(1));
                pending.interval = adjust(if slow_down {
                    pending
                        .interval
                        .saturating_add(Duration::from_secs(5))
                        .max(requested)
                } else {
                    requested
                });
                pending.last_polled = Some(tokio::time::Instant::now());
                let interval_seconds = pending.interval.as_secs();
                self.reinsert(id.to_owned(), pending).await?;
                if slow_down {
                    Ok(PollResult::SlowDown { interval_seconds })
                } else {
                    Ok(PollResult::Pending {
                        retry_after_seconds: interval_seconds,
                    })
                }
            }
            DevicePoll::Success(tokens) => {
                let identity = match pending.platform.account_identity(&tokens).await {
                    Ok(identity) => identity,
                    Err(error) => {
                        match &mut pending.kind {
                            PendingKind::Device { result, .. }
                            | PendingKind::Screen { result, .. } => *result = Some(tokens),
                            _ => {}
                        }
                        self.reinsert(id.to_owned(), pending).await?;
                        return Err(safe_error(error));
                    }
                };
                match &mut pending.kind {
                    PendingKind::Device { result, .. } | PendingKind::Screen { result, .. } => {
                        *result = Some(tokens.clone());
                    }
                    _ => {}
                }
                self.reinsert(id.to_owned(), pending).await?;
                Ok(PollResult::Complete { tokens, identity })
            }
            DevicePoll::ExpiredToken => Ok(PollResult::Failed {
                message: if screen {
                    "the login page expired; start again"
                } else {
                    "device authorization expired; start again"
                }
                .into(),
            }),
            DevicePoll::AccessDenied => Ok(PollResult::Failed {
                message: "authorization was denied".into(),
            }),
            DevicePoll::Failed { message } => {
                self.reinsert(id.to_owned(), pending).await?;
                Ok(PollResult::Failed {
                    message: message.chars().take(240).collect(),
                })
            }
        }
    }

    pub async fn commit<T: Send + 'static, E: Send + 'static>(
        &self,
        id: &str,
        provider_id: &str,
        write: impl std::future::Future<Output = Result<T, E>> + Send + 'static,
    ) -> Result<Result<T, E>, String> {
        {
            let mut sessions = self.sessions.lock().await;
            let pending = sessions
                .get_mut(id)
                .filter(|pending| {
                    pending.provider_id == provider_id && !pending.busy && pending.has_grant()
                })
                .ok_or("OAuth session not found or already in progress")?;
            pending.busy = true;
        }
        let sessions = self.clone();
        let id = id.to_owned();
        tokio::spawn(async move {
            let result = write.await;
            let mut map = sessions.sessions.lock().await;
            if result.is_ok() {
                map.remove(&id);
                sessions.status.lock().await.remove(&id);
            } else if let Some(pending) = map.get_mut(&id) {
                pending.busy = false;
            }
            result
        })
        .await
        .map_err(|_| "OAuth credential save task failed".to_owned())
    }

    async fn take(
        &self,
        id: &str,
        provider_id: &str,
    ) -> Result<(Pending, oneshot::Sender<()>), String> {
        let mut sessions = self.sessions.lock().await;
        let pending = sessions
            .get_mut(id)
            .ok_or_else(|| "OAuth session not found or expired".to_string())?;
        if pending.committing() {
            return Err("OAuth session operation already in progress".into());
        }
        if pending.expires <= tokio::time::Instant::now() {
            sessions.remove(id);
            return Err("OAuth session expired".into());
        }
        if pending.provider_id != provider_id {
            return Err("OAuth session belongs to a different provider".into());
        }
        if pending.busy {
            return Err("OAuth session operation already in progress".into());
        }
        pending.busy = true;
        pending.stop = Arc::new(Notify::new());
        let (release, released) = oneshot::channel();
        Ok((
            Pending {
                platform: pending.platform,
                kind: std::mem::replace(&mut pending.kind, PendingKind::InProgress(released)),
                expires: pending.expires,
                provider_id: pending.provider_id.clone(),
                last_polled: pending.last_polled,
                interval: pending.interval,
                busy: false,
                stop: pending.stop.clone(),
            },
            release,
        ))
    }

    async fn reinsert(&self, id: String, pending: Pending) -> Result<(), String> {
        let mut sessions = self.sessions.lock().await;
        let entry = sessions.get_mut(&id).ok_or("OAuth sign-in was cancelled")?;
        if pending.expires <= tokio::time::Instant::now() {
            return Err("OAuth session expired".into());
        }
        *entry = pending;
        Ok(())
    }
}

async fn run_operation<T>(
    stop: &Notify,
    expires: tokio::time::Instant,
    work: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::select! {
        biased;
        _ = stop.notified() => Err("OAuth sign-in was cancelled".into()),
        result = tokio::time::timeout_at(expires, work) => result
            .map_err(|_| "OAuth sign-in expired; start it again".to_owned())?,
    }
}

impl Default for OAuthSessions {
    fn default() -> Self {
        Self::new()
    }
}

fn grow_screen_interval(interval: Duration) -> Duration {
    interval
        .mul_f32(SCREEN_POLL_GROWTH)
        .min(SCREEN_POLL_MAX)
        .max(SCREEN_POLL_START)
}

fn safe_error(error: impl std::fmt::Display) -> String {
    const CAP: usize = 1000;
    const ELISION: &str = " ... ";
    let message = error.to_string();
    if message.chars().count() <= CAP {
        return message;
    }
    let budget = CAP - ELISION.chars().count();
    let head: String = message.chars().take(budget * 3 / 5).collect();
    let tail: String = message
        .chars()
        .rev()
        .take(budget * 2 / 5)
        .collect::<Vec<char>>()
        .into_iter()
        .rev()
        .collect();
    format!("{head}{ELISION}{tail}")
}
