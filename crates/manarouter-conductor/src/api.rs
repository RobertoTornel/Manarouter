use std::net::SocketAddr;
use std::path::Path as FsPath;
use std::sync::OnceLock;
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

use crate::auth::{
    cookie_value, hash_password, host_is_acceptable, is_remote_exposed, origin_is_acceptable,
    SESSION_COOKIE, SESSION_TTL,
};
use crate::state::{AppState, CommitError, VaultTx};
use crate::{activity_api, gpu_api, lane_kaggle, models_api, peers_api, quota_api, updates_api};

pub const RELAY_ROOT_PATH: &str = "/v1";

fn is_relay_path(path: &str) -> bool {
    path == RELAY_ROOT_PATH || path.starts_with("/v1/")
}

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

pub fn router(state: AppState) -> Router {
    guarded_router(state.clone()).with_state(state)
}

pub(crate) fn guarded_router(state: AppState) -> Router<AppState> {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/session", get(session))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/password", post(change_password))
        .route("/api/oauth", get(oauth_platforms))
        .route("/api/oauth/{platform}/authorize", post(oauth_authorize))
        .route("/api/oauth/{platform}/device-code", post(oauth_device_code))
        .route("/api/oauth/{platform}/screen", post(oauth_screen_start))
        .route("/api/oauth/{platform}/paste", post(oauth_paste_start))
        .route("/api/oauth/sessions/{id}", delete(oauth_cancel))
        .route("/api/oauth/sessions/{id}/poll", post(oauth_poll))
        .route("/api/oauth/sessions/{id}/complete", post(oauth_complete))
        .route(
            "/api/oauth/sessions/{id}/redirect",
            post(oauth_submit_redirect),
        )
        .route("/api/config", get(get_config).put(put_config))
        .route("/api/config/quota/display", put(put_quota_display))
        .route("/api/config/validate", get(config_validate))
        .route("/api/config/problems", get(config_problems))
        .route("/api/config/fix", post(apply_config_fix))
        .route("/api/config/raw", get(get_config_raw).put(put_config_raw))
        .route("/api/ports", get(get_ports).put(put_ports))
        .route("/api/restart", post(request_restart))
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
        .route("/api/combos", get(list_combos).post(create_combo))
        .route("/api/combos/{id}", put(update_combo).delete(delete_combo))
        .route("/api/aliases", get(list_aliases).post(create_alias))
        .route("/api/aliases/{name}", delete(delete_alias))
        .route("/api/keys", get(list_keys).post(create_key))
        .route("/api/keys/{id}", put(update_key).delete(delete_key))
        .route("/api/keys/{id}/rotate", post(rotate_key))
        .route("/api/keys/{id}/regenerate", post(rotate_key))
        .route("/api/docs", get(list_docs))
        .route("/api/docs/{*name}", get(get_doc))
        .merge(quota_api::routes())
        .merge(models_api::routes())
        .merge(activity_api::routes())
        .merge(gpu_api::routes())
        .merge(lane_kaggle::routes())
        .merge(peers_api::routes())
        .merge(updates_api::routes())
        .merge(crate::colab_api::routes(
            crate::colab_api::ColabState::with_vault_resolver(state.vault.clone()).with_login(
                std::sync::Arc::new(state.oauth_sessions.clone()),
                state.vault.clone(),
            ),
        ))
        .route(RELAY_ROOT_PATH, any(wrong_port))
        .route("/v1/{*rest}", any(wrong_port))
        .route("/api", any(api_not_found))
        .route("/api/", any(api_not_found))
        .route("/api/{*rest}", any(api_not_found))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
}

fn exempt_from_degraded_lock(path: &str) -> bool {
    matches!(
        path,
        "/api/config/fix" | "/api/restart" | "/api/login" | "/api/logout"
    )
}

async fn guard(State(state): State<AppState>, req: Request, next: Next) -> Response {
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
    let is_mutation = matches!(
        method,
        Method::POST | Method::PUT | Method::DELETE | Method::PATCH
    );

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

    if state.startup_error().is_some()
        && is_mutation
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

    if is_mutation && !is_relay_path(&path) {
        let headers = req.headers();
        if let Some(fetch_site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if fetch_site.eq_ignore_ascii_case("cross-site") {
                return ApiError::forbidden(
                    "origin_rejected",
                    "cross-site state-changing requests are refused",
                )
                .into_response();
            }
        }
        let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
        let referer = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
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

    if method == Method::GET {
        state.reload_from_disk().await;
    }

    next.run(req).await
}

fn exempt_from_auth(method: &Method, path: &str) -> bool {
    (method == Method::GET && (path == "/api/health" || path == "/api/session"))
        || (method == Method::POST && (path == "/api/login" || path == "/api/logout"))
        || (method == Method::POST
            && matches!(
                path,
                "/api/peers/rpc/join"
                    | "/api/peers/rpc/heartbeat"
                    | "/api/peers/rpc/push"
                    | "/api/peers/rpc/promote"
            ))
        || (method == Method::GET && path == "/api/peers/rpc/bundle")
}

fn host_port(headers: &HeaderMap) -> Option<u16> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let authority: axum::http::uri::Authority = host.parse().ok()?;
    authority.port_u16()
}

