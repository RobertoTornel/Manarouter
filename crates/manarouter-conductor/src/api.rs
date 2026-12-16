//! # api.rs — the control plane's REST surface
//!
//! Every endpoint the panel (`panel/README.md`, `panel/api.js`) calls, and the contract they
//! imply. Three rules govern this file:
//!
//! 1. **The panel's client is the contract.** `api.js` returns parsed payloads as-is and only
//!    wraps *errors* in `{ "error": { code, message, details } }`. Success responses are therefore
//!    bare documents (`{"providers": [...]}`, or the created object directly) — never a
//!    success-envelope the client would have to unwrap.
//! 2. **A credential never leaves this process.** Passwords arrive only to be verified against an
//!    Argon2 hash; client-key plaintext exists only in the one response that creates it; provider
//!    secrets live in the vault and reach a response only as a `secret_ref` or a fingerprint
//!    (`••••…`). What *is* a redacted placeholder is healed back to its stored value on the way
//!    in, so a GET→PUT round trip through the panel is loss-free.
//! 3. **Validation before bytes, compile before save.** All mutation goes through
//!    [`AppState::commit`] (or [`AppState::commit_with`] for the single waived condition in
//!    [`create_provider`]), and the vault writes performed while assembling an edit are journaled
//!    in a [`VaultTx`] so a rejected edit rolls the vault back — a 400 response must never leave
//!    orphaned or overwritten secrets behind. An *advisory* problem
//!    ([`mr_core::config::is_advisory`]: a provider with no accounts, an account with no credential)
//!    does not refuse an edit — a handler whose edit can introduce one calls
//!    [`AppState::commit_traced`] and returns the advisories in the success document under
//!    `warnings`, which is present only when there is something to say.
//!
//! Traps this crate has already stepped on, recorded so nobody repeats them: axum 0.8 path
//! patterns are `/{id}` and `/{*rest}`, not `/:id` and `/*rest`; `Path` percent-decodes captures,
//! so `..%2f` arrives here as `../`; a `Secure` cookie attribute sent over plain HTTP makes the
//! browser drop the cookie and bricks the panel, so `Secure` is conditional on the request's
//! effective scheme; and a flat serde map would happily absorb a plaintext secret sent under
//! `secret`, which is why every ingress path strips it before parsing.
//!
//! **A fourth job, which is not a control-plane endpoint at all.** The relay's own paths
//! ([`RELAY_ROOT_PATH`] and its `/v1` surface) are registered here purely to answer a caller who
//! reached the *wrong port* with the port to use instead ([`wrong_port`]). The panel and the relay
//! are two processes on two ports, and pointing an OpenAI/Anthropic client at the panel is the
//! single most common first-run mistake; without these routes it fell through to the panel shell,
//! so the client reported a JSON parse error and told the operator nothing. These routes are
//! deliberately outside both the session check and the origin check (see [`guard`]) — the caller
//! has no control-plane authority to protect, and the message discloses only the two loopback
//! ports.

use std::path::Path as FsPath;
use std::time::Duration;

use axum::extract::rejection::{JsonRejection, PathRejection};
use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::header::{self, HeaderMap};
use axum::http::{HeaderValue, Method, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, delete, get, post, put};
use axum::{Json, Router};
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::client::legacy::Client as LegacyClient;
use hyper_util::rt::TokioExecutor;
use mr_core::config::Config;
use mr_core::oauth::{
    login_verification_url_from_text, platform as oauth_platform,
    session::{BindingError, PollResult},
};
use mr_core::secret::{
    account_secret_id, client_key_secret_id, fingerprint, looks_like_a_credential,
};
use mr_core::store::OAuthCredentialRecord;
use mr_core::{
    Account, AccountId, AuthKind, ClientKey, ClientKeyId, Combo, ComboId, Millis, ModelEntry,
    ModelSource, ProviderId,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;

use crate::auth::{
    cookie_value, hash_password, host_is_acceptable, is_remote_exposed, origin_is_acceptable,
    SESSION_COOKIE, SESSION_TTL,
};
use crate::state::{AppState, CommitError, VaultTx};
use crate::{activity_api, gpu_api, lane_kaggle, models_api, quota_api};

/// The path prefix an OpenAI-compatible client is pointed at, and the one it should have used
/// against the relay instead of the control plane. Recorded as a constant so the routes below, the
/// guard's exemption and `serve.rs` all agree on one spelling.
pub const RELAY_ROOT_PATH: &str = "/v1";

/// Whether `path` is a relay path that happens to have arrived on the control port.
///
/// Both the routes below and [`guard`] ask this, so the "wrong port" answer stays reachable from a
/// client that sends no `Origin` header and no session — an OpenAI client has neither to offer.
fn is_relay_path(path: &str) -> bool {
    path == RELAY_ROOT_PATH || path.starts_with("/v1/")
}

/// Answer a client that reached the control port with the port it actually wants.
///
/// This is the single most common first-run mistake: the panel is `20901` and the relay is
/// `20900`, and pointing an OpenAI/Anthropic client at the panel used to fall through to the panel
/// shell, so the client reported a JSON parse error and told the operator nothing about the port.
/// The message discloses only the two loopback ports, so there is nothing here to protect, and the
/// route is deliberately outside both the session check and the origin check.
async fn wrong_port(State(state): State<AppState>) -> Response {
    let config = state.current_config().await;
    let relay = format!("http://{}:{}", config.relay.host, config.relay.port);
    ApiError::not_found(format!(
        "this is the panel port {}; point the client at the relay port {} instead (the OpenAI \
         surface is {relay}/v1 and the Anthropic surface is {relay} with /v1/messages)",
        config.control.port, config.relay.port
    ))
    .into_response()
}

/// Build the control-plane router with its state attached.
///
/// Equivalent to `guarded_router(state).with_state(state)`; kept because it is what the tests
/// drive directly.
pub fn router(state: AppState) -> Router {
    guarded_router(state.clone()).with_state(state)
}

/// Routes + guard layer, state still open (`Router<AppState>`).
///
/// `serve.rs` composes this with the static-panel fallback *before* attaching state, because
/// axum applies `layer` only to routes that already exist: registering the fallback after the
/// layer leaves it unauthenticated (the panel's `index.html` must load before anyone has signed
/// in), while the `/api/{*rest}` catch-all — registered here, inside the guarded set — keeps the
/// JSON error envelope for unknown API paths instead of serving the panel shell.
pub(crate) fn guarded_router(state: AppState) -> Router<AppState> {
    Router::new()
        // --- sessions ---
        .route("/api/health", get(health))
        .route("/api/session", get(session))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/password", post(change_password))
        // --- interactive OAuth ---
        .route("/api/oauth", get(oauth_platforms))
        .route("/api/oauth/{platform}/authorize", post(oauth_authorize))
        .route("/api/oauth/{platform}/device-code", post(oauth_device_code))
        .route("/api/oauth/{platform}/screen", post(oauth_screen_start))
        .route("/api/oauth/{platform}/paste", post(oauth_paste_start))
        .route("/api/oauth/sessions/{id}/poll", post(oauth_poll))
        .route("/api/oauth/sessions/{id}/complete", post(oauth_complete))
        .route(
            "/api/oauth/sessions/{id}/redirect",
            post(oauth_submit_redirect),
        )
        // --- configuration ---
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/config/validate", get(config_validate))
        .route("/api/config/problems", get(config_problems))
        .route("/api/config/fix", post(apply_config_fix))
        .route("/api/config/raw", get(get_config_raw).put(put_config_raw))
        .route("/api/ports", get(get_ports).put(put_ports))
        .route("/api/restart", post(request_restart))
        // --- providers, accounts, models ---
        .route("/api/providers", get(list_providers).post(create_provider))
        .route(
            "/api/providers/{id}",
            put(update_provider).delete(delete_provider),
        )
        .route(
            "/api/account-profiles",
            get(account_profiles).put(save_account_profiles),
        )
        .route(
            "/api/providers/{id}/accounts/{account_id}/assignment",
            put(assign_account),
        )
        .route("/api/providers/{id}/accounts", post(create_account))
        .route(
            "/api/providers/{id}/accounts/{account_id}",
            put(update_account).delete(delete_account),
        )
        .route("/api/providers/{id}/models/sync", post(sync_models))
        .route("/api/providers/{id}/models", post(upsert_model))
        .route("/api/providers/{id}/models/{model}", delete(delete_model))
        // --- combos, aliases, keys ---
        .route("/api/combos", get(list_combos).post(create_combo))
        .route("/api/combos/{id}", put(update_combo).delete(delete_combo))
        .route("/api/aliases", get(list_aliases).post(create_alias))
        .route("/api/aliases/{name}", delete(delete_alias))
        .route("/api/keys", get(list_keys).post(create_key))
        .route("/api/keys/{id}", put(update_key).delete(delete_key))
        .route("/api/keys/{id}/rotate", post(rotate_key))
        .route("/api/keys/{id}/regenerate", post(rotate_key))
        // --- documentation ---
        .route("/api/docs", get(list_docs))
        .route("/api/docs/{*name}", get(get_doc))
        // --- module-owned route groups ---
        //
        // Merged here, ahead of the catch-all, so each of these files owns its own routes and the
        // shared table below does not have to be edited for every new endpoint.
        .merge(quota_api::routes())
        .merge(models_api::routes())
        .merge(activity_api::routes())
        .merge(gpu_api::routes())
        .merge(lane_kaggle::routes())
        // The Colab lane reads its OAuth grant from the vault, so it needs the resolver wired to
        // the running state's vault. Built with ColabState::new() it has no credential source and
        // reports "needs_oauth" forever, no matter what the operator stores.
        .merge(crate::colab_api::routes(
            crate::colab_api::ColabState::with_vault_resolver(state.vault.clone()).with_login(
                std::sync::Arc::new(state.oauth_sessions.clone()),
                state.vault.clone(),
            ),
        ))
        // --- a client pointed at the wrong port gets told which one to use ---
        //
        // Registered before the `/api/{*rest}` catch-all, and before the panel's static fallback
        // in `serve.rs`, so the answer is JSON naming the port rather than an HTML shell.
        .route(RELAY_ROOT_PATH, any(wrong_port))
        .route("/v1/{*rest}", any(wrong_port))
        // --- unknown API paths keep the JSON envelope ---
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
}

// ---------------------------------------------------------------------------
// Request guard
// ---------------------------------------------------------------------------

/// Order matters: source first, origin second, authentication third.
///
/// Refusing an untrusted caller *before* anything else means an external probe learns nothing
/// about the panel — not whether it exists, not whether a session cookie is valid, nothing — just
/// a 403 with a constant body.
/// Paths that stay writable while the panel is degraded.
///
/// The degraded lock exists to stop a save that would replace the operator's file with the
/// defaults. These two are the ways *out* of that state, so locking them would trap the operator:
/// `POST /api/config/fix` performs a text substitution on the file and re-reads it, and
/// `POST /api/restart` is how a hand edit is picked up.
fn exempt_from_degraded_lock(path: &str) -> bool {
    path == "/api/config/fix"
        || path == "/api/restart"
        || path == "/api/login"
        || path == "/api/logout"
}

async fn guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
    // `ConnectInfo` is only present when the server wraps the service with
    // `into_make_service_with_connect_info` (production). Tests drive the router directly, so
    // it is absent there — treat that as local and skip the check.
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    if let Some(peer) = peer {
        if !is_trusted_control_peer(peer) {
            return ApiError::forbidden(
                "control_rejected",
                "this control plane only accepts loopback and tailnet callers",
            )
            .into_response();
        }
    }

    let method = req.method().clone();
    let path = req.uri().path().to_owned();

    if path.starts_with("/api") && !is_relay_path(&path) {
        let request_host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok());
        let bind_host = state.auth.read().await.bind_host.clone();
        if !host_is_acceptable(request_host, &bind_host, peer.is_some()) {
            return ApiError::forbidden(
                "host_rejected",
                "this request carried an unrecognised Host header",
            )
            .into_response();
        }
    }

    // --- the degraded-configuration lock. ---
    //
    // A panel that started with an unloadable configuration holds the *defaults* in memory, not
    // the operator's document: the real file never parsed, so there is nothing to have loaded.
    // Letting an ordinary save through in that state does not edit the configuration, it replaces
    // it — a PUT of the panel's idea of the config wrote an empty provider list over a real one
    // (measured: providers 60 to 0). Every wholesale writer is therefore refused while degraded,
    // and the two recovery paths are exempt: the fix endpoint, which edits the file as text and
    // re-reads it, and the restart endpoint, which is how the operator picks up a hand edit.
    //
    // Reads stay open, because the whole point of starting degraded is to let the panel show what
    // is wrong.
    if state.startup_error().is_some()
        && matches!(
            method,
            Method::POST | Method::PUT | Method::DELETE | Method::PATCH
        )
        && path.starts_with("/api")
        && !is_relay_path(&path)
        && !exempt_from_degraded_lock(&path)
    {
        return ApiError::new(
            StatusCode::LOCKED,
            "config_locked",
            "this panel started with a configuration that would not load, so it is holding the \
             defaults rather than your file; saving now would overwrite your configuration with \
             an empty one. Apply a suggested fix, edit the file by hand, or restart the control \
             plane once the file is valid.",
        )
        .into_response();
    }

    if matches!(
        method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    ) && !is_relay_path(&path)
    {
        let headers = req.headers();
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
        // The port the browser would have had to match: the one in this request's Host header,
        // falling back to the port this process is actually bound to.
        let port = host_port(headers).unwrap_or_else(|| state.running_control_port());
        let request_host = headers.get(header::HOST).and_then(|v| v.to_str().ok());
        if !origin_is_acceptable(origin, referer, request_host, port) {
            return ApiError::forbidden(
                "origin_rejected",
                "this request came from another origin; the control plane only accepts \
                 same-origin or loopback requests",
            )
            .into_response();
        }
    }

    if path.starts_with("/api") && !exempt_from_auth(&method, &path) {
        let token = req
            .headers()
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| cookie_value(v, SESSION_COOKIE));
        if !state.auth.read().await.permits(token) {
            return ApiError::unauthorized("a session is required; sign in first").into_response();
        }
    }

    // Adopt any configuration another process wrote, before the handler reads it.
    //
    // This is here, in the one place every routed API request passes through, rather than in each
    // read handler: a handler that forgot the call would serve a stale view, and the whole content
    // of this bug was a view that was stale without saying so. `mr migrate omniroute`, `mr account
    // add` and `mr provider add` write the same file this process is serving from, so without this
    // an imported provider is invisible in the panel until the process is restarted — the data was
    // never missing, only the reader was.
    //
    // Scoped to read methods deliberately. A reload under a `POST`/`PUT` would put a disk read and
    // a possible snapshot compile in front of every write, and a write already begins by taking the
    // configuration it intends to modify — assembling a change on top of one made elsewhere is a
    // merge, which is not something to do implicitly.
    //
    // Cost: one `stat` on the common path, and a parse only when the file actually changed. The
    // method returns immediately when nothing moved, which is the overwhelming majority of reads.
    if method == Method::GET {
        state.reload_from_disk().await;
    }

    next.run(req).await
}

/// The endpoints reachable without a session: the health probe (the panel shell polls it before
/// anyone has signed in), the session lookup itself, and the two session lifecycle calls. Login
/// still passes the origin check above — a cross-site login attempt is refused all the same.
fn exempt_from_auth(method: &Method, path: &str) -> bool {
    (method == Method::GET && (path == "/api/health" || path == "/api/session"))
        || (method == Method::POST && (path == "/api/login" || path == "/api/logout"))
}

/// The port from a `Host` header (`127.0.0.1:20901` → `20901`), `None` when absent or portless.
fn host_port(headers: &HeaderMap) -> Option<u16> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let authority: axum::http::uri::Authority = host.parse().ok()?;
    authority.port_u16()
}

/// Whether a control-plane caller is allowed to reach the panel/API.
///
/// Binding `0.0.0.0` is what makes both `localhost` and the tailnet address reach the same
/// listener, so the bind address alone can no longer be the trust boundary. This is:
///
/// * loopback — `127.0.0.0/8`, `::1`, and IPv4-mapped IPv6 loopback;
/// * the Tailscale/CGNAT range `100.64.0.0/10` — `100.104.1.69` (`pc.nutria-ordinal.ts.net`)
///   lives here, so the tailnet is trusted.
///
/// Everything else (a random host on the LAN, anything routed from the internet) is refused
/// before the origin check ever runs.
fn is_trusted_control_peer(peer: SocketAddr) -> bool {
    let ip = peer.ip();
    if ip.is_loopback() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => {
            // 100.64.0.0/10: 100.64.0.0–100.127.255.255
            let octets = v4.octets();
            octets[0] == 100 && octets[1] >= 64 && octets[1] <= 127
        }
        std::net::IpAddr::V6(_) => false,
    }
}

/// The JSON 404 for unknown API paths: the `/api/{*rest}` catch-all in [`guarded_router`] serves
/// this, and `serve.rs`'s static fallback uses it as its belt — an API path must never fall
/// through to the panel's `index.html`.
pub fn api_not_found_response() -> Response {
    ApiError::not_found("no such control-plane endpoint").into_response()
}

