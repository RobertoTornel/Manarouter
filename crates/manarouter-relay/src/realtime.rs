use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use mr_core::dialect::{Capability, Dialect};
use mr_core::ids::{new_id, Millis};
use mr_core::snapshot::{ProviderPlan, Resolution, RoutingSnapshot, StepPlan};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpstreamCloseFrame;
use tokio_tungstenite::tungstenite::Message as UpstreamMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::quota::{Admission, QuotaTicket};
use crate::select;
use crate::server::{self, AppState};
use crate::server::{
    base_version_segment, is_pure_version_segment, is_version_segment, no_credential_message,
};
use crate::state::AuthOutcome;
use mr_core::dialect::RouteKind;

type UpstreamSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

const DEFAULT_REALTIME_PATH: &str = "/v1/realtime";

const MODEL_PARAM: &str = "model";

const OPENAI_API_VERSION: &str = "v1";

pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/realtime", get(realtime))
}

async fn realtime(
    State(app): State<AppState>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    let client_ip =
        server::resolve_client_ip(peer.map(|axum::Extension(axum::extract::ConnectInfo(a))| a), &headers);
    let auth = match server::authorize_request(&app, &headers) {
        Ok(auth) => auth,
        Err(response) => return response,
    };

    let query = uri.query().unwrap_or_default();
    let (requested, passthrough) = split_query(query);
    let Some(requested) = requested else {
        return server::error_response(
            StatusCode::BAD_REQUEST,
            Dialect::OpenAi,
            "invalid_request_error",
            "the realtime route needs a model query parameter, as in \
             \"/v1/realtime?model=provider/model\"",
        );
    };

    if let AuthOutcome::Ok(key) = &auth {
        let route_ok = key.permits(&requested, RouteKind::RealtimeClientSecrets)
            || key.permits(&requested, RouteKind::RealtimeCalls);
        if !key.allow_combos.is_empty() || !route_ok {
            let message = if !key.allow_combos.is_empty() {
                format!(
                    "this client key is scoped to the combos: {}",
                    key.allow_combos.join(", ")
                )
            } else if !route_ok {
                format!("this client key is not permitted to call {requested} on this route")
            } else {
                unreachable!("the refusal above names one of these two conditions")
            };
            return server::error_response(
                StatusCode::FORBIDDEN,
                Dialect::OpenAi,
                "key_scope_refused",
                &message,
            );
        }
    }

    let table = app.relay.table();
    let health = app.health.snapshot();
    let now_ms = Millis::now().as_millis() as u64;

    let (step, provider) = match select_step(&table.snapshot, &requested, &health, now_ms) {
        Selection::Found { step, provider } => (step, provider),
        Selection::NotFound { reason } => {
            return server::error_response(
                StatusCode::NOT_FOUND,
                Dialect::OpenAi,
                "model_not_found",
                &reason,
            );
        }
        Selection::NoRealtime => {
            return server::error_response(
                StatusCode::NOT_FOUND,
                Dialect::OpenAi,
                "unsupported_endpoint",
                &format!(
                    "model \"{requested}\" is not served by any provider that declares the \
                     \"realtime\" capability"
                ),
            );
        }
        Selection::Dialect { step, provider } => {
            return server::error_response(
                StatusCode::NOT_IMPLEMENTED,
                Dialect::OpenAi,
                "unsupported_endpoint",
                &format!(
                    "provider `{}` serves model \"{}\" over the \"{}\" dialect, and the realtime \
                     WebSocket route speaks only the OpenAI shape",
                    provider.id,
                    step.model,
                    step.dialect.as_str()
                ),
            );
        }
    };

    let step = step.clone();
    let provider = provider.clone();
    let (path, is_operator_path) = realtime_path(&provider);
    drop(table);

    let _ticket = match admit_handshake(&app, &auth, client_ip) {
        Ok(ticket) => ticket,
        Err(response) => return *response,
    };

    let subprotocol = headers.get(header::SEC_WEBSOCKET_PROTOCOL).cloned();

    let mut missing = 0usize;
    let mut unusable = 0usize;
    let mut last_error: Option<String> = None;
    let mut connected: Option<(UpstreamSocket, Option<String>)> = None;
    for account in &provider.accounts {
        if !select::account_allows_model(account, &step.model) {
            continue;
        }
        if !select::account_available_for(
            provider.id.as_str(),
            account.id.as_str(),
            &step.model,
            &health,
            now_ms,
        ) {
            continue;
        }
        let (credential, oauth_headers) = match server::account_credential_for(
            &app,
            provider.id.as_str(),
            &step.model,
            &step.auth,
            account,
        )
        .await
        {
            server::AccountCredential::Usable {
                credential,
                oauth_headers,
                ..
            } => (credential, oauth_headers),
            server::AccountCredential::Unusable(server::CredentialMiss::Missing) => {
                missing += 1;
                continue;
            }
            server::AccountCredential::Unusable(server::CredentialMiss::Unusable) => {
                unusable += 1;
                continue;
            }
            server::AccountCredential::VaultUnreadable(error) => {
                return server::error_response(
                    StatusCode::BAD_GATEWAY,
                    Dialect::OpenAi,
                    "proxy_error",
                    &format!("the credential vault could not be read: {error}"),
                );
            }
        };

        let Some(built_url) = build_realtime_url(
            &step.base_url,
            path,
            is_operator_path,
            &step.model,
            &passthrough,
        ) else {
            return server::error_response(
                StatusCode::BAD_GATEWAY,
                Dialect::OpenAi,
                "proxy_error",
                &format!(
                    "provider `{}` has no usable realtime URL: its base URL \"{}\" cannot be \
                     turned into a WebSocket address",
                    provider.id, step.base_url
                ),
            );
        };
        let url = match mr_core::placeholders::substitute(&built_url, &account.placeholders) {
            Ok(url) => url,
            Err(problem) => {
                return server::error_response(
                    StatusCode::BAD_GATEWAY,
                    Dialect::OpenAi,
                    "account_placeholder_unfilled",
                    &format!(
                        "provider {:?} account {:?}: {}",
                        provider.id.as_str(),
                        account.label.as_deref().unwrap_or(account.id.as_str()),
                        problem.message()
                    ),
                );
            }
        };

        let mut handshake_headers = provider_headers(&provider);
        let mut attached =
            server::apply_auth(&mut handshake_headers, &step.auth, credential.as_deref());
        if !oauth_headers.is_empty() {
            attached = true;
            for (name, value) in oauth_headers {
                handshake_headers.insert(name, value);
            }
        }
        if !attached {
            unusable += 1;
            continue;
        }
        if let Some(protocol) = subprotocol.clone() {
            handshake_headers.insert(header::SEC_WEBSOCKET_PROTOCOL, protocol);
        }

        let Some(request) = handshake_request(&url, handshake_headers) else {
            return server::error_response(
                StatusCode::BAD_GATEWAY,
                Dialect::OpenAi,
                "proxy_error",
                &format!(
                    "provider `{}` produced a realtime URL that is not a URI",
                    provider.id
                ),
            );
        };

        match connect(request, step.connect_timeout_ms).await {
            Ok((socket, response)) => {
                let selected = response
                    .headers()
                    .get(header::SEC_WEBSOCKET_PROTOCOL)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                connected = Some((socket, selected));
                break;
            }
            Err(error) => {
                tracing::warn!(
                    provider = %provider.id,
                    account = %account.id,
                    error = %error,
                    "the realtime upstream handshake failed"
                );
                last_error = Some(error.to_string());
            }
        }
    }

    let Some((socket, selected_protocol)) = connected else {
        let message = if missing + unusable > 0 {
            no_credential_message(&provider, &step.model, missing, unusable)
        } else if let Some(error) = last_error {
            format!(
                "provider `{}` could not be reached for model \"{}\": {error}",
                provider.id, step.model
            )
        } else {
            format!(
                "no account for model \"{}\" on `{}` is available right now",
                step.model, provider.id
            )
        };
        return server::error_response(
            StatusCode::BAD_GATEWAY,
            Dialect::OpenAi,
            "proxy_error",
            &message,
        );
    };

    let upgrade = match selected_protocol {
        Some(protocol) => upgrade.protocols([protocol]),
        None => upgrade,
    };

    let provider_id = provider.id.as_str().to_owned();
    upgrade.on_upgrade(move |client| pump(client, socket, provider_id))
}