fn is_trusted_control_peer(peer: SocketAddr) -> bool {
    let ip = peer.ip().to_canonical();
    if ip.is_loopback() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => {
            let octets = v4.octets();
            octets[0] == 100 && (64..=127).contains(&octets[1])
        }
        std::net::IpAddr::V6(_) => false,
    }
}

pub fn api_not_found_response() -> Response {
    ApiError::not_found("no such control-plane endpoint").into_response()
}

async fn api_not_found() -> Response {
    api_not_found_response()
}

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: String,
    message: String,
    details: Vec<Value>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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

    pub(crate) fn with_details(mut self, details: Vec<Value>) -> Self {
        self.details = details;
        self
    }

    pub(crate) fn bad(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, code, message)
    }

    fn forbidden(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self::new(StatusCode::FORBIDDEN, code, message)
    }

    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message)
    }

    pub(crate) fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    pub(crate) fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "already_exists", message)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal", message)
    }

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
            CommitError::Validation(_) => {
                ApiError::bad("validation_failed", err.message()).with_details(err.details())
            }
            CommitError::Save(_) => ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "save_failed",
                "the configuration could not be saved; the previous one is still in effect",
            ),
        }
    }
}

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
            Err(rejection) => Err(ApiError::bad("invalid_json", rejection.to_string())),
        }
    }
}

pub(crate) fn object_body(body: Value, what: &str) -> ApiResult<Map<String, Value>> {
    match body {
        Value::Object(map) => Ok(map),
        _ => Err(ApiError::bad(
            "invalid_body",
            format!("the {what} body must be a JSON object"),
        )),
    }
}

pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sha256_hex(text: &str) -> String {
    sha256_bytes(text.as_bytes())
}

pub(crate) fn relay_control_url(state: &AppState, path: &str) -> String {
    format!("http://127.0.0.1:{}{path}", state.running_relay_port())
}

fn key_prefix(plaintext: &str) -> String {
    plaintext.chars().take(7).collect()
}

fn generate_client_key() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 25];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("mr-{hex}")
}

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

fn redact_headers(headers: &mut Map<String, Value>) {
    for (name, value) in headers.iter_mut() {
        let Some(text) = value.as_str() else { continue };
        if header_looks_secret(name) || looks_like_a_credential(text) {
            *value = Value::String(fingerprint(text));
        }
    }
}

fn redact_config(config: &Config) -> ApiResult<Value> {
    let mut value = serde_json::to_value(config).map_err(|e| {
        ApiError::internal(format!("the configuration could not be serialised: {e}"))
    })?;
    let Some(obj) = value.as_object_mut() else {
        return Err(ApiError::internal(
            "the configuration did not serialise as a JSON object",
        ));
    };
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
        "applies_on": "next_restart",
        "restart_pending": restart_pending,
    })
}

fn text_response(status: StatusCode, content_type: &'static str, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, content_type)], body).into_response()
}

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

fn clear_cookie(secure: bool) -> String {
    let mut cookie = format!("{SESSION_COOKIE}=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0");
    if secure {
        cookie.push_str("; Secure");
    }
    cookie
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct DirectTls;

pub(crate) fn request_is_https(
    headers: &HeaderMap,
    uri: &Uri,
    direct_tls: bool,
    peer_ip: Option<std::net::IpAddr>,
) -> bool {
    let trusted_proxy = peer_ip.is_some_and(|ip| ip.is_loopback());
    let forwarded = trusted_proxy
        && headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("https"));
    direct_tls || forwarded || uri.scheme_str() == Some("https")
}

fn append_cookie(response: &mut Response, cookie: &str) -> ApiResult<()> {
    let value = HeaderValue::from_str(cookie)
        .map_err(|e| ApiError::internal(format!("the session cookie could not be built: {e}")))?;
    response.headers_mut().append(header::SET_COOKIE, value);
    Ok(())
}

fn session_token(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::COOKIE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| cookie_value(v, SESSION_COOKIE))
        .map(str::to_owned)
}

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
                Some(_) => {}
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