/// The one handler behind the `/api/{*rest}` catch-all.
async fn api_not_found() -> Response {
    api_not_found_response()
}

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// The response shape for every failure: `{"error": {"code", "message", "details": [...]}}`,
/// exactly what `panel/api.js` parses. `details` carries the full list of validation problems —
/// the panel renders every entry, so partial information would become a partial UI.
/// Derived so `tracing::warn!(error = ?err, …)` and `std::error::Error` both work; the response
/// body keeps its dedicated envelope ([`error_body`]).
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
    details: Vec<Value>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // One line, envelope-shaped, so a log of a refused background call reads like the
        // response a client would have received.
        write!(
            f,
            "{} {}: {}",
            self.status.as_u16(),
            self.code,
            self.message
        )
    }
}

impl std::error::Error for ApiError {}

pub type ApiResult<T> = Result<T, ApiError>;

/// The conductor's one error envelope: `{"error": {"code", "message", "details"}}`.
///
/// `panel/api.js` reads `payload.error.code` and `payload.error.message`. When `error` is a bare
/// string those reads yield `undefined`, the code degrades to `http-<status>`, and the operator is
/// shown "Request failed (502)." with the reason discarded — a real fault rendered invisible.
///
/// Every error path in the conductor builds its body here rather than with an ad-hoc `json!({...})`,
/// so the shape cannot drift one module at a time. `details` is a list of machine-readable entries;
/// a caller with nothing structured to add passes `Vec::new()`.
pub(crate) fn error_body(code: &str, message: impl Into<String>, details: Vec<Value>) -> Value {
    let message = message.into();
    json!({ "error": { "code": code, "message": message, "details": details } })
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = error_body(&self.code, self.message, self.details);
        (self.status, Json(body)).into_response()
    }
}

impl ApiError {
    fn new(status: StatusCode, code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
            details: Vec::new(),
        }
    }

    /// Attach a machine-readable list to an error. `pub(crate)` because `gpu_api` reports a
    /// deployment's per-field problems this way rather than flattening them into one sentence.
    pub(crate) fn with_details(mut self, details: Vec<Value>) -> Self {
        self.details = details;
        self
    }

    /// 400 for anything the *request* got wrong: unparseable JSON, a port that cannot work, a
    /// configuration `validate()` refuses.
    pub(crate) fn bad(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    /// 409 for a create whose id is already taken. `pub(crate)` because `gpu_api` creates rental
    /// accounts and providers under ids the operator chooses.
    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "already_exists", message)
    }

    /// 500 for anything *we* failed at: the vault would not write, the config would not save.
    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

    /// 502/504 for an upstream that refused or never answered during model discovery.
    pub(crate) fn bad_gateway(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_GATEWAY, "oauth_error", message)
    }

    pub(crate) fn upstream(status: StatusCode, message: impl Into<String>) -> Self {
        Self::new(status, "upstream", message)
    }
}

impl From<CommitError> for ApiError {
    fn from(err: CommitError) -> Self {
        match &err {
            // `Validation` covers both `Config::validate` problems and a snapshot that refused to
            // compile — the operator fixes them the same way, and nothing was written either way.
            CommitError::Validation(_) => {
                ApiError::bad("validation_failed", err.message()).with_details(err.details())
            }
            // The message is already path-free; the operator-facing detail was logged by the
            // commit path, where the path is useful and the response body is not.
            CommitError::Save(_) => ApiError {
                status: axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                code: "save_failed".to_owned(),
                message:
                    "the configuration could not be saved; the previous one is still in effect"
                        .to_owned(),
                details: Vec::new(),
            },
            CommitError::SnapshotWrite(_) => ApiError::internal(err.message()),
        }
    }
}

/// Body extractor producing the raw JSON value.
///
/// A custom type (rather than `Json<Value>` in every signature) exists to keep rejections inside
/// the error envelope: axum's default JSON rejection would answer with its own plain-text 415/400
/// shape, which the panel cannot parse.
pub struct JsonBody(pub Value);

impl<S> axum::extract::FromRequest<S> for JsonBody
where
    S: Send + Sync,
    Json<Value>: axum::extract::FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<Value>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            Err(rejection) => Err(ApiError::bad("invalid_json", rejection.to_string())),
        }
    }
}

/// A typed JSON body whose rejections stay inside the error envelope.
///
/// `Json<T>` for a concrete `T` is the obvious way to read a body, and it is what axum makes easy
/// — but its rejection is answered by axum itself, in its own plain-text shape. A caller that has
/// been promised `{"error": {"code", "message", "details"}}` on every failure then gets a sentence
/// it cannot parse, and a panel shows "unexpected token" instead of "missing field `account`".
///
/// This wrapper adds nothing to the successful path: the body is deserialised exactly as `Json<T>`
/// would, and only the rejections are translated. It exists because `JsonBody` does the same for
/// `Value` bodies and a typed route cannot use that one.
pub struct TypedJson<T>(pub T);

impl<S, T> axum::extract::FromRequest<S> for TypedJson<T>
where
    S: Send + Sync,
    T: serde::de::DeserializeOwned,
    Json<T>: axum::extract::FromRequest<S, Rejection = JsonRejection>,
{
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(Self(value)),
            // The rejection's own wording is already the most useful sentence available ("missing
            // field `account` at line 1 column 2"), so it is passed through rather than replaced.
            Err(rejection) => Err(ApiError::bad("invalid_json", rejection.to_string())),
        }
    }
}

// ---------------------------------------------------------------------------
// Small shared helpers
// ---------------------------------------------------------------------------

/// The body must be a JSON object — every endpoint here takes one.
pub(crate) fn object_body(body: Value, what: &str) -> ApiResult<Map<String, Value>> {
    match body {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::bad(
            "invalid_body",
            format!("the {what} body must be a JSON object"),
        )),
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The first seven characters of a client key, stored so the panel can tell two keys apart
/// without holding either of them.
fn key_prefix(plaintext: &str) -> String {
    plaintext.chars().take(7).collect()
}

/// Mint a client key: `mr-` + 40 lowercase hex characters (25 random bytes).
///
/// The `mr-` prefix and the SHA-256 hash format are cross-crate assumptions: this repository has
/// no relay-side verifier yet, so if the relay later standardises a different format, generation
/// and `key_hash` derivation are the two places to change.
fn generate_client_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 25];
    rand::thread_rng().fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("mr-{hex}")
}

/// A header name that makes its value credential-shaped, regardless of the value itself.
fn header_looks_secret(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    [
        "authorization",
        "auth",
        "api-key",
        "api_key",
        "apikey",
        "token",
        "secret",
        "password",
        "credential",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Redact credential-shaped values from a provider's `headers` map, in place.
///
/// Round trips stay loss-free because [`heal_provider_headers`] restores any value that comes
/// back byte-identical to a fingerprint of what is stored.
fn redact_headers(headers: &mut Map<String, Value>) {
    for (name, value) in headers.iter_mut() {
        let Some(text) = value.as_str() else { continue };
        if header_looks_secret(name) || looks_like_a_credential(text) {
            *value = Value::String(fingerprint(text));
        }
    }
}

/// The whole configuration as the panel may see it: password hash removed, client-key hashes
/// removed, credential-shaped provider headers fingerprinted. Everything else is the stored
/// document.
fn redact_config(config: &Config) -> ApiResult<Value> {
    let mut value = serde_json::to_value(config).map_err(|e| {
        ApiError::internal(format!("the configuration could not be serialised: {e}"))
    })?;
    let Some(obj) = value.as_object_mut() else {
        return Err(ApiError::internal(
            "the configuration did not serialise as a JSON object",
        ));
    };
    // An absent `password_hash` reads as "no password"; `heal_control` puts the stored value
    // back on the way in so a panel save cannot silently delete it.
    if let Some(control) = obj.get_mut("control").and_then(Value::as_object_mut) {
        control.remove("password_hash");
    }
    if let Some(keys) = obj.get_mut("client_keys").and_then(Value::as_array_mut) {
        for key in keys.iter_mut() {
            if let Some(key) = key.as_object_mut() {
                key.remove("key_hash");
            }
        }
    }
    if let Some(providers) = obj.get_mut("providers").and_then(Value::as_array_mut) {
        for provider in providers.iter_mut() {
            if let Some(headers) = provider.get_mut("headers").and_then(Value::as_object_mut) {
                redact_headers(headers);
            }
        }
    }
    Ok(value)
}

/// One provider as responses show it (its headers redacted the same way as in the config view).
///
/// The model entries carry two derived fields the panel's level pickers read:
/// `dialect_reasoning_levels` (what this provider's dialect can send) and
/// `effective_reasoning_levels` (what the compiler will actually offer for the model). Both come
/// from `mr-core`, so the panel cannot offer a tier the validator would refuse or the compiler
/// would lower. `ModelEntry` has no `flatten` catch-all, so a panel that echoes these fields back
/// on a save has them ignored rather than persisted as configuration.
fn provider_view(
    provider: &mr_core::Provider,
    default_reasoning_level: mr_core::dialect::ReasoningLevel,
) -> ApiResult<Value> {
    let mut value = serde_json::to_value(provider)
        .map_err(|e| ApiError::internal(format!("the provider could not be serialised: {e}")))?;
    if let Some(headers) = value.get_mut("headers").and_then(Value::as_object_mut) {
        redact_headers(headers);
    }
    let dialect_levels: Vec<&str> = provider
        .dialect_reasoning_levels()
        .iter()
        .map(|level| level.as_str())
        .collect();
    if let Some(models) = value.get_mut("models").and_then(Value::as_array_mut) {
        for entry in models.iter_mut() {
            let Some(model) = entry
                .get("id")
                .and_then(Value::as_str)
                .and_then(|id| provider.models.iter().find(|m| m.id == id))
            else {
                continue;
            };
            let effective = provider.effective_reasoning_levels(model);
            let levels: Vec<&str> = effective.iter().map(|level| level.as_str()).collect();
            // Same fallback the compiler applies: the configured default when the model offers it,
            // otherwise its highest level, and `none` when it offers no levels at all.
            let configured = model.default_level(default_reasoning_level);
            let default = if effective.contains(&configured) {
                configured.as_str()
            } else {
                effective
                    .last()
                    .map(|level| level.as_str())
                    .unwrap_or("none")
            };
            if let Some(object) = entry.as_object_mut() {
                object.insert("dialect_reasoning_levels".into(), json!(dialect_levels));
                object.insert("effective_reasoning_levels".into(), json!(levels));
                object.insert("effective_default_reasoning_level".into(), json!(default));
            }
        }
    }
    Ok(value)
}

/// One client key as responses show it: `key_hash` stripped, `prefix` kept.
fn key_view(key: &ClientKey) -> ApiResult<Value> {
    let mut value = serde_json::to_value(key)
        .map_err(|e| ApiError::internal(format!("the client key could not be serialised: {e}")))?;
    if let Some(obj) = value.as_object_mut() {
        obj.remove("key_hash");
    }
    Ok(value)
}

fn ports_view(
    config: &Config,
    relay_running: u16,
    control_running: u16,
    restart_pending: bool,
) -> Value {
    json!({
        "relay": {
            "host": &config.relay.host,
            "port": config.relay.port,
            "running_port": relay_running,
        },
        "control": {
            "host": &config.control.host,
            "port": config.control.port,
            "running_port": control_running,
        },
        // The panel banner reads this to say "applies on next restart" instead of pretending the
        // listeners moved: the control plane could rebind itself, the relay is another process.
        "applies_on": "next_restart",
        "restart_pending": restart_pending,
    })
}

fn text_response(status: StatusCode, content_type: &'static str, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
}

// ---------------------------------------------------------------------------
// Cookies and session material
// ---------------------------------------------------------------------------

/// The session cookie.
///
/// `Secure` is added **only** when the request actually arrived over HTTPS (directly or via a
/// terminating proxy's `X-Forwarded-Proto`). Setting `Secure` on plain HTTP — which is how a
/// loopback panel is served — makes the browser discard the cookie, and the panel then 401-loops
/// forever with a password that is perfectly correct.
fn session_cookie(token: &str, secure: bool) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={}",
        SESSION_TTL.as_secs()
    );
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// The same cookie with `Max-Age=0`, which makes the browser delete it.
fn clear_cookie(secure: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

/// Marker extension inserted by `serve_tls` so session cookies carry `Secure` on direct TLS.
#[derive(Clone, Copy, Debug)]
pub(crate) struct DirectTls;

/// Whether this request should be treated as HTTPS for cookie purposes.
fn request_is_https(headers: &HeaderMap, uri: &Uri, direct_tls: bool) -> bool {
    let forwarded = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .map(|v| v.eq_ignore_ascii_case("https"))
        .unwrap_or(false);
    direct_tls || forwarded || uri.scheme_str() == Some("https")
}

fn append_cookie(response: &mut Response, cookie: &str) -> ApiResult<()> {
    let value = HeaderValue::from_str(cookie)
        .map_err(|e| ApiError::internal(format!("the session cookie could not be built: {e}")))?;
    response.headers_mut().append(header::SET_COOKIE, value);
    Ok(())
}

/// The session token from a request's `Cookie` header, if it carries one.
fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| cookie_value(v, SESSION_COOKIE))
        .map(str::to_owned)
}

// ---------------------------------------------------------------------------
// Ingress healing: keep round trips loss-free and secrets out of the config file
// ----------------------------------------------------------------

/// Restore the control password the GET view removed, and the format version a hand-edit may
/// have dropped.
///
/// An *absent* `password_hash` means "the panel redacted it" — the stored value is reinstated. An
/// explicit `null` means "the operator is clearing the password" and is honoured (subject to the
/// remote-bind policy check after parsing). Without this distinction every panel save would
/// delete the password it just used to authenticate with.
fn heal_control(obj: &mut Map<String, Value>, current: &Config) {
    if let Some(control) = obj.get_mut("control").and_then(Value::as_object_mut) {
        if !control.contains_key("password_hash") {
            match &current.control.password_hash {
                Some(hash) => {
                    control.insert("password_hash".to_owned(), Value::String(hash.clone()));
                }
                None => {
                    control.remove("password_hash");
                }
            }
        }
    }
    if !obj.contains_key("format_version") {
        obj.insert(
            "format_version".to_owned(),
            Value::from(current.format_version),
        );
    }
}

/// Restore a redacted provider-header placeholder (a fingerprint) to the value it stands for.
///
/// The GET view replaced credential-shaped header values with `fingerprint(stored)`; if the panel
/// sends that placeholder back unchanged, we know it means "the stored value". A hand-edit that
/// changes the placeholder is kept as written.
fn heal_provider_headers(provider: &mut Value, current: &mr_core::Provider) {
    let Some(headers) = provider.get_mut("headers").and_then(Value::as_object_mut) else {
        return;
    };
    for (name, stored) in &current.headers {
        if let Some(value) = headers.get_mut(name) {
            if value.as_str() == Some(fingerprint(stored).as_str()) {
                *value = Value::String(stored.clone());
            }
        }
    }
}

/// Store a plaintext account secret arriving in a request body, replacing it with `secret_ref`.
///
/// `null`, absent and empty `secret` all mean "the stored secret stays as it is" — that is how
/// the panel edits an account's label without re-sending its key. The write is journaled in `tx`,
/// so a later validation failure restores the previous secret (or removes this one).
async fn extract_account_secret(
    state: &AppState,
    tx: &mut VaultTx,
    account: &mut Value,
    provider_id: &str,
) -> ApiResult<()> {
    let Some(account) = account.as_object_mut() else {
        return Err(ApiError::bad(
            "invalid_body",
            "an account must be a JSON object",
        ));
    };
    // Account ids are server-generated (the panel's add-account form sends none). A client may
    // supply one, but an id is only filled in when absent — never overwritten.
    if account
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        account.insert("id".to_owned(), json!(AccountId::generate().to_string()));
    }
    let account_id = account
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let Some(secret) = account.remove("secret") else {
        return Ok(());
    };
    if secret.is_null() {
        return Ok(());
    }
    let Some(secret) = secret.as_str() else {
        return Err(ApiError::bad(
            "invalid_secret",
            "an account's `secret` must be a string or null",
        ));
    };
    if secret.is_empty() {
        return Ok(());
    }
    let vault_id = account_secret_id(provider_id, &account_id);
    state
        .tx_put(tx, &vault_id, secret)
        .await
        .map_err(ApiError::internal)?;
    account.insert("secret_ref".to_owned(), Value::String(vault_id));
    Ok(())
}