fn admit_handshake(
    app: &AppState,
    auth: &AuthOutcome,
    client_ip: Option<std::net::IpAddr>,
) -> Result<Option<Arc<QuotaTicket>>, Box<Response>> {
    let AuthOutcome::Ok(key) = auth else {
        return Ok(None);
    };
    let limits = &key.limits;
    let windows = [limits.session_5h, limits.weekly_1w, limits.monthly_30d];
    if windows.iter().flatten().any(|limit| limit.tokens > 0) {
        return Err(Box::new(server::error_response(
            StatusCode::FORBIDDEN,
            Dialect::OpenAi,
            "key_quota_unsupported",
            "Realtime WebSockets cannot enforce token budgets and are unavailable to keys with token caps",
        )));
    }
    if key.limit_requests == 0
        && !windows.iter().flatten().any(|limit| limit.requests > 0)
        && !limits.has_rate_limits()
    {
        return Ok(None);
    }

    match app.quota.admit_with_ip(
        &key.id,
        limits,
        key.limit_requests,
        &new_id(),
        0u64,
        Millis::now(),
        client_ip,
    ) {
        Admission::Allowed(ticket) => Ok(Some(ticket)),
        Admission::Unmetered => Ok(None),
        Admission::Denied(denial) => {
            let mut response = server::error_response(
                StatusCode::TOO_MANY_REQUESTS,
                Dialect::OpenAi,
                "rate_limit_error",
                &denial.message,
            );
            if let Some(ms) = denial.retry_after_ms {
                let seconds = ms.div_ceil(1000).max(1);
                response
                    .headers_mut()
                    .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
            }
            Err(Box::new(response))
        }
    }
}