async fn prepare_provider_fields(
    state: &AppState,
    tx: &mut VaultTx,
    provider: &mut Value,
    current: &Config,
) -> ApiResult<()> {
    let Some(provider_id) = provider
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        return Ok(());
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
    Ok(())
}

async fn prepare_provider(
    state: &AppState,
    tx: &mut VaultTx,
    provider: &mut Value,
    current: &Config,
) -> ApiResult<mr_core::Provider> {
    prepare_provider_fields(state, tx, provider, current).await?;
    serde_json::from_value(provider.clone()).map_err(|e| {
        ApiError::bad(
            "config_parse",
            format!("the provider could not be read: {e}"),
        )
    })
}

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

    if obj.is_empty() {
        return Err(ApiError::bad(
            "invalid_body",
            "the configuration document is empty; send the configuration you want to store (the              panel always sends the whole document)",
        ));
    }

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
            prepare_provider_fields(state, tx, provider, current).await?;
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
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let peer_ip = peer.as_ref().map(|p| p.0 .0.ip());
    let secure = request_is_https(&headers, &uri, direct_tls.is_some(), peer_ip);
    let (stored, sessions) = {
        let auth = state.auth.read().await;
        let Some(stored) = auth.password_hash.clone() else {
            return Ok(Json(json!({"authenticated": true})).into_response());
        };
        (stored, auth.sessions.clone())
    };
    let password = body
        .get("password")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let verified = verify_panel_password(
        peer_ip,
        password,
        stored,
        "too many failed login attempts; wait a minute and try again",
    )
    .await?;
    if verified {
        let auth = state.auth.read().await;
        if std::sync::Arc::ptr_eq(&auth.sessions, &sessions) {
            if let Some(ip) = peer_ip {
                crate::auth::login_limiter().clear(ip);
            }
            let token = sessions.issue();
            let mut response = Json(json!({"authenticated": true})).into_response();
            append_cookie(&mut response, &session_cookie(&token, secure))?;
            return Ok(response);
        }
    }

    tokio::time::sleep(Duration::from_millis(crate::auth::LOGIN_FAILURE_DELAY_MS)).await;
    Err(ApiError::unauthorized("the password is incorrect"))
}

async fn verify_panel_password(
    peer_ip: Option<std::net::IpAddr>,
    password: String,
    stored: String,
    limited_message: &'static str,
) -> ApiResult<bool> {
    let mut attempt = peer_ip
        .map(|ip| {
            crate::auth::login_limiter().admit(ip).ok_or_else(|| {
                ApiError::new(
                    StatusCode::TOO_MANY_REQUESTS,
                    "too_many_attempts",
                    limited_message,
                )
            })
        })
        .transpose()?;
    Ok(tokio::task::spawn_blocking(move || {
        let verified = crate::auth::verify_password(&password, &stored);
        if let Some(attempt) = &mut attempt {
            attempt.verified = verified;
        }
        verified
    })
    .await
    .unwrap_or(false))
}

async fn logout(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    direct_tls: Option<axum::Extension<DirectTls>>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
) -> ApiResult<Response> {
    let secure = request_is_https(
        &headers,
        &uri,
        direct_tls.is_some(),
        peer.map(|p| p.0 .0.ip()),
    );
    if let Some(token) = session_token(&headers) {
        state.auth.read().await.sessions.revoke(&token);
    }
    let mut response = Json(json!({"authenticated": false})).into_response();
    append_cookie(&mut response, &clear_cookie(secure))?;
    Ok(response)
}

async fn change_password(
    State(state): State<AppState>,
    headers: HeaderMap,
    uri: Uri,
    direct_tls: Option<axum::Extension<DirectTls>>,
    peer: Option<axum::Extension<ConnectInfo<SocketAddr>>>,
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

    let peer_ip = peer.as_ref().map(|p| p.0 .0.ip());
    let mutation = state.mutation_lock.lock().await;
    let stored_hash = state.auth.read().await.password_hash.clone();
    if let Some(stored) = stored_hash {
        let current = body
            .get("current")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let verified = verify_panel_password(
            peer_ip,
            current,
            stored,
            "too many failed password attempts; wait a minute and try again",
        )
        .await?;
        if !verified {
            drop(mutation);
            tokio::time::sleep(Duration::from_millis(crate::auth::LOGIN_FAILURE_DELAY_MS)).await;
            return Err(ApiError::bad(
                "wrong_current_password",
                "the current password is incorrect",
            ));
        }
    }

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
    let secure = request_is_https(
        &headers,
        &uri,
        direct_tls.is_some(),
        peer.map(|p| p.0 .0.ip()),
    );
    let mut response = Json(json!({"password_set": true})).into_response();
    append_cookie(&mut response, &session_cookie(&token, secure))?;
    Ok(response)
}