/// Heal + extract + parse for one client-key entry of a configuration body.
///
/// Never persists plaintext: a supplied `key` is hashed (or verified against the stored hash) and
/// dropped; a `key_hash` the GET view redacted is restored from the current configuration. A key
/// with neither hash nor plaintext is refused — creating a key is `POST /api/keys`, the only
/// place plaintext is ever *returned*.
async fn prepare_client_key(key: &mut Value, current: &[ClientKey]) -> ApiResult<()> {
    let Some(entry) = key.as_object_mut() else {
        return Err(ApiError::bad(
            "invalid_body",
            "a client key entry must be a JSON object",
        ));
    };
    if entry
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        entry.insert("id".to_owned(), json!(ClientKeyId::generate().to_string()));
    }
    if entry.get("key_hash").is_some_and(Value::is_null) {
        entry.remove("key_hash");
    }
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    if !entry.contains_key("key_hash") {
        if let Some(stored) = current.iter().find(|k| k.id.as_str() == id) {
            entry.insert(
                "key_hash".to_owned(),
                Value::String(stored.key_hash.clone()),
            );
            if !entry.contains_key("prefix") {
                if let Some(prefix) = &stored.prefix {
                    entry.insert("prefix".to_owned(), Value::String(prefix.clone()));
                }
            }
        }
    }

    // The plaintext, if any, is consumed here and never written to the config file.
    let provided = entry.remove("key").filter(|value| !value.is_null());
    match provided {
        Some(Value::String(plain)) => {
            if plain.is_empty() {
                return Err(ApiError::bad(
                    "invalid_key",
                    format!("client key {id}: `key` must not be empty"),
                ));
            }
            let hash = sha256_hex(&plain);
            match entry.get("key_hash").and_then(Value::as_str) {
                Some(stored) if stored != hash => {
                    return Err(ApiError::bad(
                        "key_mismatch",
                        format!(
                            "client key {id}: the plaintext key provided does not match the \
                             stored hash"
                        ),
                    ));
                }
                Some(_) => {} // matches; the plaintext is discarded
                None => {
                    entry.insert("key_hash".to_owned(), Value::String(hash));
                    if !entry.contains_key("prefix") {
                        entry.insert("prefix".to_owned(), Value::String(key_prefix(&plain)));
                    }
                }
            }
        }
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_key",
                format!("client key {id}: `key` must be a string or null"),
            ));
        }
        None => {
            if !entry.contains_key("key_hash") {
                return Err(ApiError::bad(
                    "missing_key_material",
                    format!(
                        "client key {id}: neither `key_hash` nor `key` was provided. Create \
                         client keys with POST /api/keys — the plaintext is shown exactly once — \
                         or include the plaintext in `key` so its hash can be derived"
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Heal one provider body (header placeholders, account secrets) and parse it.
///
/// `current` is the running configuration: header healing compares against the stored provider
/// with the same id, or does nothing when there is none yet (provider creation).
async fn prepare_provider(
    state: &AppState,
    tx: &mut VaultTx,
    provider: &mut Value,
    current: &Config,
) -> ApiResult<mr_core::Provider> {
    let provider_id = provider
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(provider_id) = provider_id {
        if let Some(stored) = current
            .providers
            .iter()
            .find(|p| p.id.as_str() == provider_id)
        {
            heal_provider_headers(provider, stored);
        }
        if let Some(accounts) = provider.get_mut("accounts").and_then(Value::as_array_mut) {
            for account in accounts.iter_mut() {
                extract_account_secret(state, tx, account, &provider_id).await?;
            }
        }
    }
    serde_json::from_value(provider.clone()).map_err(|e| {
        ApiError::bad(
            "config_parse",
            format!("the provider could not be read: {e}"),
        )
    })
}

/// Refuse a provider whose OAuth login could never start.
///
/// `auth = oauth` is a promise that the panel's Connect button can open a login on some platform
/// and store the credential that comes back. Naming no platform — or one no registered platform
/// answers to — makes that promise empty in a way that reads as a broken router: the provider
/// saves, the drawer offers Connect, and the login request goes to a platform id that does not
/// exist. The panel fills the platform in from its presets now, but the rule belongs here, where
/// every client meets it: a form that forgets, a curl body, a future UI.
fn refuse_unusable_oauth(provider: &mr_core::Provider) -> ApiResult<()> {
    let AuthKind::OAuth { platform } = &provider.auth else {
        return Ok(());
    };
    let platform = platform.trim();
    if platform.is_empty() {
        let known: Vec<&str> = mr_core::oauth::platforms().iter().map(|p| p.id()).collect();
        return Err(ApiError::bad(
            "oauth_platform_missing",
            format!(
                "provider {} authenticates with OAuth but names no platform, so no sign-in can \
                 ever obtain its credential; set auth.platform to one of: {}",
                provider.id,
                known.join(", ")
            ),
        )
        .with_details(vec![json!({
            "field": "auth",
            "message": "Choose the OAuth platform this provider signs in through.",
        })]));
    }
    if mr_core::oauth::platform(platform).is_none() {
        let known: Vec<&str> = mr_core::oauth::platforms().iter().map(|p| p.id()).collect();
        return Err(ApiError::bad(
            "oauth_platform_unknown",
            format!(
                "provider {} names OAuth platform {platform:?}, which this build does not \
                 implement; known platforms: {}",
                provider.id,
                known.join(", ")
            ),
        )
        .with_details(vec![json!({
            "field": "auth",
            "message": format!("Unknown OAuth platform {platform:?}."),
        })]));
    }
    Ok(())
}

/// Heal a whole configuration body and parse it: control password, format version, provider
/// header placeholders, account secrets, client keys — in that order.
///
/// The caller owns the vault journal: any `Err` here means `tx` holds writes that must be rolled
/// back before the response is sent.
async fn prepare_config(
    state: &AppState,
    tx: &mut VaultTx,
    value: &mut Value,
    current: &Config,
) -> ApiResult<Config> {
    let Some(obj) = value.as_object_mut() else {
        return Err(ApiError::bad(
            "invalid_body",
            "the configuration must be a JSON object",
        ));
    };

    // An empty object describes no router at all. Rejecting it here (before any healing) means a
    // stray `PUT {}` can never reach `commit` and rewrite the file — the request that sent
    // nothing gets an error, and the bytes on disk stay exactly as they were.
    if obj.is_empty() {
        return Err(ApiError::bad(
            "invalid_body",
            "the configuration document is empty; send the configuration you want to store (the              panel always sends the whole document)",
        ));
    }

    // Sections the body omits are inherited from the stored configuration rather than reset to
    // defaults. mr-core marks `Config` struct-level `#[serde(default)]`, so a partial document
    // would otherwise silently wipe every section it forgot to mention — a curl user adding one
    // provider must not be able to erase the control password, the key list or the relay port.
    // (A section that *is* present is taken exactly as written; clearing `client_keys` means
    // sending `"client_keys": []`, and dropping `control.password_hash` from a present `control`
    // object still means "remove the password".)
    let stored = serde_json::to_value(current).map_err(|e| {
        ApiError::internal(format!("the running configuration could not be read: {e}"))
    })?;
    if let Some(stored_obj) = stored.as_object() {
        for (key, value) in stored_obj {
            if !obj.contains_key(key) {
                obj.insert(key.clone(), value.clone());
            }
        }
    }

    heal_control(obj, current);

    if let Some(providers) = obj.get_mut("providers").and_then(Value::as_array_mut) {
        for provider in providers.iter_mut() {
            let provider_id = provider
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let Some(provider_id) = provider_id else {
                continue;
            };
            if let Some(stored) = current
                .providers
                .iter()
                .find(|p| p.id.as_str() == provider_id)
            {
                heal_provider_headers(provider, stored);
            }
            if let Some(accounts) = provider.get_mut("accounts").and_then(Value::as_array_mut) {
                for account in accounts.iter_mut() {
                    extract_account_secret(state, tx, account, &provider_id).await?;
                }
            }
        }
    }

    if let Some(proxies) = obj.get_mut("proxies").and_then(Value::as_array_mut) {
        for proxy in proxies {
            let Some(proxy) = proxy.as_object_mut() else {
                continue;
            };
            let Some(password) = proxy.remove("password") else {
                continue;
            };
            if password.is_null() {
                proxy.remove("secret_ref");
                continue;
            }
            let password = password
                .as_str()
                .filter(|password| !password.is_empty())
                .ok_or_else(|| {
                    ApiError::bad(
                        "invalid_proxy_password",
                        "enter a proxy password or leave it unchanged",
                    )
                })?;
            if !proxy
                .get("username")
                .and_then(Value::as_str)
                .is_some_and(|username| !username.trim().is_empty())
            {
                return Err(ApiError::bad(
                    "missing_proxy_username",
                    "enter a username for this proxy password",
                ));
            }
            // A new reference keeps this edit isolated from any existing proxy credentials.
            let reference = format!("proxy/{}", AccountId::generate());
            state
                .tx_put(tx, &reference, password)
                .await
                .map_err(|_| ApiError::internal("could not save proxy password"))?;
            proxy.insert("secret_ref".into(), json!(reference));
        }
    }

    if let Some(keys) = obj.get_mut("client_keys").and_then(Value::as_array_mut) {
        for key in keys.iter_mut() {
            prepare_client_key(key, &current.client_keys).await?;
        }
    }

    let config: Config = serde_json::from_value(value.clone()).map_err(|e| {
        ApiError::bad(
            "config_parse",
            format!("the configuration could not be read: {e}"),
        )
    })?;

    // Mirrors `PanelAuth::resolve`, for a configuration edited into the state startup would
    // refuse: a remotely bound control plane with no password is an unauthenticated
    // administration interface, and the correct answer is still "no".
    if config.control.password_hash.is_none()
        && is_remote_exposed(&config.control.host)
        && !config.control.allow_remote_without_password
    {
        return Err(ApiError::bad(
            "insecure_control_bind",
            "refusing to save a configuration that removes the panel password while the control \
             plane is bound to a non-loopback address; set control.allow_remote_without_password \
             only if you accept that anyone who can reach this port can administer the router",
        ));
    }

    Ok(config)
}

// ---------------------------------------------------------------------------
// Sessions
// ---------------------------------------------------------------------------

async fn health(State(state): State<AppState>) -> Json<Value> {
    if let Some(error) = state.startup_error() {
        return Json(json!({
            "status": "degraded",
            "config_error": error,
            "hint": "This panel started with a configuration error instead of exiting, so you can see what to fix. Edit config.json, then restart the control plane (POST /api/restart or restart the service).",
        }));
    }
    let config = state.config.read().await;
    let snapshot = state.snapshot.current();
    let accounts: usize = config.providers.iter().map(|p| p.accounts.len()).sum();
    Json(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "snapshot": {
            "digest": format!("{:016x}", snapshot.digest()),
            "built_at": snapshot.built_at(),
        },
        "counts": {
            "providers": config.providers.len(),
            "combos": config.combos.len(),
            "aliases": config.aliases.len(),
            "keys": config.client_keys.len(),
            "accounts": accounts,
        },
        "password_set": config.control.password_hash.is_some(),
        "status": "ok",
    }))
}

async fn session(State(state): State<AppState>, headers: HeaderMap) -> Json<Value> {
    let token = session_token(&headers);
    let auth = state.auth.read().await;
    Json(json!({
        "authenticated": auth.permits(token.as_deref()),
        "password_required": auth.password_required(),
    }))
}

async fn login(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    direct_tls: Option<axum::Extension<DirectTls>>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let secure = request_is_https(&headers, &uri, direct_tls.is_some());
    let auth = state.auth.read().await;
    if !auth.password_required() {
        // An open panel (loopback bind, no password): nothing to verify, nothing to issue.
        return Ok(Json(json!({"authenticated": true})).into_response());
    }
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match auth.login(password) {
        Some(token) => {
            let mut response =
                (StatusCode::OK, Json(json!({"authenticated": true}))).into_response();
            append_cookie(&mut response, &session_cookie(&token, secure))?;
            Ok(response)
        }
        None => Err(ApiError::unauthorized("the password is incorrect")),
    }
}

async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    direct_tls: Option<axum::Extension<DirectTls>>,
) -> ApiResult<Response> {
    let secure = request_is_https(&headers, &uri, direct_tls.is_some());
    if let Some(token) = session_token(&headers) {
        state.auth.read().await.sessions.revoke(&token);
    }
    let mut response = Json(json!({"authenticated": false})).into_response();
    append_cookie(&mut response, &clear_cookie(secure))?;
    Ok(response)
}

/// Set (first time) or rotate the panel password.
///
/// The response carries a fresh session cookie: rebuilding `PanelAuth` revokes every existing
/// session, and without a replacement cookie the panel would 401 on its very next request while
/// the operator is still looking at the dialog that "succeeded".
async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    direct_tls: Option<axum::Extension<DirectTls>>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let new = match body.get("new") {
        Some(Value::String(new)) => new.clone(),
        Some(_) => {
            return Err(ApiError::bad(
                "invalid_password",
                "the new password must be a string",
            ));
        }
        None => {
            return Err(ApiError::bad(
                "invalid_password",
                "the new password is required",
            ));
        }
    };

    let _mutation = state.mutation_lock.lock().await;

    let auth = state.auth.read().await;
    if auth.password_required() {
        let current = body
            .get("current")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Verify before anything is rebuilt. The token `login` may issue here dies with the
        // rebuild below — that is intentional, not a leak.
        if auth.login(current).is_none() {
            return Err(ApiError::bad(
                "wrong_current_password",
                "the current password is incorrect",
            ));
        }
    }
    drop(auth);

    let hash = hash_password(&new).map_err(|e| ApiError::bad("invalid_password", e.to_string()))?;
    let mut next = state.current_config().await;
    let host = next.control.host.clone();
    let allow_remote = next.control.allow_remote_without_password;
    next.control.password_hash = Some(hash.clone());
    state.commit_locked(next).await?;
    state
        .replace_password_hash(Some(hash), &host, allow_remote)
        .await
        .map_err(ApiError::internal)?;

    let token =
        state.auth.read().await.login(&new).ok_or_else(|| {
            ApiError::internal("the new password was stored but could not be used")
        })?;
    let secure = request_is_https(&headers, &uri, direct_tls.is_some());
    let mut response = Json(json!({"password_set": true})).into_response();
    append_cookie(&mut response, &session_cookie(&token, secure))?;
    Ok(response)
}

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

async fn get_config(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(redact_config(&state.current_config().await)?))
}

/// The problems standing between this panel and a working configuration, with suggested fixes.
///
/// Two states produce this. When the panel started degraded there is a startup error and no parsed
/// document at all, so the error text is turned into an actionable list by
/// [`mr_core::config::Config::problems_from_error`]. When the panel is running normally, the loaded
/// document is asked for its validation complaints.
///
/// This is a *read*: nothing here writes. Applying a fix is a separate call, so the panel can show
/// the list, let the operator read it, and only then change the file.
async fn config_problems(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let path = state.config_path.clone();
    let (problems, degraded) = match state.startup_error() {
        Some(error) => {
            // The startup error is a rendered sentence, not an `Error`, so the parse-failure
            // recogniser is fed the same text the operator sees. A shape it does not know is
            // reported verbatim rather than dropped.
            let error = mr_core::Error::Config(error);
            (mr_core::config::Config::problems_from_error(&error), true)
        }
        None => (state.current_config().await.problems(), false),
    };
    Ok(Json(json!({
        "problems": problems,
        "degraded": degraded,
        "path": path.display().to_string(),
    })))
}

/// Apply one suggested fix to the configuration on disk.
///
/// The body names the problem by its `code` and, when it has one, the `find` literal and `value`
/// it carries; the server re-derives nothing from the panel beyond those two strings, and
/// [`mr_core::config::Config::apply_fix`] refuses anything ambiguous or that would not parse. A
/// fix with no value is refused with the sentence telling the operator to edit by hand.
///
/// The repaired document is parsed, backed up and written by `apply_fix`; this handler then
/// commits it through the ordinary config path so the running panel and the relay pick it up the
/// same way any other save does, and clears the degraded flag once nothing is left to fix.
async fn apply_config_fix(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let find = body.get("find").and_then(Value::as_str).map(str::to_owned);
    let value = body.get("value").cloned();
    let code = body
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("unknown_variant")
        .to_owned();
    let detail = body
        .get("detail")
        .and_then(Value::as_str)
        .unwrap_or("a suggested fix")
        .to_owned();

    let (Some(find), Some(value)) = (find, value) else {
        return Err(ApiError::bad(
            "no_fix",
            "that problem has no suggested fix; edit the configuration by hand",
        ));
    };

    let problem = mr_core::config::ConfigProblem {
        code,
        detail,
        path: None,
        value: Some(value),
        fix: None,
        find: Some(find),
    };

    // Written to disk first: `apply_fix` is the component that knows how to substitute text and
    // keep a backup, and a success there is what makes the reload below meaningful.
    mr_core::config::Config::apply_fix(&state.config_path, &problem)
        .map_err(|e| ApiError::bad("fix_failed", format!("{e}")))?;

    // Re-read from the file so the fix takes effect through exactly the path an operator edit
    // would: the same loader, the same validation, the same snapshot compile.
    let reloaded = mr_core::config::Config::load(&state.config_path)
        .map_err(|e| ApiError::bad("fix_reload_failed", format!("{e}")))?;
    let auth_changed = {
        let current_auth = state.auth.read().await;
        current_auth.bind_host != reloaded.control.host
            || current_auth.password_hash != reloaded.control.password_hash
            || current_auth.allow_remote_without_password
                != reloaded.control.allow_remote_without_password
    };
    let repaired_control = (
        reloaded.control.password_hash.clone(),
        reloaded.control.host.clone(),
        reloaded.control.allow_remote_without_password,
    );
    state.commit_locked_traced(reloaded).await.map_err(|e| {
        ApiError::internal(format!(
            "the fixed configuration could not be committed: {}",
            e.message()
        ))
    })?;
    if auth_changed {
        let _ = state
            .replace_password_hash(repaired_control.0, &repaired_control.1, repaired_control.2)
            .await;
    }

    let remaining = state.current_config().await.problems();
    if remaining.is_empty() {
        state.clear_startup_error();
    }
    Ok(Json(json!({
        "applied": true,
        "remaining": remaining,
    })))
}

async fn get_config_raw(State(state): State<AppState>) -> ApiResult<Response> {
    let value = redact_config(&state.current_config().await)?;
    let mut text = serde_json::to_string_pretty(&value).map_err(|e| {
        ApiError::internal(format!("the configuration could not be serialised: {e}"))
    })?;
    text.push('\n');
    Ok(text_response(
        StatusCode::OK,
        "application/json; charset=utf-8",
        text,
    ))
}