enum Selection<'a> {
    Found {
        step: &'a StepPlan,
        provider: &'a ProviderPlan,
    },
    NotFound { reason: String },
    NoRealtime,
    Dialect {
        step: &'a StepPlan,
        provider: &'a ProviderPlan,
    },
}

fn select_step<'a>(
    snapshot: &'a RoutingSnapshot,
    requested: &str,
    health: &HashMap<String, select::Cooldown>,
    now_ms: u64,
) -> Selection<'a> {
    let mut candidates: Vec<(&'a StepPlan, &'a ProviderPlan)> = Vec::new();
    match snapshot.resolve(requested) {
        Resolution::Direct { step, .. } => {
            if let Some(provider) = snapshot.providers().get(step.provider_index as usize) {
                candidates.push((step, provider));
            }
        }
        Resolution::Combo { plan, .. } => {
            for step in &plan.steps {
                if let Some(provider) = snapshot.providers().get(step.provider_index as usize) {
                    candidates.push((step, provider));
                }
            }
        }
        Resolution::NotFound { reason } => {
            return Selection::NotFound {
                reason: reason.into_owned(),
            };
        }
    }

    let mut capable: Vec<(&'a StepPlan, &'a ProviderPlan)> = Vec::new();
    let mut wrong_dialect: Option<(&'a StepPlan, &'a ProviderPlan)> = None;
    for (step, provider) in candidates {
        if !provider.capabilities.contains(&Capability::Realtime) {
            continue;
        }
        if !dialect_speaks_realtime(step.dialect) {
            wrong_dialect.get_or_insert((step, provider));
            continue;
        }
        capable.push((step, provider));
    }

    if capable.is_empty() {
        return match wrong_dialect {
            Some((step, provider)) => Selection::Dialect { step, provider },
            None => Selection::NoRealtime,
        };
    }

    let first_healthy = capable.iter().position(|(step, provider)| {
        select::step_has_usable_account(provider, health, now_ms, step)
    });
    let (step, provider) = capable[first_healthy.unwrap_or(0)];
    Selection::Found { step, provider }
}