async fn get_config(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(redact_config(&state.current_config().await)?))
}

async fn config_problems(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let path = state.config_path.clone();
    let (problems, degraded) = match state.startup_error() {
        Some(error) => {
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

    mr_core::config::Config::apply_fix(&state.config_path, &problem)
        .map_err(|e| ApiError::bad("fix_failed", format!("{e}")))?;

    let reloaded = mr_core::config::Config::load(&state.config_path)
        .map_err(|e| ApiError::bad("fix_reload_failed", format!("{e}")))?;
    state
        .commit_locked(reloaded.clone())
        .await
        .map_err(|e| {
            ApiError::internal(format!(
                "the fixed configuration could not be committed: {}",
                e.message()
            ))
        })?;
    let _ = state.sync_auth_from_config(&reloaded).await;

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

#[derive(serde::Deserialize)]
struct QuotaDisplayUpdate {
    reset_on_load: bool,
}

async fn put_quota_display(
    State(state): State<AppState>,
    TypedJson(update): TypedJson<QuotaDisplayUpdate>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    next.quota.display.reset_on_load = update.reset_on_load;
    state.commit_locked(next).await?;
    Ok(Json(json!({"reset_on_load": update.reset_on_load})))
}

async fn put_config_raw(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    commit_config_body(state, body).await
}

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
    let outcome = match state.commit_locked(prepared).await {
        Ok(outcome) => outcome,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err.into());
        }
    };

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

    if next.relay.port == next.control.port && hosts_overlap(&next.relay.host, &next.control.host) {
        return Err(ApiError::bad(
            "port_collision",
            format!(
                "relay and control plane both want {}:{}; use a different port for one of them",
                next.relay.host, next.relay.port
            ),
        ));
    }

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

    let view = ports_view(
        &next,
        state.running_relay_port(),
        state.running_control_port(),
        state.restart.is_pending(),
    );
    state.commit_locked(next).await?;
    Ok(Json(view))
}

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

async fn oauth_platforms() -> Json<Value> {
    let platforms: Vec<Value> = mr_core::oauth::platforms()
        .iter()
        .map(|p| {
            let mut flows: Vec<&str> = Vec::new();
            if p.begins_with_loopback() {
                flows.push("browser");
            }
            if p.supports_device_flow() {
                flows.push("device");
            }
            if p.begins_with_screen_login() {
                flows.push("screen");
            }
            if p.paste_redirect_uri().is_some() {
                flows.push("paste");
            }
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

async fn prepare_oauth_start(
    state: &AppState,
    platform_id: &str,
    body: Value,
    label: &str,
) -> ApiResult<(String, &'static dyn mr_core::oauth::OAuthPlatform)> {
    let body = object_body(body, label)?;
    let provider_id = body
        .get("provider_id")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("missing_provider", "provider_id is required"))?
        .to_owned();
    validate_oauth_provider(state, &provider_id, platform_id).await?;
    let platform = oauth_platform(platform_id)
        .ok_or_else(|| ApiError::not_found("unknown or unavailable OAuth platform"))?;
    Ok((provider_id, platform))
}

async fn oauth_authorize(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let (provider_id, platform) =
        prepare_oauth_start(&state, &platform, body, "OAuth start").await?;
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
    let (provider_id, platform) =
        prepare_oauth_start(&state, &platform, body, "OAuth device start").await?;
    let (id, authorization) = state
        .oauth_sessions
        .start_device(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(json!({
        "session_id": id,
        "user_code": authorization.user_code,
        "verification_uri": authorization.verification_uri,
        "verification_uri_complete": authorization.verification_uri_complete,
        "expires_in_seconds": authorization.expires_in.as_secs(),
        "interval_seconds": authorization.interval.as_secs(),
    })))
}

async fn oauth_screen_start(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let (provider_id, platform) =
        prepare_oauth_start(&state, &platform, body, "OAuth screen start").await?;
    let (id, login_url) = state
        .oauth_sessions
        .start_screen(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(json!({"session_id": id, "login_url": login_url})))
}

async fn oauth_paste_start(
    State(state): State<AppState>,
    Path(platform): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let (provider_id, platform) =
        prepare_oauth_start(&state, &platform, body, "OAuth paste start").await?;
    let (id, authorization_url) = state
        .oauth_sessions
        .start_paste(platform, provider_id)
        .await
        .map_err(ApiError::bad_gateway)?;
    Ok(Json(
        json!({"session_id": id, "authorization_url": authorization_url}),
    ))
}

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

async fn resolve_oauth_provider(
    state: &AppState,
    provider_id: &str,
) -> ApiResult<(
    mr_core::Provider,
    String,
    &'static dyn mr_core::oauth::OAuthPlatform,
)> {
    let config = state.current_config().await;
    let configured = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == provider_id)
        .ok_or_else(|| ApiError::not_found("OAuth provider not found"))?;
    let AuthKind::OAuth { platform } = &configured.auth else {
        return Err(ApiError::bad(
            "not_oauth_provider",
            "provider does not have an available OAuth platform",
        ));
    };
    let impl_platform = oauth_platform(platform)
        .ok_or_else(|| ApiError::bad("oauth_unavailable", "provider OAuth platform is unavailable"))?;
    Ok((configured.clone(), platform.clone(), impl_platform))
}

#[derive(serde::Deserialize)]
struct OAuthFinish {
    provider_id: String,
}

#[derive(serde::Deserialize)]
struct OAuthRedirect {
    provider_id: String,
    url: String,
}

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
    let _ = resolve_oauth_provider(&state, &body.provider_id).await?;
    state
        .oauth_sessions
        .submit_redirect(&id, &body.provider_id, &body.url)
        .await
        .map_err(|message| ApiError::bad("oauth_redirect_rejected", message))?;
    Ok((StatusCode::ACCEPTED, Json(json!({ "accepted": true }))))
}