async fn config_validate(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    Ok(Json(json!({
        "problems": config.validate(),
        "writable": config.is_writable(),
    })))
}

async fn put_config(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    commit_config_body(state, body).await
}

async fn put_config_raw(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    commit_config_body(state, body).await
}

/// Shared body of `PUT /api/config` and `PUT /api/config/raw`.
///
/// On success the redacted document comes back, so the panel's next GET agrees with what was
/// just stored.
///
/// A `warnings` key joins that document when — and only when — the commit had to tolerate an
/// advisory problem (`mr_core::config::is_advisory`): a provider left with no accounts, an account
/// with no credential attached. The document itself is unchanged and the key is absent from the
/// ordinary save, so a client that reads the body as the configuration still sees exactly the
/// configuration; the warning is additional information rather than a field of the document.
async fn commit_config_body(state: AppState, mut value: Value) -> ApiResult<Response> {
    let _mutation = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    let mut tx = VaultTx::default();

    let prepared = match prepare_config(&state, &mut tx, &mut value, &current).await {
        Ok(config) => config,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err);
        }
    };
    let outcome = match state.commit_locked_traced(prepared).await {
        Ok(outcome) => outcome,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err.into());
        }
    };

    // The password may have been edited through this endpoint (the raw editor is a real editor).
    // A changed hash rebuilds the auth policy — which revokes every session, including this one;
    // the operator signs in again with the password they just wrote. An unchanged hash must not
    // rebuild, or every panel save would log the operator out.
    let final_config = state.current_config().await;
    if final_config.control.password_hash != current.control.password_hash {
        state
            .replace_password_hash(
                final_config.control.password_hash.clone(),
                &final_config.control.host,
                final_config.control.allow_remote_without_password,
            )
            .await
            .map_err(ApiError::internal)?;
    }

    let body = redact_config(&final_config)?;
    Ok(Json(with_warnings(body, &outcome.warnings)).into_response())
}

/// Add the `warnings` key a successful commit may carry, and nothing else.
///
/// A success body that has no advisory to report is returned exactly as it was: the key is added
/// only when `warnings` is non-empty, so a client asserting on the existing shape keeps working
/// and an empty list never appears as an unexpected field.
fn with_warnings(mut body: Value, warnings: &[String]) -> Value {
    if !warnings.is_empty() {
        if let Some(object) = body.as_object_mut() {
            object.insert(
                "warnings".to_owned(),
                Value::Array(warnings.iter().cloned().map(Value::String).collect()),
            );
        }
    }
    body
}

// ---------------------------------------------------------------------------
// Ports and restart
// ---------------------------------------------------------------------------

async fn get_ports(State(state): State<AppState>) -> Json<Value> {
    let config = state.config.read().await;
    Json(ports_view(
        &config,
        state.running_relay_port(),
        state.running_control_port(),
        state.restart.is_pending(),
    ))
}

async fn put_ports(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let root = object_body(body, "ports")?;
    let mut next = state.current_config().await;

    for side in ["relay", "control"] {
        let Some(side_body) = root.get(side) else {
            continue;
        };
        let Some(side_body) = side_body.as_object() else {
            return Err(ApiError::bad(
                "invalid_ports",
                format!("{side} must be an object with optional host and port"),
            ));
        };
        // `running_port` in the body is an echo of the live port; only host and port are
        // settable — anything else in the object is ignored rather than rejected, so a panel
        // that echoes the whole section back keeps working.
        if let Some(host) = side_body.get("host") {
            let host = host
                .as_str()
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .ok_or_else(|| {
                    ApiError::bad(
                        "invalid_ports",
                        format!("{side}.host must be a non-empty string"),
                    )
                })?;
            if side == "relay" {
                next.relay.host = host.to_owned();
            } else {
                next.control.host = host.to_owned();
            }
        }
        if let Some(port) = side_body.get("port") {
            let port = port
                .as_u64()
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p != 0)
                .ok_or_else(|| {
                    ApiError::bad(
                        "invalid_ports",
                        format!(
                            "{side}.port must be an integer between 1 and 65535; 0 would let the \
                             operating system choose a port this panel could not predict"
                        ),
                    )
                })?;
            let running = if side == "relay" {
                state.running_relay_port()
            } else {
                state.running_control_port()
            };
            if port < 1024 && port != running {
                return Err(ApiError::bad(
                    "privileged_port",
                    format!(
                        "{side}.port {port} is below 1024 and needs privileges this service does \
                         not have; the running port is {running}"
                    ),
                ));
            }
            if side == "relay" {
                next.relay.port = port;
            } else {
                next.control.port = port;
            }
        }
    }

    // Same port on overlapping hosts: one of the two binds would fail at the next restart, and
    // finding out then — with the panel down — is the worst possible moment.
    if next.relay.port == next.control.port && hosts_overlap(&next.relay.host, &next.control.host) {
        return Err(ApiError::bad(
            "port_collision",
            format!(
                "relay and control plane both want {}:{}; use a different port for one of them",
                next.relay.host, next.relay.port
            ),
        ));
    }

    // Same policy as startup: a remotely reachable control plane without a password is refused
    // now rather than at the restart that would apply it.
    if is_remote_exposed(&next.control.host)
        && next.control.password_hash.is_none()
        && !next.control.allow_remote_without_password
    {
        return Err(ApiError::bad(
            "insecure_control_bind",
            "refusing to bind the control plane to a non-loopback address without a panel \
             password; set the password first",
        ));
    }

    state.commit_locked(next).await?;

    let config = state.current_config().await;
    Ok(Json(ports_view(
        &config,
        state.running_relay_port(),
        state.running_control_port(),
        state.restart.is_pending(),
    )))
}

/// Whether two bind addresses would collide: identical hosts, or either side a wildcard that
/// accepts traffic for the other.
fn hosts_overlap(a: &str, b: &str) -> bool {
    fn wildcard(host: &str) -> bool {
        matches!(host, "0.0.0.0" | "::" | "[::]" | "*")
    }
    a == b || wildcard(a) || wildcard(b)
}

async fn request_restart(State(state): State<AppState>) -> Json<Value> {
    state.restart.request();
    tracing::info!(
        "restart requested through the API; the process will exit after a graceful shutdown so a \
         supervisor can bring it back"
    );
    Json(json!({"restart_pending": true}))
}

// ---------------------------------------------------------------------------
// OAuth
// ---------------------------------------------------------------------------

async fn oauth_platforms() -> Json<Value> {
    let platforms: Vec<Value> = mr_core::oauth::platforms()
        .iter()
        .map(|p| {
            // `flow` remains the *default* the panel offers first, so an existing client keeps
            // working unchanged. `flows` lists everything the platform can do: Codex is
            // `["browser", "device"]`, because a headless server or a browser on another host
            // cannot complete a loopback redirect and should be offered the alternative rather
            // than a dead end.
            let mut flows: Vec<&str> = Vec::new();
            if p.begins_with_loopback() {
                flows.push("browser");
            }
            if p.supports_device_flow() {
                flows.push("device");
            }
            if p.begins_with_screen_login() {
                // No redirect reaches this router and there is no code to retype: the provider's
                // own page finishes the login and this router polls to learn of it.
                flows.push("screen");
            }
            if p.paste_redirect_uri().is_some() {
                // The redirect leaves this machine and cannot come back, so the human copies the
                // code the provider's page shows. Listed *after* loopback and device because a
                // platform that offers either of those has a shape the panel can automate.
                flows.push("paste");
            }
            // The Vibe platform is the one place where the two flows mint *different*
            // credentials, and the screen login is the default. What each returns, measured live
            // (2026-12-08, `rtornel` EDU): the screen flow returns a platform API key that the
            // relay presents on every request and that works the moment the body carries the
            // CLI's billing metadata (see `inject_vibe_metadata` in the relay) — the OIDC
            // loopback flow returns an ID token that Mistral's chat surface answered `401
            // "Invalid API Key"` in every probe, and whose refresh grant dies the moment the
            // operator signs out of the console session. No probe of the ID token has ever
            // recorded a live `200`, so the loopback flow is offered but not preferred.
            // (docs/providers/mistral-vibe-api.md has the full matrix.)
            let flow = if p.begins_with_screen_login() {
                "screen"
            } else if p.begins_with_loopback() {
                "browser"
            } else if p.paste_redirect_uri().is_some() {
                "paste"
            } else {
                "device"
            };
            json!({
                "id": p.id(),
                "label": p.label(),
                "description": p.description(),
                "flow": flow,
                "flows": flows,
            })
        })
        .collect();
    Json(json!({ "platforms": platforms }))
}