fn dialect_speaks_realtime(dialect: Dialect) -> bool {
    matches!(dialect, Dialect::OpenAi)
}

fn realtime_path(provider: &ProviderPlan) -> (&str, bool) {
    if let Some(legacy) = provider
        .route_overrides
        .keys()
        .find(|key| key.starts_with('/'))
    {
        tracing::warn!(
            provider = %provider.id,
            key = %legacy,
            "a route_overrides key is a raw request path; the realtime override is keyed \"realtime\""
        );
    }
    match provider.route_overrides.get("realtime") {
        Some(path) => (path.as_str(), true),
        None => (DEFAULT_REALTIME_PATH, false),
    }
}

fn build_realtime_url(
    base_url: &str,
    path: &str,
    is_operator_path: bool,
    model: &str,
    passthrough: &str,
) -> Option<String> {
    let base = base_url.trim_end_matches('/');
    if base.is_empty() || base.contains('?') || base.contains('#') {
        return None;
    }
    let (scheme, rest) = base.split_once("://")?;
    let (authority, base_path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, String::new()),
    };
    if authority.is_empty() {
        return None;
    }
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "https" | "wss" => "wss",
        "http" | "ws" => "ws",
        _ => return None,
    };

    let mut segments: Vec<&str> = path
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();

    let base_ends_at_socket = !is_operator_path
        && base_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|segment| segment == "realtime");

    if base_ends_at_socket {
        segments.clear();
    } else {
        let base_version = base_version_segment(&base_path);
        match base_version {
            Some(version) => {
                let droppable = if is_operator_path {
                    segments.first().is_some_and(|first| *first == version)
                } else {
                    segments
                        .first()
                        .is_some_and(|first| is_pure_version_segment(first))
                };
                if droppable && segments.len() > 1 {
                    segments.remove(0);
                }
            }
            None if !is_operator_path => {
                let already_versioned = segments
                    .first()
                    .is_some_and(|first| is_version_segment(first));
                if !already_versioned {
                    segments.insert(0, OPENAI_API_VERSION);
                }
            }
            None => {}
        }
    }

    let base_path = base_path.trim_end_matches('/');
    let mut url = format!("{scheme}://{authority}{base_path}");
    if !segments.is_empty() {
        if !url.ends_with('/') {
            url.push('/');
        }
        url.push_str(&segments.join("/"));
    }

    let mut query = format!("{MODEL_PARAM}={}", mr_core::oauth::flow::url_encode(model));
    if !passthrough.is_empty() {
        query.push('&');
        query.push_str(passthrough);
    }
    url.push('?');
    url.push_str(&query);
    Some(url)
}

fn split_query(query: &str) -> (Option<String>, String) {
    let mut model = None;
    let mut passthrough = String::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if mr_core::oauth::flow::url_decode(key) == MODEL_PARAM {
            if model.is_none() {
                model = Some(mr_core::oauth::flow::url_decode(value));
            }
            continue;
        }
        if !passthrough.is_empty() {
            passthrough.push('&');
        }
        passthrough.push_str(pair);
    }
    (model, passthrough)
}