async fn oauth_cancel(
    State(state): State<AppState>,
    Path(id): Path<String>,
    JsonBody(body): JsonBody,
) -> ApiResult<Json<Value>> {
    let body: OAuthFinish = serde_json::from_value(body).map_err(|e| {
        ApiError::bad(
            "invalid_request",
            format!("invalid OAuth cancellation: {e}"),
        )
    })?;
    let cancelled = state.oauth_sessions.cancel(&id, &body.provider_id).await;
    Ok(Json(json!({"cancelled": cancelled})))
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
    let (provider, platform, _) = resolve_oauth_provider(&state, &body.provider_id).await?;
    state
        .oauth_sessions
        .validate_binding(&id, &body.provider_id, &platform)
        .await
        .map_err(binding_error)?;
    let (tokens, identity) = state
        .oauth_sessions
        .finish_browser(&id, &body.provider_id)
        .await
        .map_err(|message| {
            if message != "OAuth sign-in was cancelled" {
                tracing::warn!(
                    platform = %platform,
                    provider = %body.provider_id,
                    reason = %message,
                    "OAuth sign-in did not complete"
                );
            }
            oauth_flow_error(message)
        })?;
    let account = save_oauth_attempt(&state, &id, provider, tokens, identity).await?;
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
    let (provider, platform, impl_platform) =
        resolve_oauth_provider(&state, &body.provider_id).await?;
    state
        .oauth_sessions
        .validate_binding(&id, &body.provider_id, &platform)
        .await
        .map_err(binding_error)?;
    let polled = if impl_platform.begins_with_screen_login() {
        state
            .oauth_sessions
            .poll_screen(&id, &body.provider_id)
            .await
    } else {
        state
            .oauth_sessions
            .poll_device(&id, &body.provider_id)
            .await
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
            let account = save_oauth_attempt(&state, &id, provider, tokens, identity).await?;
            Ok(Json(json!({"status":"complete", "account": account})))
        }
    }
}