async fn oauth_authorize(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body = object_body(body, "OAuth start")?;
    let provider_id = body
        .get("provider_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("missing_provider", "provider_id is required"))?
        .to_owned();
    validate_oauth_provider(&state, &provider_id, &platform).await?;
    let platform = oauth_platform(&platform)
        .ok_or_else(|| ApiError::not_found("unknown or unavailable OAuth platform"))?;
    let (id, authorization_url) = state
        .oauth_sessions
        .start_browser(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(
        json!({"session_id": id, "authorization_url": authorization_url}),
    ))
}

async fn oauth_device_code(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body = object_body(body, "OAuth device start")?;
    let provider_id = body
        .get("provider_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("missing_provider", "provider_id is required"))?
        .to_owned();
    validate_oauth_provider(&state, &provider_id, &platform).await?;
    let platform = oauth_platform(&platform)
        .ok_or_else(|| ApiError::not_found("unknown or unavailable OAuth platform"))?;
    let (id, authorization) = state
        .oauth_sessions
        .start_device(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(
        json!({"session_id": id, "user_code": authorization.user_code, "verification_uri": authorization.verification_uri,
        "verification_uri_complete": authorization.verification_uri_complete, "expires_in_seconds": authorization.expires_in.as_secs(), "interval_seconds": authorization.interval.as_secs()}),
    ))
}

/// Start a login that finishes on the provider's own page.
///
/// Returns the page to open and the session id the panel then polls. This is deliberately not an
/// alias for `/authorize`: that one blocks on a loopback callback, which for this flow never
/// arrives, so reporting it as a redirect would leave the drawer waiting forever.
async fn oauth_screen_start(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body = object_body(body, "OAuth screen start")?;
    let provider_id = body
        .get("provider_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("missing_provider", "provider_id is required"))?
        .to_owned();
    validate_oauth_provider(&state, &provider_id, &platform).await?;
    let platform = oauth_platform(&platform)
        .ok_or_else(|| ApiError::not_found("unknown or unavailable OAuth platform"))?;
    let (id, login_url) = state
        .oauth_sessions
        .start_screen(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(json!({"session_id": id, "login_url": login_url})))
}

/// Start a login whose redirect lands on the provider's own page.
///
/// The URL is returned but nothing is bound and nothing is awaited here: the human opens it
/// wherever their browser is (this machine, a phone, another host), reads the code the provider
/// displays, and the panel submits it to `/sessions/{id}/redirect` before calling `/complete`,
/// which is where the blocking exchange happens. That split is what makes the flow usable on a
/// headless server without a tunnel, which is the whole reason it exists.
async fn oauth_paste_start(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body = object_body(body, "OAuth paste start")?;
    let provider_id = body
        .get("provider_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("missing_provider", "provider_id is required"))?
        .to_owned();
    validate_oauth_provider(&state, &provider_id, &platform).await?;
    let platform = oauth_platform(&platform)
        .ok_or_else(|| ApiError::not_found("unknown or unavailable OAuth platform"))?;
    let (id, authorization_url) = state
        .oauth_sessions
        .start_paste(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(
        json!({"session_id": id, "authorization_url": authorization_url}),
    ))
}

/// Answer a session-binding failure with the status the panel behaves correctly on: a session that
/// is gone is final, one that is busy is retried, and a mismatched binding is a request that can
/// never succeed but is not the caller's fault to fix.
/// Map a failed OAuth session step onto the API error envelope.
///
/// The message is the flattened `safe_error` text of the underlying `mr_core` error, so any
/// structure it carried has to be recovered from that text. When it names an account-holder
/// verification (`oauth[verification-required;…]`, stamped by the antigravity tier refusal),
/// the response gains a dedicated code and the verification page URL in `details` — the panel
/// turns that into a clickable link instead of a dead-end toast. Everything else keeps the
/// plain `oauth_error` gateway shape.
fn oauth_flow_error(message: String) -> ApiError {
    match login_verification_url_from_text(&message) {
        Some(url) => ApiError::new(
            StatusCode::BAD_GATEWAY,
            "oauth_verification_required",
            message,
        )
        .with_details(vec![json!({
            "code": "oauth_verification_required",
            "message": "Google requires this account to be verified before the sign-in can finish: open the verification page for this Google account, complete the check, then retry the login.",
            "verification_url": url,
        })]),
        None => ApiError::bad_gateway(message),
    }
}

fn binding_error(why: BindingError) -> ApiError {
    match why {
        BindingError::Gone => ApiError::not_found("OAuth session not found or expired"),
        BindingError::Busy => ApiError::new(
            StatusCode::CONFLICT,
            "oauth_session_busy",
            "OAuth session operation already in progress",
        ),
        BindingError::Mismatch => ApiError::bad(
            "oauth_session_mismatch",
            "OAuth session provider binding does not match",
        ),
    }
}

async fn validate_oauth_provider(
    state: &AppState,
    provider_id: &str,
    platform: &str,
) -> ApiResult<()> {
    let config = state.current_config().await;
    let configured = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == provider_id)
        .ok_or_else(|| ApiError::not_found("OAuth provider not found"))?;
    if !matches!(&configured.auth, AuthKind::OAuth { platform: configured_platform } if configured_platform == platform)
    {
        return Err(ApiError::bad(
            "oauth_platform_mismatch",
            "provider does not use this OAuth platform",
        ));
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct OAuthFinish {
    provider_id: String,
}

#[derive(serde::Deserialize)]
struct OAuthRedirect {
    provider_id: String,
    /// The redirect URL (or bare code) the operator pasted when the browser did not come back.
    url: String,
}

/// Accept a pasted redirect for a sign-in that is already waiting for its browser callback.
///
/// This deliberately does **not** complete the login. `/complete` is already blocked waiting, and
/// it does the exchange; this endpoint only hands it the code. Answering `202` says "accepted and
/// being redeemed", which is the truth — the result arrives through the request that is waiting.
async fn oauth_submit_redirect(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let body: OAuthRedirect = serde_json::from_value(body).map_err(|e| {
        ApiError::bad(
            "invalid_request",
            format!("invalid OAuth redirect submission: {e}"),
        )
    })?;
    let config = state.current_config().await;
    let configured = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == body.provider_id)
        .ok_or_else(|| ApiError::not_found("OAuth provider not found"))?;
    let AuthKind::OAuth { platform } = &configured.auth else {
        return Err(ApiError::bad(
            "not_oauth_provider",
            "provider does not have an available OAuth platform",
        ));
    };
    if oauth_platform(platform).is_none() {
        return Err(ApiError::bad(
            "oauth_unavailable",
            "provider OAuth platform is unavailable",
        ));
    }
    drop(config);
    state
        .oauth_sessions
        .submit_redirect(&id, &body.provider_id, &body.url)
        .await
        .map_err(|message| ApiError::bad("oauth_redirect_rejected", message))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": true }))))
}

async fn oauth_complete(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body: OAuthFinish = serde_json::from_value(body).map_err(|e| {
        ApiError::bad(
            "invalid_request",
            format!("invalid OAuth completion request: {e}"),
        )
    })?;
    let config = state.current_config().await;
    let configured = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == body.provider_id)
        .ok_or_else(|| ApiError::not_found("OAuth provider not found"))?;
    let AuthKind::OAuth { platform } = &configured.auth else {
        return Err(ApiError::bad(
            "not_oauth_provider",
            "provider does not have an available OAuth platform",
        ));
    };
    if oauth_platform(platform).is_none() {
        return Err(ApiError::bad(
            "oauth_unavailable",
            "provider OAuth platform is unavailable",
        ));
    }
    state
        .oauth_sessions
        .validate_binding(&id, &body.provider_id, platform)
        .await
        .map_err(binding_error)?;
    let (tokens, identity) = state
        .oauth_sessions
        .finish_browser(&id, &body.provider_id)
        .await
        .map_err(|message| {
            // The panel shows this in a toast and nothing else records it, so a failed sign-in
            // used to leave no trace anywhere. The message carries the upstream error code, never
            // a token.
            tracing::warn!(
                platform = %platform,
                provider = %body.provider_id,
                reason = %message,
                "OAuth sign-in did not complete"
            );
            oauth_flow_error(message)
        })?;
    let provider = configured.clone();
    drop(config);
    let account = persist_oauth_account(&state, &provider, tokens, identity).await?;
    state
        .oauth_sessions
        .acknowledge(&id, &body.provider_id)
        .await
        .map_err(|message| {
            ApiError::internal(format!("OAuth session cleanup failed: {message}"))
        })?;
    Ok(Json(json!({"account": account})))
}

async fn oauth_poll(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body: OAuthFinish = serde_json::from_value(body).map_err(|e| {
        ApiError::bad(
            "invalid_request",
            format!("invalid OAuth poll request: {e}"),
        )
    })?;
    let config = state.current_config().await;
    let configured = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == body.provider_id)
        .ok_or_else(|| ApiError::not_found("OAuth provider not found"))?;
    let AuthKind::OAuth { platform } = &configured.auth else {
        return Err(ApiError::bad(
            "not_oauth_provider",
            "provider does not have an available OAuth platform",
        ));
    };
    if oauth_platform(platform).is_none() {
        return Err(ApiError::bad(
            "oauth_unavailable",
            "provider OAuth platform is unavailable",
        ));
    }
    state
        .oauth_sessions
        .validate_binding(&id, &body.provider_id, platform)
        .await
        .map_err(binding_error)?;
    // Which poll to run is decided by the platform, not by the caller: a session belongs to the
    // platform its provider is configured with, so the two cannot disagree.
    let polled = match oauth_platform(platform) {
        Some(p) if p.begins_with_screen_login() => {
            state
                .oauth_sessions
                .poll_screen(&id, &body.provider_id)
                .await
        }
        _ => {
            state
                .oauth_sessions
                .poll_device(&id, &body.provider_id)
                .await
        }
    };
    match polled.map_err(oauth_flow_error)? {
        PollResult::Pending {
            retry_after_seconds,
        } => Ok(Json(
            json!({"status":"pending", "retry_after_seconds": retry_after_seconds}),
        )),
        PollResult::SlowDown { interval_seconds } => Ok(Json(
            json!({"status":"slow-down", "interval_seconds": interval_seconds}),
        )),
        PollResult::Failed { message } => Ok(Json(json!({"status":"failed", "message": message}))),
        PollResult::Complete { tokens, identity } => {
            let provider = configured.clone();
            drop(config);
            let account = persist_oauth_account(&state, &provider, tokens, identity).await?;
            state
                .oauth_sessions
                .acknowledge(&id, &body.provider_id)
                .await
                .map_err(|message| {
                    ApiError::internal(format!("OAuth session cleanup failed: {message}"))
                })?;
            Ok(Json(json!({"status":"complete", "account": account})))
        }
    }
}

async fn persist_oauth_account(
    state: &AppState,
    provider_snapshot: &mr_core::model::Provider,
    tokens: mr_core::oauth::TokenSet,
    identity: mr_core::oauth::AccountIdentity,
) -> ApiResult<Value> {
    let _mutation = state.mutation_lock.lock().await;
    let provider_id = provider_snapshot.id.as_str();
    let mut config = state.current_config().await;
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == provider_id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {provider_id}")))?;
    if provider.auth != provider_snapshot.auth {
        return Err(ApiError::conflict(
            "provider OAuth configuration changed during authorization; start again",
        ));
    }
    let AuthKind::OAuth { platform } = &provider.auth else {
        return Err(ApiError::bad(
            "not_oauth_provider",
            "provider is not configured for OAuth",
        ));
    };
    if oauth_platform(platform).is_none() {
        return Err(ApiError::bad(
            "oauth_unavailable",
            "provider OAuth platform is not implemented",
        ));
    }
    if let Some(existing) = provider.accounts.iter().find(|account| {
        account.identity.as_deref() == identity.email.as_deref() && identity.email.is_some()
    }) {
        if let Some(existing_ref) = existing.oauth_ref.as_ref() {
            if let Ok(Some(existing_record)) = state.store.get_oauth_credential(existing_ref) {
                let mut tx = VaultTx::default();
                let serialized = serde_json::to_string(&tokens).map_err(|e| {
                    ApiError::internal(format!("OAuth tokens could not be encoded: {e}"))
                })?;
                state
                    .tx_put(&mut tx, &existing_record.vault_ref, &serialized)
                    .await
                    .map_err(ApiError::internal)?;
                let mut record = existing_record;
                record.label = identity.label.clone();
                record.scopes = tokens.scopes.clone();
                record.expires_at = (tokens.expires_at.0 > 0).then_some(tokens.expires_at);
                if let Err(error) = state.store.put_oauth_credential(&record, Millis::now()) {
                    state.tx_rollback(tx).await;
                    return Err(ApiError::internal(format!(
                        "OAuth credential metadata could not be saved: {error}"
                    )));
                }
                return Ok(
                    json!({"id": existing.id, "label": existing.label, "identity": existing.identity, "oauth_ref": existing.oauth_ref}),
                );
            }
        }
    }
    let oauth_ref = mr_core::OAuthCredentialId::generate();
    let vault_ref = format!("provider/{provider_id}/oauth/{}", oauth_ref.as_str());
    let mut tx = VaultTx::default();
    let serialized = serde_json::to_string(&tokens)
        .map_err(|e| ApiError::internal(format!("OAuth tokens could not be encoded: {e}")))?;
    state
        .tx_put(&mut tx, &vault_ref, &serialized)
        .await
        .map_err(ApiError::internal)?;
    let mut record = OAuthCredentialRecord::new(platform, vault_ref.clone())
        .with_label(identity.label.clone())
        .with_scopes(tokens.scopes.clone());
    record.id = oauth_ref.clone();
    if tokens.expires_at.0 > 0 {
        record.expires_at = Some(tokens.expires_at);
    }
    if let Err(error) = state.store.put_oauth_credential(&record, Millis::now()) {
        state.tx_rollback(tx).await;
        return Err(ApiError::internal(format!(
            "OAuth credential metadata could not be saved: {error}"
        )));
    }
    let account_id = AccountId::generate();
    let account = Account {
        id: account_id.clone(),
        label: Some(identity.label.clone()),
        identity: identity.email.clone(),
        owner: None,
        secret_ref: None,
        oauth_ref: Some(oauth_ref.clone()),
        priority: 0,
        weight: 0,
        enabled: true,
        max_concurrent: 0,
        models_allow: Vec::new(),
        models_deny: Vec::new(),
        model_plan: None,
        quota: Vec::new(),
        tags: Vec::new(),
        proxy: None,
        placeholders: Default::default(),
        credit_usd: None,
        billing_plan: None,
        model_billing: Default::default(),
        extra: Default::default(),
    };
    provider.accounts.push(account.clone());
    if let Err(error) = state.commit_locked(config).await {
        state.tx_rollback(tx).await;
        let _ = state
            .store
            .delete_oauth_credential(&oauth_ref, Millis::now());
        return Err(error.into());
    }
    Ok(
        json!({"id": account.id, "label": account.label, "identity": account.identity, "oauth_ref": account.oauth_ref}),
    )
}

// ---------------------------------------------------------------------------
// Providers
// ---------------------------------------------------------------------------

async fn list_providers(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let providers: Vec<Value> = config
        .providers
        .iter()
        .map(|provider| provider_view(provider, config.routing.default_reasoning_level))
        .collect::<ApiResult<Vec<Value>>>()?;
    Ok(Json(json!({"providers": providers})))
}

/// `POST /api/providers`.
///
/// One deliberate waiver lives here, and only here. `Provider::validate` (via `Config::validate`)
/// unconditionally refuses a provider with no accounts, but `panel/README.md` documents the
/// panel's flow as *create first, add accounts in the drawer afterwards* — strict validation
/// would make the panel's primary creation dialog a permanent 400. The waiver is computed, not
/// hardcoded: the candidate configuration is validated twice, once as-is and once with a
/// syntactically perfect placeholder account appended to the new provider, and exactly the
/// problems that vanish under the placeholder (by construction, only "this provider has no
/// accounts") are dropped. No message text is matched — mr-core may reword its complaints and
/// this still waives the right thing. Every other problem is returned to the operator as usual,
/// and every other endpoint uses plain [`AppState::commit`].
async fn create_provider(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let mut provider_body = object_body(body, "provider")?;
    if provider_body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        provider_body.insert("id".to_owned(), json!(ProviderId::generate().to_string()));
    }
    let id = provider_body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    // Serialize the read-modify-write. Without this, two concurrent creates both read the same
    // configuration and the second commit silently drops the first provider (and its vault entry).
    let _mutation = state.mutation_lock.lock().await;
    let current = state.current_config().await;
    if current.providers.iter().any(|p| p.id.as_str() == id) {
        return Err(ApiError::conflict(format!(
            "a provider with id {id} already exists"
        )));
    }

    let mut tx = VaultTx::default();
    let mut provider_value = Value::Object(provider_body);
    let mut prepared = match prepare_provider(&state, &mut tx, &mut provider_value, &current).await
    {
        Ok(provider) => provider,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err);
        }
    };

    if let Err(err) = refuse_unusable_oauth(&prepared) {
        state.tx_rollback(tx).await;
        return Err(err);
    }

    // Keep the pre-edit configuration: the validator tolerates problems that were already there,
    // so a second provider can be created while the first still has no account.
    for model in &mut prepared.models {
        mr_core::pricing::apply_reference_price(prepared.id.as_str(), model);
    }
    let previous = current.clone();
    let mut next = current;
    next.providers.push(prepared.clone());
    if let Err(err) = state
        .commit_with_locked(next, |cfg| validate_new_provider(&previous, cfg, &id))
        .await
    {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    // Answer from the value just committed; a re-read can race another mutation and turn a
    // successful create into a 500 (which invites a retry that duplicates the provider).
    Ok((
        StatusCode::CREATED,
        Json(provider_view(
            &prepared,
            previous.routing.default_reasoning_level,
        )?),
    )
        .into_response())
}

/// See [`create_provider`]: the computed waiver for a provider that is *born* empty.
///
/// Two families of problem are tolerated. The first is removed by appending a syntactically
/// perfect probe account to the provider being created, which by construction can only waive
/// "this provider has no accounts". The second is every problem the configuration already had
/// before this edit: creating a second provider must not be refused because the first one is
/// still waiting for its account.
fn validate_new_provider(previous: &Config, config: &Config, new_id: &str) -> Vec<String> {
    let as_is = config.validate();
    let mut probe_config = config.clone();
    if let Some(provider) = probe_config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == new_id)
    {
        let mut probe = Account::new("create-probe");
        probe.enabled = true;
        // The `secret_ref` satisfies the "has a credential" rule for every non-Bearer auth kind
        // as well, so the only problem this probe can remove is the empty-accounts one.
        probe.secret_ref = Some("create-probe".to_owned());
        provider.accounts.push(probe);
    }
    let with_probe = probe_config.validate();
    let tolerated = previous.validate();
    // Report a problem only when it survives the probe account *and* was not already true of the
    // configuration before this edit. Filtering on the probe's absence would do the opposite:
    // report exactly the problems the probe fixed, and hide every real one.
    as_is
        .into_iter()
        .filter(|problem| !tolerated.contains(problem))
        .filter(|problem| with_probe.contains(problem))
        .collect()
}

async fn update_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut provider_body = object_body(body, "provider")?;
    // The path says which provider this is; a body id (GET views carry one) must agree with it
    // rather than silently retarget the edit.
    provider_body.insert("id".to_owned(), Value::String(id.clone()));

    let current = state.current_config().await;
    let stored = current
        .providers
        .iter()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;

    // The body is a partial edit of the provider the path names, not a re-serialization of it:
    // a rename-only PUT used to die on the first required field absent from the body
    // ("missing field `dialect`"), because the body alone was deserialized. Overlaying the body
    // on the stored provider gives PATCH semantics — a stated field wins, an unstated one keeps
    // its stored value, an explicit `null` clears an optional one — while a full body (the
    // provider's own GET view) overlays onto itself and is unchanged. Field-level heals stay
    // downstream: `heal_provider_headers` un-redacts a clobbered header map, and the account
    // cascade below diffs the merged account list against the stored one.
    let mut stored_value = serde_json::to_value(stored)
        .map_err(|e| ApiError::internal(format!("the stored provider could not be read: {e}")))?;
    if let Value::Object(stored_map) = &mut stored_value {
        for (key, value) in provider_body {
            stored_map.insert(key, value);
        }
    }
    let mut provider_value = stored_value;

    let mut tx = VaultTx::default();
    let prepared = match prepare_provider(&state, &mut tx, &mut provider_value, &current).await {
        Ok(provider) => provider,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err);
        }
    };

    if let Err(err) = refuse_unusable_oauth(&prepared) {
        state.tx_rollback(tx).await;
        return Err(err);
    }

    // Any account the edit dropped takes its vault secret with it — but only once the new
    // configuration is safely committed; a rejected edit must not have deleted anything.
    let old_accounts: Vec<Account> = current
        .providers
        .iter()
        .find(|p| p.id.as_str() == id)
        .map(|p| p.accounts.clone())
        .unwrap_or_default();

    let mut next = current;
    let position = next
        .providers
        .iter()
        .position(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let new_account_ids: Vec<String> = prepared.accounts.iter().map(|a| a.id.to_string()).collect();
    next.providers[position] = prepared;

    if let Err(err) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }
    for account in old_accounts {
        let account_id = account.id.to_string();
        if !new_account_ids
            .iter()
            .any(|existing| existing == &account_id)
        {
            if let Some(vault_id) = account.secret_ref {
                state.delete_secret(&vault_id).await;
            }
        }
    }

    let config = state.current_config().await;
    let updated = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::internal("the saved provider could not be read back"))?;
    Ok(Json(provider_view(
        updated,
        config.routing.default_reasoning_level,
    )?))
}

async fn delete_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let position = config
        .providers
        .iter()
        .position(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    config.providers.remove(position);
    state.commit_locked(config).await?;

    // Cascade after the commit: the prefix covers account secrets, any provider-wide secret and
    // OAuth material, without this crate knowing the OAuth module's id scheme. Doing this before
    // the commit could leave a surviving config pointing at secrets that no longer exist.
    let removed = state
        .delete_secrets_with_prefix(&format!("provider/{id}/"))
        .await;
    tracing::debug!(provider = %id, secrets = removed, "provider deleted; vault cleaned");
    Ok(Json(json!({"deleted": id})))
}

// ---------------------------------------------------------------------------
// Accounts
// ---------------------------------------------------------------------------

async fn account_profiles(State(state): State<AppState>) -> Json<Value> {
    let config = state.current_config().await;
    let proxies: Vec<_> = config
        .proxies
        .iter()
        .map(|proxy| json!({"id": proxy.id, "label": proxy.label, "enabled": proxy.enabled}))
        .collect();
    let credentials: Vec<_> = config.providers.iter().flat_map(|provider| {
        provider.accounts.iter().map(|account| {
            let profile = config.person_for_account(account);
            json!({
                "provider": provider.id,
                "id": account.id,
                "label": account.label.as_ref().or(account.identity.as_ref()),
                "owner": account.owner,
                "effective_owner": profile.map(|p| &p.tag),
                "proxy": account.proxy,
                "assigned_proxy": config.assigned_proxy(provider, Some(account)),
                "effective_proxy": config.effective_proxy(provider, Some(account)).map(|proxy| &proxy.id)
            })
        })
    }).collect();
    Json(json!({"profiles": config.people, "proxies": proxies, "credentials": credentials}))
}

#[derive(serde::Deserialize)]
struct ProfileEdit {
    previous: Vec<mr_core::config::PersonConfig>,
    profiles: Vec<mr_core::config::PersonConfig>,
}

async fn save_account_profiles(
    State(state): State<AppState>,
    JsonBody(value): JsonBody,
) -> ApiResult<Json<Value>> {
    let edit: ProfileEdit = serde_json::from_value(value)
        .map_err(|e| ApiError::bad("invalid_profiles", format!("invalid account profiles: {e}")))?;
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if edit.previous != next.people {
        return Err(ApiError::conflict(
            "account profiles changed since you opened this page",
        ));
    }
    next.people = edit.profiles;
    state.commit_locked(next).await?;
    Ok(Json(json!({"saved": true})))
}

#[derive(serde::Deserialize)]
struct AccountAssignment {
    owner: Option<String>,
    proxy: Option<String>,
}

async fn assign_account(
    State(state): State<AppState>,
    Path((provider_id, account_id)): Path<(String, String)>,
    JsonBody(value): JsonBody,
) -> ApiResult<Json<Value>> {
    let set_owner = value.get("owner").is_some();
    let set_proxy = value.get("proxy").is_some();
    let assignment: AccountAssignment = serde_json::from_value(value).map_err(|e| {
        ApiError::bad(
            "invalid_assignment",
            format!("invalid account assignment: {e}"),
        )
    })?;
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    let account = next
        .providers
        .iter_mut()
        .find(|provider| provider.id.as_str() == provider_id)
        .and_then(|provider| {
            provider
                .accounts
                .iter_mut()
                .find(|account| account.id.as_str() == account_id)
        })
        .ok_or_else(|| ApiError::not_found("no such provider account"))?;
    if set_owner {
        account.owner = assignment.owner;
    }
    if set_proxy {
        account.proxy = assignment.proxy;
    }
    state.commit_locked(next).await?;
    Ok(Json(json!({"saved": true})))
}