fn provider_headers(provider: &ProviderPlan) -> HeaderMap {
    let mut headers = HeaderMap::with_capacity(provider.headers.len() + 1);
    for (name, value) in &provider.headers {
        match (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            (Ok(name), Ok(value)) => {
                headers.insert(name, value);
            }
            _ => tracing::warn!(
                provider = %provider.id,
                header = %name,
                "a provider header is not a valid HTTP header; it is left off the realtime handshake"
            ),
        }
    }
    headers
}

fn handshake_request(
    url: &str,
    headers: HeaderMap,
) -> Option<tokio_tungstenite::tungstenite::handshake::client::Request> {
    let mut request = url.into_client_request().ok()?;
    for (name, value) in &headers {
        request.headers_mut().insert(name.clone(), value.clone());
    }
    Some(request)
}

async fn connect(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
    connect_timeout_ms: u64,
) -> Result<(UpstreamSocket, http::Response<Option<Vec<u8>>>), tokio_tungstenite::tungstenite::Error>
{
    if connect_timeout_ms == 0 {
        return connect_async(request).await;
    }
    match tokio::time::timeout(
        Duration::from_millis(connect_timeout_ms),
        connect_async(request),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(tokio_tungstenite::tungstenite::Error::Io(
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the upstream handshake did not complete within {connect_timeout_ms} ms"),
            ),
        )),
    }
}