async fn save_oauth_attempt(
    state: &AppState,
    id: &str,
    provider: mr_core::model::Provider,
    tokens: mr_core::oauth::TokenSet,
    identity: mr_core::oauth::AccountIdentity,
) -> ApiResult<Value> {
    let owner = provider.id.clone();
    let writer = state.clone();
    state
        .oauth_sessions
        .commit(id, owner.as_str(), async move {
            persist_oauth_account(&writer, &provider, tokens, identity).await
        })
        .await
        .map_err(|message| {
            ApiError::new(StatusCode::CONFLICT, "oauth_session_unavailable", message)
        })?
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
    let serialized = serde_json::to_string(&tokens)
        .map_err(|e| ApiError::internal(format!("OAuth tokens could not be encoded: {e}")))?;
    if let Some(existing) = provider.accounts.iter().find(|account| {
        account.identity.as_deref() == identity.email.as_deref() && identity.email.is_some()
    }) {
        if let Some(existing_ref) = existing.oauth_ref.as_ref() {
            if let Ok(Some(existing_record)) = state.store.get_oauth_credential(existing_ref) {
                let mut tx = VaultTx::default();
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
    state
        .tx_put(&mut tx, &vault_ref, &serialized)
        .await
        .map_err(ApiError::internal)?;
    let mut record = OAuthCredentialRecord::new(platform, vault_ref)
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
    let account = Account {
        id: AccountId::generate(),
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

async fn list_providers(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let providers: Vec<Value> = config
        .providers
        .iter()
        .map(|provider| provider_view(provider, config.routing.default_reasoning_level))
        .collect::<ApiResult<Vec<Value>>>()?;
    Ok(Json(json!({"providers": providers})))
}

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

    for model in &mut prepared.models {
        mr_core::pricing::apply_reference_price(prepared.id.as_str(), model);
    }
    let previous = current.clone();
    let mut next = current;
    next.providers.push(prepared.clone());
    if let Err(err) = state
        .commit_locked_with(next, |cfg| validate_new_provider(&previous, cfg, &id))
        .await
    {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    Ok((
        StatusCode::CREATED,
        Json(provider_view(
            &prepared,
            previous.routing.default_reasoning_level,
        )?),
    )
        .into_response())
}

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
        probe.secret_ref = Some("create-probe".to_owned());
        provider.accounts.push(probe);
    }
    let with_probe = probe_config.validate();
    let tolerated = previous.validate();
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
    let requested_id = provider_body
        .get("id")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| id.clone());
    provider_body.insert("id".to_owned(), Value::String(id.clone()));

    let current = state.current_config().await;
    let position = current
        .providers
        .iter()
        .position(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;
    let stored = &current.providers[position];

    let mut stored_value = serde_json::to_value(stored)
        .map_err(|e| ApiError::internal(format!("the stored provider could not be read: {e}")))?;
    if let Value::Object(stored_map) = &mut stored_value {
        for (key, value) in provider_body {
            stored_map.insert(key, value);
        }
    }

    let mut tx = VaultTx::default();
    let prepared = match prepare_provider(&state, &mut tx, &mut stored_value, &current).await {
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

    let old_accounts = current.providers[position].accounts.clone();
    let default_reasoning_level = current.routing.default_reasoning_level;
    let new_account_ids: Vec<String> = prepared.accounts.iter().map(|a| a.id.to_string()).collect();

    let mut next = current;
    next.providers[position] = prepared;

    let mut old_vault_refs_to_delete: Vec<String> = Vec::new();
    let mut oauth_vault_renames: Vec<(String, String)> = Vec::new();
    let renamed = requested_id != id;

    if renamed {
        let report = match next.rename_provider(&id, &requested_id) {
            Ok(report) => report,
            Err(err) => {
                state.tx_rollback(tx).await;
                return Err(ApiError::bad("invalid_provider_id", err.to_string()));
            }
        };

        let old_prefix = format!("provider/{id}/");
        for account in &next.providers[position].accounts {
            if let Some(oauth_id) = &account.oauth_ref {
                if let Ok(Some(record)) = state.store.get_oauth_credential(oauth_id) {
                    if let Some(rest) = record.vault_ref.strip_prefix(&old_prefix) {
                        let new_ref = format!("provider/{requested_id}/{rest}");
                        oauth_vault_renames.push((record.vault_ref, new_ref));
                    }
                }
            }
        }

        for (old_ref, new_ref) in report
            .vault_renames
            .iter()
            .chain(oauth_vault_renames.iter())
        {
            match state.tx_copy_secret(&mut tx, old_ref, new_ref).await {
                Ok(true) => old_vault_refs_to_delete.push(old_ref.clone()),
                Ok(false) => {}
                Err(err) => {
                    state.tx_rollback(tx).await;
                    return Err(ApiError::internal(format!(
                        "could not migrate provider credential in vault: {err}"
                    )));
                }
            }
        }
    }

    let final_provider = next.providers[position].clone();

    if let Err(err) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    if renamed {
        if let Err(err) = state
            .store
            .rename_provider(&id, &requested_id, &oauth_vault_renames)
        {
            tracing::warn!(
                old_id = %id,
                new_id = %requested_id,
                error = %err,
                "could not migrate provider history in metadata store"
            );
        }
        for old_ref in old_vault_refs_to_delete {
            state.delete_secret(&old_ref).await;
        }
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

    Ok(Json(provider_view(
        &final_provider,
        default_reasoning_level,
    )?))
}

async fn delete_provider(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut config = state.current_config().await;
    let Some(report) = config.remove_provider(&id) else {
        return Err(ApiError::not_found(format!("no provider with id {id}")));
    };
    state.commit_locked(config).await?;

    if let Err(err) = state.store.delete_provider_state(&id, &report.oauth_refs) {
        tracing::warn!(provider = %id, error = %err, "could not clean provider metadata store rows");
    }
    state
        .delete_secret(&mr_core::secret::provider_secret_id(&id))
        .await;
    let removed = state
        .delete_secrets_with_prefix(&format!("provider/{id}/"))
        .await;
    tracing::debug!(
        provider = %id,
        secrets = removed,
        dropped_steps = report.dropped_steps,
        dropped_combos = report.dropped_combos.len(),
        dropped_aliases = report.dropped_aliases,
        "provider deleted; references and vault cleaned"
    );
    Ok(Json(json!({"deleted": id, "removed": report})))
}

async fn account_profiles(State(state): State<AppState>) -> Json<Value> {
    let config = state.current_config().await;
    let proxies: Vec<_> = config
        .proxies
        .iter()
        .map(|proxy| json!({"id": proxy.id, "label": proxy.label, "enabled": proxy.enabled}))
        .collect();
    let credentials: Vec<_> = config
        .providers
        .iter()
        .flat_map(|provider| {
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
        })
        .collect();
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
    account_body.remove("secret_ref");
    account_body.remove("oauth_ref");
    account_body.insert("id".to_owned(), json!(AccountId::generate().to_string()));

    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    let position = next
        .providers
        .iter()
        .position(|p| p.id.as_str() == id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {id}")))?;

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

    spawn_account_quota_refresh(state.clone(), id, parsed.id.to_string());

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
    account_body.remove("secret_ref");
    account_body.remove("oauth_ref");
    let replacing_secret = account_body
        .get("secret")
        .and_then(Value::as_str)
        .is_some_and(|secret| !secret.trim().is_empty());
    account_body.insert("id".to_owned(), Value::String(account_id.clone()));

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
    let stored = match replace_account(&mut next, &id, &account_id, parsed) {
        Ok(account) => account,
        Err(err) => {
            state.tx_rollback(tx).await;
            return Err(err);
        }
    };
    if let Err(err) = state.commit_locked(next).await {
        state.tx_rollback(tx).await;
        return Err(err.into());
    }

    if replacing_secret {
        spawn_account_quota_refresh(state.clone(), id, account_id);
    }

    Ok(Json(serde_json::to_value(&stored).map_err(|e| {
        ApiError::internal(format!("the account could not be serialised: {e}"))
    })?))
}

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
        let _ = crate::quota_api::refresh_account(&state, provider, account).await;
    });
}

fn replace_account(
    config: &mut Config,
    provider_id: &str,
    account_id: &str,
    mut account: Account,
) -> ApiResult<Account> {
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
    if account.secret_ref.is_none() {
        account.secret_ref = slot.secret_ref.clone();
    }
    if account.oauth_ref.is_none() {
        account.oauth_ref = slot.oauth_ref.clone();
    }
    *slot = account.clone();
    Ok(account)
}

async fn delete_account(
    State(state): State<AppState>,
    Path((id, account_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (removed, oauth_platform_id, outcome) = {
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
        let platform = match &provider.auth {
            AuthKind::OAuth { platform } => Some(platform.clone()),
            _ => None,
        };
        let removed = provider.accounts.remove(position);
        let outcome = state.commit_locked(config).await?;
        (removed, platform, outcome)
    };

    if let Some(vault_id) = removed.secret_ref {
        state.delete_secret(&vault_id).await;
    }
    if let Some(oauth_id) = removed.oauth_ref {
        if let Ok(Some(record)) = state.store.get_oauth_credential(&oauth_id) {
            if let Some(platform_id) = oauth_platform_id.as_deref() {
                if let Some(platform) = oauth_platform(platform_id) {
                    let tokens = {
                        let mut vault = state.vault.lock().await;
                        let raw = vault.get(&record.vault_ref).ok().flatten().or_else(|| {
                            vault.reload_from_disk().ok()?;
                            vault.get(&record.vault_ref).ok().flatten()
                        });
                        raw.and_then(|text| {
                            serde_json::from_str::<mr_core::oauth::TokenSet>(&text).ok()
                        })
                    };
                    if let Some(tokens) = tokens {
                        let _ = platform.logout(&tokens).await;
                    }
                }
            }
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
    let saved = entry.clone();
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

    Ok((
        status,
        Json(
            serde_json::to_value(&saved).map_err(|e| {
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
    let freecode_oauth_ref = if matches!(&auth_kind, AuthKind::OAuth { platform } if platform == "freecode")
    {
        provider
            .accounts
            .iter()
            .find(|a| a.enabled && a.oauth_ref.is_some())
            .and_then(|a| a.oauth_ref.clone())
    } else {
        None
    };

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
        AuthKind::OAuth { platform } if platform == "freecode" => {
            let reference = freecode_oauth_ref.ok_or_else(|| {
                ApiError::bad(
                    "no_credential",
                    "connect a Freecode account before syncing models",
                )
            })?;
            let id = mr_core::OAuthCredentialId::from_raw(reference.as_str());
            let record = state
                .store
                .get_oauth_credential(&id)
                .map_err(|e| ApiError::internal(format!("could not read OAuth account: {e}")))?
                .ok_or_else(|| {
                    ApiError::bad("no_credential", "Freecode account metadata is missing")
                })?;
            if record.platform != "freecode" {
                return Err(ApiError::bad(
                    "no_credential",
                    "Freecode account metadata does not match",
                ));
            }
            let tokens = crate::oauth_token::tokens("freecode", &record.vault_ref)
                .await
                .map_err(ApiError::bad_gateway)?;
            let (models_url, models_headers) = mr_core::oauth::freecode::models_request(&tokens)
                .map_err(|_| ApiError::bad_gateway("Freecode request signing failed"))?;
            url = models_url;
            headers = models_headers;
        }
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
                    id: model_id,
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

const SYNC_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) type SyncClient = LegacyClient<HttpsConnector<HttpConnector>, Full<Bytes>>;

pub(crate) fn sync_client() -> &'static SyncClient {
    static CLIENT: OnceLock<SyncClient> = OnceLock::new();
    CLIENT.get_or_init(|| {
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
        LegacyClient::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(2)
            .http2_only(false)
            .build(https)
    })
}

async fn fetch_model_list(
    url: &str,
    request_headers: &[(String, String)],
) -> ApiResult<Vec<ModelSummary>> {
    let shown_url = url.split('?').next().unwrap_or(url).to_owned();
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

    let response = match tokio::time::timeout(SYNC_TIMEOUT, sync_client().request(request)).await {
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
            let Some(raw) = model
                .get("name")
                .or_else(|| model.get("id"))
                .and_then(Value::as_str)
            else {
                continue;
            };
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
    let saved = combo.clone();
    next.combos.push(combo);
    state.commit_locked(next).await?;

    Ok((
        StatusCode::CREATED,
        Json(
            serde_json::to_value(&saved).map_err(|e| {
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
    let saved = combo.clone();
    next.combos[position] = combo;
    state.commit_locked(next).await?;

    Ok(Json(serde_json::to_value(&saved).map_err(|e| {
        ApiError::internal(format!("the combo could not be serialised: {e}"))
    })?))
}

fn check_unique_combo_name(config: &Config, name: &str, skip_id: Option<&str>) -> ApiResult<()> {
    let duplicate = config
        .combos
        .iter()
        .any(|c| c.name == name && skip_id.is_none_or(|skip| c.id.as_str() != skip));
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

async fn list_aliases(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    Ok(Json(json!({"aliases": config.aliases})))
}

async fn create_alias(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let mut alias_body = object_body(body, "alias")?;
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
    let saved = alias.clone();
    next.aliases.push(alias);
    state.commit_locked(next).await?;

    Ok((
        StatusCode::CREATED,
        Json(
            serde_json::to_value(&saved).map_err(|e| {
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

async fn list_keys(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let keys: Vec<Value> = config
        .client_keys
        .iter()
        .map(key_view)
        .collect::<ApiResult<Vec<Value>>>()?;
    Ok(Json(json!({
        "keys": keys,
        "profiles": config
            .people
            .iter()
            .map(|profile| json!({"tag": profile.tag, "label": profile.label}))
            .collect::<Vec<_>>()
    })))
}

async fn create_key(
    State(state): State<AppState>,
    JsonBody(body): JsonBody,
) -> ApiResult<Response> {
    let _mutation = state.mutation_lock.lock().await;
    let mut key_body = object_body(body, "key")?;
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
    let saved = key.clone();
    next.client_keys.push(key);
    state.commit_locked(next).await?;

    let mut view = key_view(&saved)?;
    if let Some(obj) = view.as_object_mut() {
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
    let saved = key.clone();
    next.client_keys[position] = key;
    state.commit_locked(next).await?;

    Ok(Json(key_view(&saved)?))
}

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

    state.delete_secret(&client_key_secret_id(&id)).await;
    Ok(Json(json!({"deleted": id})))
}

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

#[cfg(test)]
mod guard_tests {
    use super::*;

    #[test]
    fn trusted_peers_include_mapped_loopback_and_tailnet() {
        let peer = |ip: &str| SocketAddr::new(ip.parse().unwrap(), 1);
        assert!(is_trusted_control_peer(peer("127.0.0.1")));
        assert!(is_trusted_control_peer(peer("::1")));
        assert!(is_trusted_control_peer(peer("::ffff:127.0.0.1")));
        assert!(is_trusted_control_peer(peer("::ffff:100.100.1.1")));
        assert!(!is_trusted_control_peer(peer("::ffff:192.168.1.5")));
        assert!(!is_trusted_control_peer(peer("100.128.0.1")));
    }
}