async fn create_account(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let mut account_body = object_body(body, "account")?;
    // `secret_ref`/`oauth_ref` are server-owned and are silently dropped rather than rejected:
    // GET views include them, so the panel echoes them back on an unrelated edit (toggle, label).
    // A client cannot choose where this account reads its credential from.
    account_body.remove("secret_ref");
    account_body.remove("oauth_ref");
    // Server-generated, always: the panel sends `{label, identity, secret}` and a client-chosen
    // id could collide with an existing account of the same provider.
    account_body.insert("id".to_owned(), json!(AccountId::generate().to_string()));

    // Serialize the read-modify-write so two concurrent account creates cannot lose one another.
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    // Resolve the provider before touching the vault: a 404 must not churn (or orphan) a secret.
    let position = match next.providers.iter().position(|p| p.id.as_str() == id) {
        Some(position) => position,
        None => return Err(ApiError::not_found(format!("no provider with id {id}"))),
    };

    let mut tx = VaultTx::default();
    let mut account_value = Value::Object(account_body);
    if let Err(err) = extract_account_secret(&state, &mut tx, &mut account_value, &id).await {
        state.tx_rollback(tx).await;
        return Err(err);
    }
    let parsed: Account = match serde_json::from_value(account_value) {
        Ok(account) => account,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(ApiError::bad(
                "config_parse",
                format!("the account could not be read: {err}"),
            ));
        }
    };

    next.providers[position].accounts.push(parsed.clone());
    if let Err(err) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    // Probe the new account's quota now, so the row exists without waiting for the automatic
    // sweep or a manual refresh. Fire-and-forget: the 201 is already committed, and a slow or
    // failing probe must not turn a successful write into a timeout.
    spawn_account_quota_refresh(state.clone(), id.clone(), parsed.id.to_string());

    // Answer from the value just committed, never from a re-read: a concurrent mutation could have
    // removed it, and turning a successful write into a 500 invites a retry that duplicates it.
    let view = serde_json::to_value(&parsed)
        .map_err(|e| ApiError::internal(format!("the account could not be serialised: {e}")))?;
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

async fn update_account(
    State(state): State<AppState>,
    Path((id, account_id)): Path<(String, String)>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let mut account_body = object_body(body, "account")?;
    // Server-owned credential references are dropped, never taken from the client: the panel
    // echoes the GET view back on an unrelated edit (toggle, label), so rejecting them would
    // break every account edit, and honouring them would let a caller repoint the credential.
    account_body.remove("secret_ref");
    account_body.remove("oauth_ref");
    let replacing_secret = account_body
        .get("secret")
        .and_then(Value::as_str)
        .is_some_and(|secret| !secret.trim().is_empty());
    account_body.insert("id".to_owned(), Value::String(account_id.clone()));

    // Serialize the read-modify-write against every other configuration mutation.
    let _mutation = state.mutation_lock.lock().await;

    let mut tx = VaultTx::default();
    let mut account_value = Value::Object(account_body);
    if let Err(err) = extract_account_secret(&state, &mut tx, &mut account_value, &id).await {
        state.tx_rollback(tx).await;
        return Err(err);
    }
    let parsed: Account = match serde_json::from_value(account_value) {
        Ok(account) => account,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(ApiError::bad(
                "config_parse",
                format!("the account could not be read: {err}"),
            ));
        }
    };

    let mut next = state.current_config().await;
    if let Err(err) = replace_account(&mut next, &id, &account_id, parsed.clone()) {
        state.tx_rollback(tx).await;
        return Err(err);
    }
    if let Err(err) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    // An edit that re-points the credential (a new secret) is a new account as far as quota is
    // concerned, so re-probe it rather than leaving the old row in place.
    if replacing_secret {
        spawn_account_quota_refresh(state.clone(), id.clone(), account_id.clone());
    }

    // Answer from the committed value; a re-read can race another mutation and 500 a success.
    Ok(Json(serde_json::to_value(&parsed).map_err(|e| {
        ApiError::internal(format!("the account could not be serialised: {e}"))
    })?))
}

/// Spawn a one-shot quota refresh for a single account (fire-and-forget).
///
/// Called after an account is created or its credential re-pointed, so the quota row exists
/// immediately rather than at the next automatic sweep. Detached: the request that created the
/// account has already committed, and a slow probe must not block it.
fn spawn_account_quota_refresh(state: AppState, provider_id: String, account_id: String) {
    tokio::spawn(async move {
        let config = state.current_config().await;
        let Some(provider) = config
            .providers
            .iter()
            .find(|p| p.id.as_str() == provider_id)
        else {
            return;
        };
        let Some(account) = provider
            .accounts
            .iter()
            .find(|a| a.id.as_str() == account_id)
        else {
            return;
        };
        if !account.enabled || !crate::quota_api::account_has_credential(account) {
            return;
        }
        if !crate::quota_api::reports_quota(provider, account, &config.quota_probe) {
            return;
        }
        let state = state.clone();
        let provider = provider.clone();
        let account = account.clone();
        let _ = crate::quota_api::refresh_account(&state, &provider, &account).await;
    });
}

fn replace_account(
    config: &mut Config,
    provider_id: &str,
    account_id: &str,
    mut account: Account,
) -> ApiResult<()> {
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == provider_id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {provider_id}")))?;
    let slot = provider
        .accounts
        .iter_mut()
        .find(|a| a.id.as_str() == account_id)
        .ok_or_else(|| ApiError::not_found(format!("no account with id {account_id}")))?;
    // Replacement is wholesale, but the credential references are not client input: a form edit
    // that carries no new secret must keep the stored one, and the OAuth reference is only ever
    // written by the authorization flow. Without this a label-only edit would silently detach the
    // account from its credential (for OAuth, with no fallback at all).
    if account.secret_ref.is_none() {
        account.secret_ref = slot.secret_ref.clone();
    }
    if account.oauth_ref.is_none() {
        account.oauth_ref = slot.oauth_ref.clone();
    }
    *slot = account;
    Ok(())
}

async fn delete_account(
    State(state): State<AppState>,
    Path((id, account_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let position = provider
        .accounts
        .iter()
        .position(|a| a.id.as_str() == account_id)
        .ok_or_else(|| ApiError::not_found(format!("no account with id {account_id}")))?;
    let removed = provider.accounts.remove(position);
    // Deleting the *last* account is the operation that leaves an advisory behind ("provider <id>:
    // provider has no accounts, so it can never serve a request"). That is a warning, not an
    // error: the delete is what the operator asked for, and the panel's own provider-creation flow
    // produces exactly this state. The commit succeeds and the advisory comes back in the body.
    let outcome = state.commit_locked_traced(config).await?;

    // After the commit, so a rejected edit can never have destroyed the credential.
    if let Some(vault_id) = removed.secret_ref {
        state.delete_secret(&vault_id).await;
    }
    if let Some(oauth_id) = removed.oauth_ref {
        if let Ok(Some(record)) = state.store.get_oauth_credential(&oauth_id) {
            let _ = state
                .store
                .delete_oauth_credential(&oauth_id, Millis::now());
            state.delete_secret(&record.vault_ref).await;
        }
    }
    Ok(Json(with_warnings(
        json!({"deleted": account_id}),
        &outcome.warnings,
    )))
}

// ---------------------------------------------------------------------------
// Models
// ---------------------------------------------------------------------------

async fn upsert_model(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let _mutation = state.mutation_lock.lock().await;
    let model_body = object_body(body, "model")?;
    let model_id = model_body
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|mid| !mid.is_empty())
        .ok_or_else(|| {
            ApiError::bad(
                "invalid_model",
                "a model entry needs a non-empty `id` field",
            )
        })?;
    let mut entry: ModelEntry = serde_json::from_value(Value::Object(model_body)).map_err(|e| {
        ApiError::bad(
            "config_parse",
            format!("the model entry could not be read: {e}"),
        )
    })?;

    let mut config = state.current_config().await;
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let existed = provider
        .models
        .iter()
        .position(|m| m.id.as_str() == model_id);
    if existed
        .is_some_and(|position| provider.models[position].pricing_model != entry.pricing_model)
        && entry
            .pricing
            .as_ref()
            .is_some_and(|price| price.source == mr_core::model::PricingSource::Bundled)
    {
        entry.pricing = None;
        entry.input_price_per_mtok = None;
        entry.output_price_per_mtok = None;
    }
    mr_core::pricing::apply_reference_price(&id, &mut entry);
    let status = match existed {
        Some(position) => {
            provider.models[position] = entry;
            StatusCode::OK
        }
        None => {
            provider.models.push(entry);
            StatusCode::CREATED
        }
    };
    state.commit_locked(config).await?;

    let config = state.current_config().await;
    let view = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == id)
        .and_then(|p| p.models.iter().find(|m| m.id.as_str() == model_id))
        .ok_or_else(|| ApiError::internal("the saved model could not be read back"))?;
    Ok((
        status,
        Json(
            serde_json::to_value(view).map_err(|e| {
                ApiError::internal(format!("the model could not be serialised: {e}"))
            })?,
        ),
    )
        .into_response())
}

async fn delete_model(
    State(state): State<AppState>,
    Path((id, model_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let position = provider
        .models
        .iter()
        .position(|m| m.id.as_str() == model_id)
        .ok_or_else(|| ApiError::not_found(format!("no model with id {model_id} on {id}")))?;
    provider.models.remove(position);
    state.commit_locked(config).await?;
    Ok(Json(json!({"deleted": model_id})))
}

/// End-to-end model discovery against `GET {base_url}/models`.
///
/// No request body is expected — the panel's sync button sends none — so this handler takes no
/// body extractor; a required `Json` extractor would answer 415 to the panel's own call.
async fn sync_models(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let provider = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;

    let base_url = provider.base_url.clone();
    let auth_kind = provider.auth.clone();

    // Pick the credential the way routing would: an enabled account's secret first, then any
    // account's. The vault lock is taken for the read and released before the network call —
    // holding it across a slow upstream would stall every other mutation.
    let secret_ref = provider
        .accounts
        .iter()
        .filter(|a| a.enabled)
        .find(|a| a.secret_ref.is_some())
        .or_else(|| provider.accounts.iter().find(|a| a.secret_ref.is_some()))
        .and_then(|a| a.secret_ref.clone());
    let secret = match secret_ref {
        Some(vault_id) => {
            let vault = state.vault.lock().await;
            vault
                .get(&vault_id)
                .map_err(|e| ApiError::internal(format!("could not read the vault: {e}")))?
        }
        None => None,
    };
    drop(config);

    let mut url = format!("{}/models", base_url.trim_end_matches('/'));
    let mut headers: Vec<(String, String)> = Vec::new();
    match &auth_kind {
        AuthKind::Bearer => {
            if let Some(secret) = &secret {
                headers.push(("authorization".to_owned(), format!("Bearer {secret}")));
            }
            // No secret: some providers serve `/models` without a credential. If the upstream
            // disagrees, the honest upstream error below says so.
        }
        AuthKind::ApiKeyHeader { header } => {
            let Some(secret) = &secret else {
                return Err(ApiError::bad(
                    "no_credential",
                    "this provider authenticates with an API-key header but no account has a \
                     stored secret; add the key to an account first",
                ));
            };
            headers.push((header.clone(), secret.clone()));
        }
        AuthKind::Header { name, prefix } => {
            let Some(secret) = &secret else {
                return Err(ApiError::bad(
                    "no_credential",
                    "this provider authenticates with a custom header but no account has a \
                     stored secret; add the key to an account first",
                ));
            };
            headers.push((name.clone(), format!("{prefix}{secret}")));
        }
        AuthKind::QueryParam { param } => {
            let Some(secret) = &secret else {
                return Err(ApiError::bad(
                    "no_credential",
                    "this provider authenticates with a query parameter but no account has a \
                     stored secret; add the key to an account first",
                ));
            };
            url = format!("{url}?{param}={}", urlencoding::encode(secret));
        }
        // OAuth credentials are minted per request by the relay; the conductor has no refresh
        // path for them yet. Try unauthenticated and report honestly if the upstream objects.
        AuthKind::OAuth { .. } => {}
        AuthKind::Modal => {
            let Some(secret) = &secret else {
                return Err(ApiError::bad(
                    "no_credential",
                    "this provider authenticates with Modal headers but no account has a \
                     stored secret; add the key to an account first",
                ));
            };
            let Some((key, token_secret)) = secret.split_once('.') else {
                return Err(ApiError::bad(
                    "invalid_credential",
                    "Modal account secrets must be the Token ID.Token Secret pair",
                ));
            };
            headers.push(("modal-key".to_owned(), key.to_owned()));
            headers.push(("modal-secret".to_owned(), token_secret.to_owned()));
        }
    }

    let discovered = fetch_model_list(&url, &headers).await?;

    // Merge. `Manual` entries are the operator's own words and are never overwritten. `Synced`
    // and `Inferred` entries are replaced by what upstream says.
    //
    // The lock is taken here, *after* the network call: the discovery round trip can take
    // seconds, and holding the mutation lock across it would block every other edit. The config
    // is re-read under the lock, so an edit that landed while we were waiting is preserved.
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let provider = config
        .providers
        .iter_mut()
        .find(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let now = Millis::now();
    let mut added = 0usize;
    let mut updated = 0usize;
    let mut kept = 0usize;

    for ModelSummary {
        id: model_id,
        context: discovered_context,
        max_output: max_output_tokens,
        pricing,
    } in discovered
    {
        let override_context = provider
            .max_context
            .and_then(|context| u32::try_from(context).ok());
        let context_length = override_context.or(discovered_context);
        match provider
            .models
            .iter_mut()
            .find(|m| m.id.as_str() == model_id)
        {
            Some(entry) => {
                let price_changed = pricing
                    .as_ref()
                    .is_some_and(|price| mr_core::pricing::apply(entry, price))
                    || (entry.pricing.is_none()
                        && mr_core::pricing::apply_reference_price(&id, entry));
                if entry.source == ModelSource::Manual {
                    updated += usize::from(price_changed);
                    kept += usize::from(!price_changed);
                    continue;
                }
                let changed = entry.context_length != context_length
                    || entry.max_output_tokens != max_output_tokens;
                entry.context_length = context_length.or(entry.context_length);
                entry.max_output_tokens = max_output_tokens.or(entry.max_output_tokens);
                entry.source = ModelSource::Synced;
                entry.synced_at = Some(now);
                if changed || price_changed {
                    updated += 1;
                } else {
                    kept += 1;
                }
            }
            None => {
                let mut entry = ModelEntry {
                    id: model_id.clone(),
                    source: ModelSource::Synced,
                    label: None,
                    context_length,
                    max_output_tokens,
                    capabilities: Vec::new(),
                    input_modalities: Vec::new(),
                    reasoning_levels: Vec::new(),
                    default_reasoning_level: None,
                    reasoning_wire: None,
                    input_price_per_mtok: None,
                    output_price_per_mtok: None,
                    pricing: None,
                    pricing_model: None,
                    request_overrides: None,
                    synced_at: Some(now),
                    hidden: false,
                };
                if let Some(price) = pricing {
                    mr_core::pricing::apply(&mut entry, &price);
                } else {
                    mr_core::pricing::apply_reference_price(&id, &mut entry);
                }
                provider.models.push(entry);
                added += 1;
            }
        }
    }
    let total = provider.models.len();
    provider.models_synced_at = Some(now);
    // `provider` is a borrow of `config`; it simply goes out of scope here (an explicit
    // `drop` on the reference would be a no-op — and clippy says so).

    state.commit_locked(config).await?;

    tracing::info!(provider = %id, added, updated, kept, "model discovery completed");
    Ok(Json(json!({
        "added": added,
        "updated": updated,
        "kept": kept,
        "total": total,
        "synced_at": now,
    })))
}

/// How long model discovery may take per phase (connect+request, then body).
const SYNC_TIMEOUT: Duration = Duration::from_secs(20);

type SyncClient = LegacyClient<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// The HTTP client for discovery: webpki roots (no system-store dependency), ALPN `h2` then
/// `http/1.1`. Construction mirrors `mr-core/src/oauth/flow.rs` and
/// `manarouter-relay/src/upstream.rs` — the same shape everywhere this repo speaks HTTPS.
pub(crate) fn sync_client() -> Result<SyncClient, String> {
    // rustls 0.23 needs its process-wide provider installed once; `ring` matches the features
    // this crate already compiles. `install_default` is idempotent — a later failure means a
    // different provider already won, which is acceptable as long as TLS works process-wide.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let mut tls = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let mut http = HttpConnector::new();
    http.set_nodelay(true);
    http.enforce_http(false);
    let https = HttpsConnector::from((http, std::sync::Arc::new(tls)));
    Ok(LegacyClient::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(2)
        .http2_only(false)
        .build(https))
}

/// `GET {base_url}`, then parse the model list out of the answer.
///
/// Recognised shapes: OpenAI/Anthropic `{"data": [{"id": …}]}` and Google's
/// `{"models": [{"name": "models/…", "inputTokenLimit": …}]}`. Anything else is an upstream
/// error surfaced with its status and a truncated body — never an invented model list.
async fn fetch_model_list(
    url: &str,
    request_headers: &[(String, String)],
) -> ApiResult<Vec<ModelSummary>> {
    // A query-string credential lives in `url`. Anything echoed back to the operator must not,
    // so messages use the scheme+host+path only — the panel shows these strings in a toast.
    let shown_url = url.split('?').next().unwrap_or(url).to_owned();
    let client = sync_client().map_err(ApiError::internal)?;
    let mut builder = hyper::Request::builder()
        .method(Method::GET)
        .uri(url)
        .header(header::ACCEPT, "application/json");
    for (name, value) in request_headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let request = builder
        .body(Full::new(Bytes::new()))
        .map_err(|e| ApiError::internal(format!("could not build the discovery request: {e}")))?;

    let response = match tokio::time::timeout(SYNC_TIMEOUT, client.request(request)).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            return Err(ApiError::upstream(
                StatusCode::BAD_GATEWAY,
                format!("could not reach {shown_url}: {e}"),
            ));
        }
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_timeout",
                format!(
                    "{shown_url} did not answer within {}s",
                    SYNC_TIMEOUT.as_secs()
                ),
            ));
        }
    };
    let status = response.status();
    let collected = match tokio::time::timeout(
        SYNC_TIMEOUT,
        http_body_util::Limited::new(response.into_body(), 8 * 1024 * 1024).collect(),
    )
    .await
    {
        Ok(Ok(collected)) => collected,
        Ok(Err(e)) => {
            return Err(ApiError::upstream(
                StatusCode::BAD_GATEWAY,
                format!("the response body from {shown_url} could not be read: {e}"),
            ));
        }
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::GATEWAY_TIMEOUT,
                "upstream_timeout",
                format!(
                    "the response body from {shown_url} did not finish within {}s",
                    SYNC_TIMEOUT.as_secs()
                ),
            ));
        }
    };
    let bytes = collected.to_bytes();

    if !status.is_success() {
        // An upstream body is untrusted: decode a bounded prefix instead of the whole payload
        // just to print a 512-character excerpt of it.
        let head = &bytes[..bytes.len().min(2048)];
        let snippet: String = String::from_utf8_lossy(head).chars().take(512).collect();
        return Err(ApiError::upstream(
            StatusCode::BAD_GATEWAY,
            format!("the model list request failed with {status}: {snippet}"),
        ));
    }

    parse_model_list(&bytes).ok_or_else(|| {
        ApiError::upstream(
            StatusCode::BAD_GATEWAY,
            format!(
                "{shown_url} answered 2xx but the body was neither an OpenAI/Anthropic `data` list nor \
                 a Google `models` list"
            ),
        )
    })
}