async fn pump(client: WebSocket, upstream: UpstreamSocket, provider_id: String) {
    let (mut client_tx, mut client_rx) = client.split();
    let (mut upstream_tx, mut upstream_rx) = upstream.split();

    loop {
        tokio::select! {
            message = client_rx.next() => match message {
                Some(Ok(message)) => {
                    let closing = matches!(message, Message::Close(_));
                    if let Some(frame) = client_frame(message) {
                        if upstream_tx.send(frame).await.is_err() {
                            tracing::warn!(
                                provider = %provider_id,
                                "the realtime upstream stopped accepting frames"
                            );
                            break;
                        }
                    }
                    if closing {
                        let _ = client_tx.close().await;
                        break;
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(
                        provider = %provider_id,
                        error = %error,
                        "the realtime client websocket failed"
                    );
                    let frame = UpstreamCloseFrame {
                        code: CloseCode::Error,
                        reason: "client websocket error".into(),
                    };
                    let _ = upstream_tx
                        .send(UpstreamMessage::Close(Some(frame)))
                        .await;
                    break;
                }
                None => {
                    let _ = upstream_tx.close().await;
                    break;
                }
            },
            message = upstream_rx.next() => match message {
                Some(Ok(message)) => {
                    let closing = matches!(message, UpstreamMessage::Close(_));
                    if let Some(frame) = upstream_frame(message) {
                        if client_tx.send(frame).await.is_err() {
                            tracing::warn!(
                                provider = %provider_id,
                                "the realtime client stopped accepting frames"
                            );
                            break;
                        }
                    }
                    if closing {
                        let _ = upstream_tx.close().await;
                        break;
                    }
                }
                Some(Err(error)) => {
                    tracing::warn!(
                        provider = %provider_id,
                        error = %error,
                        "the realtime upstream websocket failed"
                    );
                    let frame = CloseFrame {
                        code: 1011,
                        reason: "upstream websocket error".into(),
                    };
                    let _ = client_tx.send(Message::Close(Some(frame))).await;
                    break;
                }
                None => {
                    let _ = client_tx.close().await;
                    break;
                }
            },
        }
    }
}

fn client_frame(message: Message) -> Option<UpstreamMessage> {
    match message {
        Message::Text(text) => Some(UpstreamMessage::Text(text.as_str().into())),
        Message::Binary(bytes) => Some(UpstreamMessage::Binary(bytes)),
        Message::Ping(bytes) => Some(UpstreamMessage::Ping(bytes)),
        Message::Pong(bytes) => Some(UpstreamMessage::Pong(bytes)),
        Message::Close(frame) => Some(UpstreamMessage::Close(frame.map(|frame| {
            UpstreamCloseFrame {
                code: CloseCode::from(frame.code),
                reason: frame.reason.as_str().into(),
            }
        }))),
    }
}

fn upstream_frame(message: UpstreamMessage) -> Option<Message> {
    match message {
        UpstreamMessage::Text(text) => Some(Message::Text(text.as_str().into())),
        UpstreamMessage::Binary(bytes) => Some(Message::Binary(bytes)),
        UpstreamMessage::Ping(bytes) => Some(Message::Ping(bytes)),
        UpstreamMessage::Pong(bytes) => Some(Message::Pong(bytes)),
        UpstreamMessage::Close(frame) => Some(Message::Close(frame.map(|frame| CloseFrame {
            code: u16::from(frame.code),
            reason: frame.reason.as_str().into(),
        }))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::SocketAddr;
    use std::path::Path;

    use futures_util::FutureExt;
    use mr_core::{config::Config, secret::Vault, store::Store};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use tokio::net::TcpListener;
    use tokio_tungstenite::{accept_async, tungstenite::Error as WebSocketError};

    fn test_key(id: &str, request_cap: u64, limits: Value) -> Value {
        json!({
            "id": id, "label": id, "key_hash": format!("{:x}", Sha256::digest(id)),
            "limit_requests": request_cap, "limits": limits,
        })
    }

    fn test_app(dir: &Path, upstream: SocketAddr) -> AppState {
        let mut keys = vec![
            test_key("flat", 1, json!({})),
            test_key("rolling", 0, json!({"session_5h": {"requests": 1}})),
            test_key("unmetered", 0, json!({"weekly_1w": {}})),
            test_key("scoped", 1, json!({})),
        ];
        keys[3]["allow_routes"] = json!([RouteKind::ChatCompletions.as_str()]);
        for window in ["session_5h", "weekly_1w", "monthly_30d"] {
            keys.push(test_key(window, 0, json!({(window): {"tokens": 100}})));
        }
        let config: Config = serde_json::from_value(json!({
            "providers": [{
                "id": "local", "base_url": format!("http://{upstream}"), "dialect": "open-ai",
                "auth": {"type": "bearer"}, "capabilities": ["realtime"],
                "models": [{"id": "mock-model"}],
                "accounts": [{"id": "local", "secret_ref": "mock-credential"}],
            }],
            "client_keys": keys,
            "no_key_required": true,
        }))
        .unwrap();
        let snapshot = RoutingSnapshot::compile(&config).unwrap();
        let relay = crate::state::RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::new(Duration::from_secs(5), 1).unwrap(),
        );
        let mut vault = Vault::open(dir).unwrap();
        vault.put_and_flush("mock-credential", "synthetic").unwrap();
        let store = Arc::new(Store::open_in_memory().unwrap());
        let kv_usage = Arc::new(crate::kv_budget::AdmissionPool::new());
        AppState {
            relay: Arc::new(relay),
            store: Arc::clone(&store),
            no_key_required: config.no_key_required,
            health: Arc::new(select::Health::new()),
            account_inflight: Arc::default(),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::default(),
            quota: Arc::new(crate::quota::QuotaManager::new(store)),
            sticky_success: Arc::default(),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            batch: crate::batch::BatchLane::open(
                dir.join("batches"),
                Arc::clone(&kv_usage),
                Arc::new(server::ServerBatchExecutor::default()),
                0,
            ),
            kv_usage,
            jobs: Arc::new(crate::jobs::JobLane::open(dir.join("jobs"))),
            auto_start_rentals: false,
            waker: Arc::new(crate::modal_wake::ModalWaker::new(dir)),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
            rental_cooldown: config.rental_cooldown,
            control_token: Arc::from("fixture-control-token"),
        }
    }

    async fn dial(relay: SocketAddr, key: Option<&str>) -> Result<UpstreamSocket, WebSocketError> {
        let mut request = format!("ws://{relay}/v1/realtime?model=local/mock-model")
            .into_client_request()
            .unwrap();
        if let Some(key) = key {
            request.headers_mut().insert(
                header::AUTHORIZATION,
                format!("Bearer {key}").parse().unwrap(),
            );
        }
        connect_async(request).await.map(|(socket, _)| socket)
    }

    async fn assert_refused(
        relay: SocketAddr,
        upstream: &TcpListener,
        key: &str,
        status: StatusCode,
        message: &str,
        retry_after: Option<&str>,
    ) {
        let Err(WebSocketError::Http(response)) = dial(relay, Some(key)).await else {
            panic!("expected an HTTP refusal for test key {key}");
        };
        assert_eq!(response.status(), status);
        let body: Value = serde_json::from_slice(response.body().as_deref().unwrap()).unwrap();
        assert!(body["error"]["message"].as_str().unwrap().contains(message));
        assert_eq!(
            response
                .headers()
                .get(header::RETRY_AFTER)
                .map(|v| v.to_str().unwrap()),
            retry_after
        );
        assert!(upstream.accept().now_or_never().is_none());
    }

    #[tokio::test]
    async fn realtime_handshakes_enforce_key_quotas_before_dial() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let dir = tempfile::tempdir().unwrap();
            let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let app = test_app(dir.path(), upstream.local_addr().unwrap());
            let store = Arc::clone(&app.store);
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let relay = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                axum::serve(listener, server::router(app)).await.unwrap();
            });

            let first = tokio::spawn(dial(relay, Some("flat")));
            let (pending, _) = upstream.accept().await.unwrap();
            assert_refused(
                relay,
                &upstream,
                "flat",
                StatusCode::TOO_MANY_REQUESTS,
                "request budget",
                None,
            )
            .await;
            let first_upstream = accept_async(pending).await.unwrap();
            let first_client = first.await.unwrap().unwrap();
            assert_eq!(
                store.key_window_usage("flat", Millis(0)).unwrap().requests,
                1
            );
            assert_refused(
                relay,
                &upstream,
                "flat",
                StatusCode::TOO_MANY_REQUESTS,
                "request budget",
                None,
            )
            .await;
            drop((first_client, first_upstream));

            let rolling = tokio::spawn(dial(relay, Some("rolling")));
            let (failed, _) = upstream.accept().await.unwrap();
            drop(failed);
            let Err(WebSocketError::Http(response)) = rolling.await.unwrap() else {
                panic!("expected relay to report the failed upstream handshake");
            };
            assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
            assert_refused(
                relay,
                &upstream,
                "rolling",
                StatusCode::TOO_MANY_REQUESTS,
                "five-hour budget",
                Some("18000"),
            )
            .await;

            for window in ["session_5h", "weekly_1w", "monthly_30d"] {
                assert_refused(
                    relay,
                    &upstream,
                    window,
                    StatusCode::FORBIDDEN,
                    "cannot enforce token budgets",
                    None,
                )
                .await;
                assert_eq!(
                    store.key_window_usage(window, Millis(0)).unwrap().requests,
                    0
                );
            }
            assert_refused(
                relay,
                &upstream,
                "scoped",
                StatusCode::FORBIDDEN,
                "not permitted",
                None,
            )
            .await;
            assert_eq!(
                store
                    .key_window_usage("scoped", Millis(0))
                    .unwrap()
                    .requests,
                0
            );

            for key in [Some("unmetered"), None] {
                let client = tokio::spawn(dial(relay, key));
                let (incoming, _) = upstream.accept().await.unwrap();
                let upstream_socket = accept_async(incoming).await.unwrap();
                drop((client.await.unwrap().unwrap(), upstream_socket));
            }
            assert_eq!(
                store
                    .key_window_usage("unmetered", Millis(0))
                    .unwrap()
                    .requests,
                0
            );
            server.abort();
        })
        .await
        .expect("Realtime quota test timed out");
    }
}