struct ModelSummary {
    id: String,
    context: Option<u32>,
    max_output: Option<u32>,
    pricing: Option<mr_core::model::PricingPlan>,
}

/// One `ModelSummary` per discoverable model.
fn parse_model_list(bytes: &[u8]) -> Option<Vec<ModelSummary>> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    let as_u32 = |value: Option<&Value>| -> Option<u32> {
        value
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
    };
    let mut out = Vec::new();
    if let Some(data) = value.get("data").and_then(Value::as_array) {
        for model in data {
            let Some(id) = model.get("id").and_then(Value::as_str) else {
                continue;
            };
            out.push(ModelSummary {
                id: id.to_owned(),
                context: as_u32(model.get("context_length")),
                max_output: as_u32(model.get("max_output_tokens")),
                pricing: model
                    .get("pricing")
                    .and_then(mr_core::pricing::provider_price),
            });
        }
        return Some(out);
    }
    if let Some(models) = value.get("models").and_then(Value::as_array) {
        for model in models {
            let Some(raw) = model.get("name").and_then(Value::as_str) else {
                continue;
            };
            // Google returns `models/gemini-…`; the router's model ids carry no prefix.
            let id = raw.strip_prefix("models/").unwrap_or(raw);
            out.push(ModelSummary {
                id: id.to_owned(),
                context: as_u32(model.get("inputTokenLimit")),
                max_output: as_u32(model.get("outputTokenLimit")),
                pricing: None,
            });
        }
        return Some(out);
    }
    None
}

// ---------------------------------------------------------------------------
// Combos
// ---------------------------------------------------------------------------

async fn list_combos(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    Ok(Json(json!({"combos": config.combos})))
}

async fn create_combo(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let mut combo_body = object_body(body, "combo")?;
    if combo_body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        combo_body.insert("id".to_owned(), json!(ComboId::generate().to_string()));
    }
    let id = combo_body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let combo: Combo = serde_json::from_value(Value::Object(combo_body))
        .map_err(|e| ApiError::bad("config_parse", format!("the combo could not be read: {e}")))?;

    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if next.combos.iter().any(|c| c.id.as_str() == id) {
        return Err(ApiError::conflict(format!(
            "a combo with id {id} already exists"
        )));
    }
    check_unique_combo_name(&next, &combo.name, None)?;
    next.combos.push(combo);
    state.commit_locked(next).await?;

    let config = state.current_config().await;
    let created = config
        .combos
        .iter()
        .find(|c| c.id.as_str() == id)
        .ok_or_else(|| ApiError::internal("the saved combo could not be read back"))?;
    Ok((
        StatusCode::CREATED,
        Json(
            serde_json::to_value(created).map_err(|e| {
                ApiError::internal(format!("the combo could not be serialised: {e}"))
            })?,
        ),
    )
        .into_response())
}

async fn update_combo(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let mut combo_body = object_body(body, "combo")?;
    combo_body.insert("id".to_owned(), Value::String(id.clone()));
    let combo: Combo = serde_json::from_value(Value::Object(combo_body))
        .map_err(|e| ApiError::bad("config_parse", format!("the combo could not be read: {e}")))?;

    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    let position = next
        .combos
        .iter()
        .position(|c| c.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no combo with id {id}")))?;
    check_unique_combo_name(&next, &combo.name, Some(&id))?;
    next.combos[position] = combo;
    state.commit_locked(next).await?;

    let config = state.current_config().await;
    let updated = config
        .combos
        .iter()
        .find(|c| c.id.as_str() == id)
        .ok_or_else(|| ApiError::internal("the saved combo could not be read back"))?;
    Ok(Json(serde_json::to_value(updated).map_err(|e| {
        ApiError::internal(format!("the combo could not be serialised: {e}"))
    })?))
}

/// The callable name *is* the model name clients will pass — two combos answering to one name
/// would resolve silently to whichever the router picked, so uniqueness is enforced here rather
/// than left to a runtime coin flip.
fn check_unique_combo_name(config: &Config, name: &str, skip_id: Option<&str>) -> ApiResult<()> {
    let duplicate = config
        .combos
        .iter()
        .any(|c| c.name == name && skip_id.map(|skip| c.id.as_str() != skip).unwrap_or(true));
    if duplicate {
        Err(ApiError::conflict(format!(
            "another combo is already callable as {name:?}"
        )))
    } else {
        Ok(())
    }
}

async fn delete_combo(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let position = config
        .combos
        .iter()
        .position(|c| c.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no combo with id {id}")))?;
    config.combos.remove(position);
    state.commit_locked(config).await?;
    Ok(Json(json!({"deleted": id})))
}

// ---------------------------------------------------------------------------
// Aliases
// ---------------------------------------------------------------------------

async fn list_aliases(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    Ok(Json(json!({"aliases": config.aliases})))
}

async fn create_alias(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let mut alias_body = object_body(body, "alias")?;
    // `generated` is reserved for aliases the router mints itself; an operator-created alias is
    // always manual, whatever the body claimed.
    alias_body.insert("generated".to_owned(), Value::Bool(false));
    let from = alias_body
        .get("from")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| ApiError::bad("invalid_alias", "an alias needs a non-empty `from` name"))?;
    let alias: mr_core::Alias = serde_json::from_value(Value::Object(alias_body))
        .map_err(|e| ApiError::bad("config_parse", format!("the alias could not be read: {e}")))?;

    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if next.aliases.iter().any(|a| a.from == from) {
        return Err(ApiError::conflict(format!(
            "an alias named {from:?} already exists"
        )));
    }
    next.aliases.push(alias);
    state.commit_locked(next).await?;

    let config = state.current_config().await;
    let created = config
        .aliases
        .iter()
        .find(|a| a.from == from)
        .ok_or_else(|| ApiError::internal("the saved alias could not be read back"))?;
    Ok((
        StatusCode::CREATED,
        Json(
            serde_json::to_value(created).map_err(|e| {
                ApiError::internal(format!("the alias could not be serialised: {e}"))
            })?,
        ),
    )
        .into_response())
}

async fn delete_alias(
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let position = config
        .aliases
        .iter()
        .position(|a| a.from == name)
        .ok_or_else(|| ApiError::not_found(format!("no alias named {name:?}")))?;
    config.aliases.remove(position);
    state.commit_locked(config).await?;
    Ok(Json(json!({"deleted": name})))
}

// ---------------------------------------------------------------------------
// Client keys
// ---------------------------------------------------------------------------

async fn list_keys(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let keys: Vec<Value> = config
        .client_keys
        .iter()
        .map(key_view)
        .collect::<ApiResult<Vec<Value>>>()?;
    Ok(Json(json!({"keys": keys, "profiles": config.people.iter()
        .map(|profile| json!({"tag": profile.tag, "label": profile.label}))
        .collect::<Vec<_>>()})))
}

async fn create_key(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let _mutation = state.mutation_lock.lock().await;
    let mut key_body = object_body(body, "key")?;
    // Minting happens here, in one place: the plaintext exists only in this response, the config
    // receives only its hash and prefix. Any `key`/`key_hash` the body carried is discarded.
    key_body.remove("key");
    key_body.remove("key_hash");
    key_body.remove("prefix");
    if key_body
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .is_none()
    {
        key_body.insert("id".to_owned(), json!(ClientKeyId::generate().to_string()));
    }
    let id = key_body
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let plaintext = generate_client_key();
    key_body.insert("key_hash".to_owned(), Value::String(sha256_hex(&plaintext)));
    key_body.insert("prefix".to_owned(), Value::String(key_prefix(&plaintext)));

    let key: ClientKey = serde_json::from_value(Value::Object(key_body)).map_err(|e| {
        ApiError::bad(
            "config_parse",
            format!("the client key could not be read: {e}"),
        )
    })?;

    let mut next = state.current_config().await;
    if next.client_keys.iter().any(|k| k.id.as_str() == id) {
        return Err(ApiError::conflict(format!(
            "a client key with id {id} already exists"
        )));
    }
    next.client_keys.push(key);
    state.commit_locked(next).await?;

    let config = state.current_config().await;
    let created = config
        .client_keys
        .iter()
        .find(|k| k.id.as_str() == id)
        .ok_or_else(|| ApiError::internal("the saved client key could not be read back"))?;
    let mut view = key_view(created)?;
    if let Some(obj) = view.as_object_mut() {
        // The one and only time the plaintext is ever emitted.
        obj.insert("key".to_owned(), Value::String(plaintext));
    }
    Ok((StatusCode::CREATED, Json(view)).into_response())
}

async fn update_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let key_body = object_body(body, "key")?;

    let mut next = state.current_config().await;
    let position = next
        .client_keys
        .iter()
        .position(|k| k.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no client key with id {id}")))?;
    let current = &next.client_keys[position];
    let mut merged = serde_json::to_value(current)
        .map_err(|e| ApiError::internal(format!("the client key could not be read: {e}")))?
        .as_object()
        .cloned()
        .ok_or_else(|| ApiError::internal("the client key is not an object"))?;
    // Immutable identity and credential material always come from the stored record, never input.
    for protected in ["id", "key_hash", "prefix"] {
        merged.remove(protected);
    }
    for (name, value) in key_body {
        if matches!(name.as_str(), "id" | "key_hash" | "prefix" | "key") {
            continue;
        }
        merged.insert(name, value);
    }
    merged.insert("id".to_owned(), json!(current.id));
    merged.insert("key_hash".to_owned(), json!(current.key_hash));
    if let Some(prefix) = &current.prefix {
        merged.insert("prefix".to_owned(), json!(prefix));
    }
    let key: ClientKey = serde_json::from_value(Value::Object(merged)).map_err(|err| {
        ApiError::bad(
            "config_parse",
            format!("the client key could not be read: {err}"),
        )
    })?;
    next.client_keys[position] = key;
    state.commit_locked(next).await?;

    let config = state.current_config().await;
    let updated = config
        .client_keys
        .iter()
        .find(|k| k.id.as_str() == id)
        .ok_or_else(|| ApiError::internal("the saved client key could not be read back"))?;
    Ok(Json(key_view(updated)?))
}

/// Rotate one client key in place. Its stable id and policy remain; the prior plaintext stops
/// authenticating as soon as the committed hash replaces it. The new plaintext is returned once.
async fn rotate_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    let key = next
        .client_keys
        .iter_mut()
        .find(|key| key.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no client key with id {id}")))?;
    let plaintext = generate_client_key();
    key.key_hash = sha256_hex(&plaintext);
    key.prefix = Some(key_prefix(&plaintext));
    let rotated = key.clone();
    state.commit_locked(next).await?;

    let mut view = key_view(&rotated)?;
    if let Some(obj) = view.as_object_mut() {
        obj.insert("key".to_owned(), Value::String(plaintext));
    }
    Ok(Json(view))
}

async fn delete_key(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let position = config
        .client_keys
        .iter()
        .position(|k| k.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no client key with id {id}")))?;
    config.client_keys.remove(position);
    state.commit_locked(config).await?;

    // After the commit, as everywhere: the config no longer references the id, so the vault
    // entry can only be an orphan now.
    state.delete_secret(&client_key_secret_id(&id)).await;
    Ok(Json(json!({"deleted": id})))
}

// ---------------------------------------------------------------------------
// Documentation
// ---------------------------------------------------------------------------

async fn list_docs(State(state): State<AppState>) -> Json<Value> {
    let dir = state.dirs.docs.as_deref();
    let mut docs = Vec::new();
    if let Some(dir) = dir {
        for prefix in ["", "guides/"] {
            let Ok(entries) = std::fs::read_dir(dir.join(prefix)) else {
                continue;
            };
            for entry in entries.flatten() {
                let name = entry.file_name();
                let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(".md")) else {
                    continue;
                };
                let name = format!("{prefix}{stem}");
                let Ok(path) = resolve_doc(Some(dir), &name) else {
                    continue;
                };
                let Ok(markdown) = std::fs::read_to_string(path) else {
                    continue;
                };
                let title = markdown
                    .lines()
                    .find_map(|line| line.trim().strip_prefix("# "));
                docs.push((name.clone(), title.unwrap_or(&name).to_owned()));
            }
        }
    }
    docs.sort_by(|a, b| (a.0 != "index", &a.0).cmp(&(b.0 != "index", &b.0)));
    Json(json!({"docs": docs.into_iter().map(|(name, title)| {
        json!({"name": name, "title": title})
    }).collect::<Vec<_>>()}))
}

async fn get_doc(
    State(state): State<AppState>,
    name: Result<Path<String>, PathRejection>,
) -> ApiResult<Response> {
    let name = name.map_err(|_| ApiError::not_found("no such document"))?.0;
    let path = resolve_doc(state.dirs.docs.as_deref(), &name)?;
    let text = std::fs::read_to_string(&path).map_err(|e| {
        ApiError::not_found(format!("the document {name:?} could not be read: {e}"))
    })?;
    Ok(text_response(
        StatusCode::OK,
        "text/markdown; charset=utf-8",
        text,
    ))
}

/// Serve only Markdown in the manual root and its guides directory.
fn resolve_doc(dir: Option<&FsPath>, name: &str) -> ApiResult<std::path::PathBuf> {
    let missing = || ApiError::not_found("no such document");
    let (parent, name) = name
        .strip_prefix("guides/")
        .map_or(("", name), |name| ("guides", name));
    let stem = name.strip_suffix(".md").unwrap_or(name);
    if stem.is_empty()
        || !stem
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(missing());
    }
    let root = std::fs::canonicalize(dir.ok_or_else(missing)?).map_err(|_| missing())?;
    let path = root.join(parent).join(format!("{stem}.md"));
    let resolved = std::fs::canonicalize(&path).map_err(|_| missing())?;
    if resolved != path || !resolved.is_file() {
        return Err(missing());
    }
    Ok(resolved)
}

// ---8<--- tests appended below ---

#[cfg(test)]
mod tests {
    use super::*;

    /// The degraded lock must open for exactly the two ways out, and close for everything else.
    ///
    /// The bug this exists for: a degraded panel accepted `PUT /api/config` and wrote its
    /// in-memory *defaults* over a real 60-provider file (measured: providers 60 to 0). The
    /// configuration was not edited, it was replaced. These two paths are the recovery surface and
    /// must stay usable; every other writer is refused while the panel is holding defaults.
    #[test]
    fn the_degraded_lock_exempts_only_the_recovery_paths() {
        assert!(exempt_from_degraded_lock("/api/config/fix"));
        assert!(exempt_from_degraded_lock("/api/restart"));
        assert!(!exempt_from_degraded_lock("/api/config"));
        assert!(!exempt_from_degraded_lock("/api/config/raw"));
        assert!(!exempt_from_degraded_lock("/api/providers"));
        assert!(!exempt_from_degraded_lock("/api/keys"));
    }

    /// The panel's own payload for a new provider: no accounts yet, to be added in the drawer
    /// right after. `create_provider` must accept it, or the documented flow is impossible.
    #[test]
    fn a_provider_born_without_accounts_is_accepted_by_the_create_validator() {
        let previous = Config::default();
        let mut next = previous.clone();
        let provider: mr_core::model::Provider = serde_json::from_value(serde_json::json!({
            "id": "nvidia",
            "label": "NVIDIA NIM",
            "dialect": "open-ai",
            "base_url": "https://integrate.api.nvidia.com/v1",
            "auth": {"type": "bearer"}
        }))
        .expect("the panel's provider body deserialises");
        next.providers.push(provider);

        let problems = validate_new_provider(&previous, &next, "nvidia");
        assert!(problems.is_empty(), "unexpected problems: {problems:?}");
    }

    /// A provider created with a genuinely broken field is still refused.
    #[test]
    fn a_provider_created_with_a_bad_base_url_is_still_refused() {
        let previous = Config::default();
        let mut next = previous.clone();
        let provider: mr_core::model::Provider = serde_json::from_value(serde_json::json!({
            "id": "broken",
            "label": "Broken",
            "dialect": "open-ai",
            "base_url": "ftp://nope",
            "auth": {"type": "bearer"}
        }))
        .expect("provider deserialises");
        next.providers.push(provider);

        let problems = validate_new_provider(&previous, &next, "broken");
        assert!(
            problems.iter().any(|p| p.contains("base_url")),
            "expected a base_url problem, got {problems:?}"
        );
    }

    /// An OAuth provider whose login can never start is refused, with the reason pinned to the
    /// auth field.
    ///
    /// This is the bug as the operator met it: the panel filled the auth kind in from a preset but
    /// not the platform, the API accepted the body, and the router then answered "Connect" with a
    /// login for a platform id that does not exist. Refusing to save is the only answer that does
    /// not leave a provider behind which looks configured and cannot work.
    #[tokio::test]
    async fn an_oauth_provider_without_a_registered_platform_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, _config_path) = state_in(dir.path());
        let cases = [
            (json!({"type": "oauth"}), "oauth_platform_missing"),
            (
                json!({"type": "oauth", "platform": ""}),
                "oauth_platform_missing",
            ),
            (
                json!({"type": "oauth", "platform": "   "}),
                "oauth_platform_missing",
            ),
            (
                json!({"type": "oauth", "platform": "definitely-not-a-platform"}),
                "oauth_platform_unknown",
            ),
        ];
        for (auth, expected) in cases {
            let body = json!({
                "id": "cursor",
                "label": "Cursor",
                "dialect": "cursor",
                "base_url": "https://api2.cursor.sh",
                "capabilities": ["chat"],
                "auth": auth,
            });
            let response = router(state.clone())
                .oneshot(
                    HttpRequest::builder()
                        .method(Method::POST)
                        .uri("/api/providers")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .expect("request"),
                )
                .await
                .expect("router responded");
            let status = response.status();
            let bytes = response
                .into_body()
                .collect()
                .await
                .expect("body")
                .to_bytes();
            let body: Value = serde_json::from_slice(&bytes).expect("json body");
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "expected a refusal, got {status}: {body}"
            );
            assert_eq!(body["error"]["code"], expected, "unexpected code: {body}");
            assert_eq!(
                body["error"]["details"][0]["field"], "auth",
                "the panel pins this next to the auth picker: {body}"
            );
            assert!(
                body["error"]["details"][0]["message"]
                    .as_str()
                    .is_some_and(|m| !m.is_empty()),
                "a field error with no message cannot be shown: {body}"
            );
        }
        assert_eq!(
            state.current_config().await.providers.len(),
            0,
            "a refused create must not have saved anything"
        );

        // The same body with the platform the panel now fills in is accepted, so the rule cannot
        // be passing by refusing everything.
        let body = json!({
            "id": "cursor",
            "label": "Cursor",
            "dialect": "cursor",
            "base_url": "https://api2.cursor.sh",
            "capabilities": ["chat"],
            "auth": {"type": "oauth", "platform": "cursor"},
        });
        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::POST)
                    .uri("/api/providers")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("router responded");
        assert_eq!(
            response.status(),
            StatusCode::CREATED,
            "a provider naming a registered platform must be accepted"
        );
        assert_eq!(state.current_config().await.providers.len(), 1);
    }

    /// The drawer decides which login to show from this list alone. A flow that is offered but
    /// cannot start, or a default that is not in `flows`, strands the operator with no way to sign
    /// in — so the contract is asserted here rather than discovered in the UI.
    #[tokio::test]
    async fn every_platform_declares_a_default_flow_it_can_actually_finish() {
        let Json(body) = oauth_platforms().await;
        let platforms = body["platforms"].as_array().expect("a platforms array");
        assert!(!platforms.is_empty());

        for platform in platforms {
            let id = platform["id"].as_str().expect("an id");
            let flow = platform["flow"].as_str().expect("a default flow");
            let flows: Vec<&str> = platform["flows"]
                .as_array()
                .expect("a flows array")
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(!flows.is_empty(), "{id} offers no way to log in");
            assert!(
                flows.contains(&flow),
                "{id} defaults to {flow}, which is not one of {flows:?}"
            );
        }

        let find = |id: &str| {
            platforms
                .iter()
                .find(|p| p["id"] == id)
                .unwrap_or_else(|| panic!("{id} must be registered"))
        };
        // Claude has no loopback and no device grant: the code comes back from Anthropic's own
        // page, so `paste` is the only flow it can offer and the only one it may default to.
        let claude = find("claude");
        assert_eq!(claude["flow"], "paste");
        assert_eq!(claude["flows"], serde_json::json!(["paste"]));
        // Codex is the counter-example that proves the list is per-platform rather than a constant.
        let codex = find("openai-codex");
        assert_eq!(codex["flow"], "browser");
        assert!(codex["flows"]
            .as_array()
            .expect("a flows array")
            .contains(&serde_json::json!("device")));
        // Mistral Vibe is the one platform whose two flows mint different credentials, so its
        // default is not cosmetic: the screen login yields a platform API key the relay can
        // present on every request, while the loopback OIDC flow yields an ID token that
        // Mistral's chat surface answered 401 in every probe. (The billing bucket itself is
        // decided by the request body's `metadata` block, not by the credential — but only the
        // API key has ever been seen to complete a request.)
        let vibe = find("mistral-vibe-api");
        assert_eq!(
            vibe["flow"], "screen",
            "a Vibe sign-in must default to the flow whose credential completes a request"
        );
        assert!(
            vibe["flows"]
                .as_array()
                .expect("a flows array")
                .contains(&serde_json::json!("browser")),
            "the OIDC sign-in stays offered, just not as the default"
        );
    }

    #[test]
    fn a_provider_view_offers_the_dialects_levels_and_marks_the_models_own() {
        // The panel's two pickers read exactly these fields. If they were computed again in the
        // panel, the UI and the validator could disagree about what a dialect can send.
        let provider: Provider = serde_json::from_value(json!({
            "id": "p1",
            "dialect": "open-ai",
            "base_url": "https://api.example.test/v1",
            "capabilities": ["chat", "reasoning"],
            "models": [{"id": "m1", "reasoning_levels": ["low", "high"]}]
        }))
        .expect("provider deserialises");

        let view = provider_view(&provider, mr_core::dialect::ReasoningLevel::Medium)
            .unwrap_or_else(|_| panic!("the provider view could not be built"));
        let entry = &view["models"][0];
        assert_eq!(
            entry["dialect_reasoning_levels"],
            json!(["none", "minimal", "low", "medium", "high", "xhigh"]),
            "the dialect offers its own vocabulary, not the whole ladder"
        );
        assert_eq!(
            entry["effective_reasoning_levels"],
            json!(["low", "high"]),
            "the model's declared list wins"
        );
        assert_eq!(
            entry["effective_default_reasoning_level"], "high",
            "the configured default is not offered, so the model's ceiling is what runs"
        );
    }

    use crate::auth::PanelAuth;
    use crate::state::{ServeDirs, StateFiles};
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use mr_core::dialect::Dialect;
    use mr_core::model::{Account, Provider};
    use tower::ServiceExt;

    /// A flattened VALIDATION_REQUIRED refusal maps to the dedicated code with the
    /// verification page in details - the structured channel the panel link is rendered
    /// from. A message without the marker keeps the plain oauth_error shape, unchanged.
    #[test]
    fn a_verification_refusal_maps_to_code_and_details_and_a_plain_one_does_not() {
        let marked = oauth_flow_error(
            String::from(
                "invalid state: oauth[verification-required;https://accounts.google.com/signin/continue?verify=opus] Cloud Code refused this account before onboarding with VALIDATION_REQUIRED; verification page: https://accounts.google.com/signin/continue?verify=opus",
            ),
        );
        assert_eq!(marked.code, "oauth_verification_required");
        assert_eq!(marked.status, StatusCode::BAD_GATEWAY);
        let detail = marked.details.first().expect("the URL detail must travel");
        assert_eq!(
            detail["verification_url"],
            "https://accounts.google.com/signin/continue?verify=opus"
        );
        assert_eq!(detail["code"], "oauth_verification_required");
        assert!(detail["message"]
            .as_str()
            .expect("detail message")
            .contains("retry the login"));
        let plain = oauth_flow_error("device authorization expired; start again".to_owned());
        assert_eq!(plain.code, "oauth_error");
        assert!(plain.details.is_empty(), "no detail without the marker");
    }

    /// State on a private temp directory: no test may touch the real installation.
    fn state_in(dir: &std::path::Path) -> (AppState, std::path::PathBuf) {
        let config_path = dir.join("config.json");
        let config = Config::default();
        config.save(&config_path).expect("write the initial config");
        let state = AppState::new(
            config,
            StateFiles {
                config_path: config_path.clone(),
                snapshot_path: dir.join("routes.snapshot"),
                database_path: dir.join("state.sqlite"),
                dirs: ServeDirs {
                    panel: None,
                    docs: None,
                },
            },
            PanelAuth::resolve("127.0.0.1", None, false).expect("loopback panel"),
            20900,
            20901,
        )
        .expect("build state");
        (state, config_path)
    }

    fn config_with_provider(label: &str) -> Config {
        let mut config = Config::default();
        let mut provider = Provider::new("example", Dialect::OpenAi, "https://api.example.test/v1");
        provider.label = Some(label.to_owned());
        provider.accounts.push(Account::new("test account"));
        config.providers.push(provider);
        config
    }

    /// A PUT carrying only the renamed field must not be refused for the fields it did not
    /// carry. This is the bug as the operator met it: the panel's rename sent `{label}` alone,
    /// the handler deserialized the body *alone*, and serde answered "missing field `dialect`"
    /// — a field the edit never touched. The body is a partial edit of the stored provider, so
    /// it is overlaid onto the stored one before deserialization.
    /// Two concurrent edits must not silently discard one another.
    ///
    /// Every mutating handler reads `current_config()`, edits a copy, and commits it. `commit`
    /// takes the mutation lock, but that locks only the *write*: two requests can both read the
    /// same version, both edit their own copy, and then commit in sequence - the second commit
    /// writing a config built from the stale read and erasing the first edit. The lock has to
    /// span the read as well as the write, which is what `commit_locked` is for.
    ///
    /// This drives the real handler pair through the router: two models added to the same
    /// provider at once. Under the lost-update race only one survives.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_edits_do_not_discard_each_other() {
        for attempt in 0..24 {
            let dir = tempfile::tempdir().expect("temp dir");
            let (state, _path) = state_in(dir.path());
            state
                .commit(config_with_provider("Original"))
                .await
                .expect("seed");

            let a = {
                let state = state.clone();
                tokio::spawn(async move {
                    router(state)
                        .oneshot(
                            HttpRequest::builder()
                                .method(Method::POST)
                                .uri("/api/providers/example/models")
                                .header("content-type", "application/json")
                                .body(Body::from(json!({"id": "model-a"}).to_string()))
                                .expect("request a"),
                        )
                        .await
                        .expect("a responded")
                        .status()
                })
            };
            let b = {
                let state = state.clone();
                tokio::spawn(async move {
                    router(state)
                        .oneshot(
                            HttpRequest::builder()
                                .method(Method::POST)
                                .uri("/api/providers/example/models")
                                .header("content-type", "application/json")
                                .body(Body::from(json!({"id": "model-b"}).to_string()))
                                .expect("request b"),
                        )
                        .await
                        .expect("b responded")
                        .status()
                })
            };
            let (sa, sb) = (a.await.expect("join a"), b.await.expect("join b"));
            assert!(sa.is_success(), "attempt {attempt}: a answered {sa}");
            assert!(sb.is_success(), "attempt {attempt}: b answered {sb}");

            let stored = state.current_config().await;
            let ids: Vec<String> = stored
                .providers
                .iter()
                .find(|p| p.id.as_str() == "example")
                .expect("the provider survives")
                .models
                .iter()
                .map(|m| m.id.to_string())
                .collect();
            assert!(
                ids.contains(&"model-a".to_string()) && ids.contains(&"model-b".to_string()),
                "attempt {attempt}: a concurrent edit was lost, stored models: {ids:?}"
            );
        }
    }
    #[tokio::test]
    async fn a_partial_provider_put_keeps_the_fields_it_does_not_carry() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, _config_path) = state_in(dir.path());
        state
            .commit(config_with_provider("Original"))
            .await
            .expect("seed");

        let body = json!({"label": "Renamed"});
        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PUT)
                    .uri("/api/providers/example")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("router responded");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let view: Value = serde_json::from_slice(&bytes).expect("json body");
        assert_eq!(
            status,
            StatusCode::OK,
            "the rename-only PUT must save, got {status}: {view}"
        );

        let stored = state.current_config().await;
        let provider = stored
            .providers
            .iter()
            .find(|p| p.id.as_str() == "example")
            .expect("the provider is still there");
        assert_eq!(provider.label.as_deref(), Some("Renamed"));
        assert_eq!(
            provider.dialect,
            Dialect::OpenAi,
            "untouched fields survive"
        );
        assert_eq!(
            provider.base_url, "https://api.example.test/v1",
            "untouched fields survive"
        );
        assert_eq!(provider.accounts.len(), 1, "accounts survive a rename");
    }

    /// An unknown provider id is still reported, not silently fabricated by the merge.
    #[tokio::test]
    async fn a_put_to_a_missing_provider_is_still_not_found() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, _config_path) = state_in(dir.path());

        let body = json!({"label": "Ghost"});
        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PUT)
                    .uri("/api/providers/nope")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            )
            .await
            .expect("router responded");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// The wiring, not just the method.
    ///
    /// `state.rs` proves `reload_from_disk` is correct in isolation. This proves it is actually
    /// *called* on a read — which is the part the original bug was made of. `hedge_decide` and the
    /// Responses dialect arms were both once correct and unreachable, and a unit test on the
    /// function would not have noticed either.
    #[tokio::test]
    async fn a_get_adopts_an_external_write_before_the_handler_reads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, config_path) = state_in(dir.path());

        // A `GET /api/providers` served before any external edit sees nothing.
        let body = get_providers(&state).await;
        assert_eq!(body["providers"].as_array().expect("array").len(), 0);

        // Exactly what `mr migrate omniroute` / `mr provider add` do: write the file directly.
        config_with_provider("written by another process")
            .save(&config_path)
            .expect("external write");

        // No restart, no commit, no explicit reload — just a read through the router.
        let body = get_providers(&state).await;
        let providers = body["providers"].as_array().expect("array");
        assert_eq!(
            providers.len(),
            1,
            "the read must have adopted the external write"
        );
        assert_eq!(
            providers[0]["label"].as_str(),
            Some("written by another process")
        );
    }

    /// The reported bug, at the level the operator actually hits it.
    ///
    /// Deleting the last account of a provider used to answer 400 `validation_failed` — "Delete
    /// failed" in the panel — because the delete introduces the "has no accounts" problem. That
    /// problem is one of `mr_core::config::is_advisory`, so it must be a warning: the delete goes
    /// through, and the advisory travels in the response instead of being swallowed.
    #[tokio::test]
    async fn deleting_the_last_account_succeeds_and_carries_the_advisory() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, _config_path) = state_in(dir.path());
        let seeded = config_with_provider("only account");
        let account_id = seeded.providers[0].accounts[0].id.to_string();
        state.commit(seeded).await.expect("seed the provider");

        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::DELETE)
                    .uri(format!("/api/providers/example/accounts/{account_id}"))
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router responded");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("json body");

        assert_eq!(
            status,
            StatusCode::OK,
            "the delete must succeed, got {status}: {body}"
        );
        assert_eq!(body["deleted"].as_str(), Some(account_id.as_str()));
        let warnings = body["warnings"].as_array().expect("a warnings array");
        assert_eq!(warnings.len(), 1, "one advisory: {body}");
        let warning = warnings[0].as_str().expect("a warning string");
        assert!(
            mr_core::config::is_advisory(warning),
            "the warning must be the advisory class this path tolerates, got {warning:?}"
        );

        // And it really happened: the provider is still there, without accounts.
        let config = state.current_config().await;
        assert_eq!(config.providers.len(), 1);
        assert!(config.providers[0].accounts.is_empty());
    }

    /// A successful save with nothing to warn about must not grow the response shape.
    ///
    /// The panel and `mr` both read this body as the configuration; a `warnings: []` key on every
    /// ordinary save would be a shape change for no reason.
    #[tokio::test]
    async fn an_ordinary_config_save_gains_no_warnings_key() {
        let dir = tempfile::tempdir().expect("temp dir");
        let (state, _path) = state_in(dir.path());

        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::PUT)
                    .uri("/api/config/raw")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&config_with_provider("no advisory")).expect("body"),
                    ))
                    .expect("request"),
            )
            .await
            .expect("router responded");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("json body");

        assert_eq!(status, StatusCode::OK, "save must succeed: {body}");
        assert!(
            body.get("warnings").is_none(),
            "a clean save carries no warnings key: {body}"
        );
        assert_eq!(body["providers"][0]["label"].as_str(), Some("no advisory"));
    }

    async fn get_providers(state: &AppState) -> Value {
        let response = router(state.clone())
            .oneshot(
                HttpRequest::builder()
                    .method(Method::GET)
                    .uri("/api/providers")
                    .body(Body::empty())
                    .expect("request"),
            )
            .await
            .expect("router responded");
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes();
        serde_json::from_slice(&bytes).expect("json body")
    }
}
