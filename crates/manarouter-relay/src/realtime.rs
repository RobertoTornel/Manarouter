//! `GET /v1/realtime`: the OpenAI realtime WebSocket surface.
//!
//! # What this module is
//!
//! A realtime session is a WebSocket that carries JSON events in both directions for as long as the
//! conversation lasts — an audio stream in one direction and events about it in the other. The
//! relay's job is deliberately narrow: authenticate the client key, resolve `?model=`, open **one**
//! upstream socket with the provider's own credential, and then move frames between the two sockets
//! without looking inside them. Nothing here parses an event, buffers a message, or reorders a
//! frame. The realtime protocol is stateful at both ends, so a proxy that reassembled messages would
//! break the stream it is carrying, and one that timed an idle socket out would hang up during the
//! silence between utterances.
//! For keys with request caps, each admitted handshake counts as one request. Keys with token
//! caps are refused because the frame pump cannot reserve and settle usage per turn.
//!
//! # Why the upstream socket is opened before the upgrade is answered
//!
//! `WebSocketUpgrade::on_upgrade` does not send the `101 Switching Protocols` itself: it returns a
//! [`Response`] that hyper turns into the handshake once the handler has returned. Everything that
//! can fail therefore happens *before* that response is built — the key, the model, the credential,
//! the URL, and the upstream handshake — so a refusal is an ordinary HTTP status the client can
//! read (`404`, `501`, `502`) rather than a socket that opens and immediately dies. Once the pump is
//! running, failures can only be reported on the wire, and they are: a close frame with the code and
//! reason that caused it, plus a `tracing::warn!` naming the provider.
//!
//! # What is not carried through
//!
//! * The client's own headers. The relay's client key lives in `Authorization`, and forwarding
//!   client headers to the provider would send that key upstream. Only the provider's configured
//!   headers, its credential, and the client's requested WebSocket subprotocol are sent.
//! * The provider's `proxy` setting. `tokio_tungstenite::connect_async` has no proxy support; a
//!   provider that needs one cannot be reached over this route, and the connect failure says so.
//! * `route_overrides` keys other than `realtime`. The route is a WebSocket, not a
//!   [`mr_core::dialect::RouteKind`], so it has no `as_config_key()`; the override is keyed by the
//!   literal `"realtime"` and an operator who writes a raw path (a key starting with `/`) gets a
//!   warning rather than a silent miss.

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
use mr_core::dialect::{AuthKind, Capability, Dialect};
use mr_core::ids::{new_id, Millis};
use mr_core::snapshot::{AccountPlan, ProviderPlan, Resolution, RoutingSnapshot, StepPlan};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame as UpstreamCloseFrame;
use tokio_tungstenite::tungstenite::Message as UpstreamMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use crate::quota::{Admission, QuotaTicket};
use crate::select;
use crate::server::{self, AppState};
// The URL-version and no-credential rules are shared with the HTTP surfaces rather than copied:
// a socket that versioned its base URL differently from every other route, or worded a
// missing-credential refusal differently, would be the same feature drifting in two places.
use crate::server::{
    base_version_segment, is_pure_version_segment, is_version_segment, no_credential_message,
};
use crate::state::AuthOutcome;
use mr_core::dialect::RouteKind;

/// The upstream socket, at whichever transport the base URL selected.
type UpstreamSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The path the realtime socket lives at when a provider has not overridden it.
///
/// OpenAI serves `GET /v1/realtime?model=…`; every OpenAI-shaped realtime provider keeps that
/// shape, which is why the default is a constant and not a per-provider field.
const DEFAULT_REALTIME_PATH: &str = "/v1/realtime";

/// The query parameter that names the model, and the one key the relay consumes from the client's
/// query string. Everything else is forwarded untouched.
const MODEL_PARAM: &str = "model";

/// The version an OpenAI-shaped API puts in front of its paths.
///
/// `server::dialect_version` is private to that module; this is the one entry of it this route can
/// reach, because a realtime socket exists only on the OpenAI surface.
const OPENAI_API_VERSION: &str = "v1";

/// The router fragment `server::router` merges.
///
/// The path is the full one the client asks for, `/v1/realtime`, because the relay's router mounts
/// complete paths (`/v1/chat/completions`, `/v1/messages`, …) rather than a versioned nest — a bare
/// `/realtime` here would answer a path no OpenAI client ever requests. Only this one path is
/// registered: `/v1/realtime/client_secrets` and `/v1/realtime/calls` are ordinary HTTP routes that
/// `server.rs` owns, and `Router::merge` panics on a path registered twice.
pub fn routes() -> Router<AppState> {
    Router::new().route("/v1/realtime", get(realtime))
}

/// `GET /v1/realtime?model=<provider/model>`.
async fn realtime(
    State(app): State<AppState>,
    peer: Option<axum::Extension<axum::extract::ConnectInfo<std::net::SocketAddr>>>,
    headers: HeaderMap,
    uri: Uri,
    upgrade: WebSocketUpgrade,
) -> Response {
    let client_ip =
        server::resolve_client_ip(peer.map(|axum::Extension(axum::extract::ConnectInfo(a))| a), &headers);
    // The client key is checked exactly as the HTTP surfaces check it, by the same function: a
    // WebSocket has no body to read, and the auth check reads only headers and the relay's key
    // table, so it is the whole of the authentication step. The *outcome* is kept rather than
    // discarded: the socket's model was chosen by this client, so a key scoped away from that
    // model — or from this route — must be refused here, before the upgrade.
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

    // The same scope rule the HTTP model routes apply at their gate. A socket is not exempt: the
    // model it dials is the client's choice, so a key scoped away from that model — or from the
    // realtime family of routes — is refused here, before the upgrade. The socket is the Realtime
    // capability's entry point and has no `RouteKind` of its own (it carries no JSON body), so
    // permission for either of the family's two route kinds counts as permission for it, and the
    // check itself is `permits` — the same predicate, glob rules and `*` semantics as everywhere
    // else. Combo scopes refuse a realtime dial outright, since the route is a direct
    // provider/model address rather than a combo.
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

    // One view of the table and one of the cooldown map, so the selection and the credential loop
    // below cannot see two different generations. The cooldown map is copied rather than held as a
    // guard: this function awaits, and a guard would pin the whole generation for the lifetime of
    // the handshake. The map is empty in the ordinary case, where the copy is free.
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
        // The provider can serve the model, just not as a WebSocket, and no amount of retrying
        // changes that: the SPEC asks for a refusal that names the reason, not a 404 that would
        // read as a typo in the model name.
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

    // Copied out of the snapshot so the guards can be dropped before the first await; a step and a
    // provider are plain data by design, which is what makes this cheap.
    let step = step.clone();
    let provider = provider.clone();
    let (path, is_operator_path) = realtime_path(&provider);
    drop(table);

    // Reserve one request across all upstream handshake attempts. The ticket settles when
    // this handler returns, even if the handshake fails. The frame pump has no per-turn
    // reservation or usage settlement, so keys with token caps cannot open this socket.
    let _ticket = match admit_handshake(&app, &auth, client_ip) {
        Ok(ticket) => ticket,
        Err(response) => return *response,
    };

    let subprotocol = headers.get(header::SEC_WEBSOCKET_PROTOCOL).cloned();

    // The upstream handshake is the slow, fallible part, and it happens here — while a status code
    // is still possible. Each account of the step gets its own attempt: the first credential may be
    // missing or the first host may be down, and a provider that holds several accounts must not
    // fail a session the second one can serve.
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
        let credential = match account_credential(&app, &step, account).await {
            Ok(Credential::Found {
                value,
                headers: oauth_headers,
            }) => Some((value, oauth_headers)),
            Ok(Credential::Missing) => {
                missing += 1;
                continue;
            }
            Ok(Credential::Unusable) => {
                unusable += 1;
                continue;
            }
            Err(error) => {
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
        let mut attached = false;
        if let Some((value, oauth_headers)) = credential {
            attached = apply_auth(&mut handshake_headers, &step.auth, Some(&value));
            if !oauth_headers.is_empty() {
                attached = true;
                for (name, value) in oauth_headers {
                    handshake_headers.insert(name, value);
                }
            }
        }
        if !attached {
            // A credential the relay cannot put on the wire — query-parameter auth, which a
            // handshake cannot express, or a header value the HTTP layer rejects — would leave the
            // upstream to answer an unauthenticated handshake with an opaque 401. Counting it as
            // unusable and trying the sibling account is the actionable answer.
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

    // The subprotocol is negotiated twice — once between the client and the relay, once between the
    // relay and the provider — so the provider's choice has to be echoed to the client. A browser
    // that asked for a protocol and is answered with none fails the connection, which is why this
    // is not left out.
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

/// What resolving `?model=` found.
enum Selection<'a> {
    /// A step whose provider declares the capability, in a dialect this route speaks.
    Found {
        step: &'a StepPlan,
        provider: &'a ProviderPlan,
    },
    /// Nothing matched the name at all.
    NotFound { reason: String },
    /// Something matched, but no provider serving it declares `realtime`.
    NoRealtime,
    /// A provider serves it, but not as an OpenAI-shaped WebSocket.
    Dialect {
        step: &'a StepPlan,
        provider: &'a ProviderPlan,
    },
}

/// Resolve a requested name and pick the first step that can carry a realtime session.
///
/// The order of the checks is the order of the answers the client can act on: a name that does not
/// resolve is a typo (`model_not_found`), a name that resolves to a provider without the capability
/// is a route the operator has not enabled (`unsupported_endpoint`), and a provider that declares
/// the capability but speaks another dialect is a limitation of this route (`501`).
///
/// Among the steps that qualify, one with a usable account comes first and the operator's order is
/// otherwise preserved. A step where *every* account is cooling down is still tried rather than
/// dropped: the cooldown is the relay's observation, the upstream is the authority on its own
/// availability, and refusing here would turn a stale cooldown into an outage.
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

/// Whether a dialect's upstream speaks the OpenAI realtime WebSocket protocol.
///
/// Only [`Dialect::OpenAi`] does. The other dialects in this build are HTTP request/response
/// shapes — Anthropic's Messages API, Google's `generateContent`, and the rest — and none of them
/// has a realtime socket to proxy. The SPEC is explicit that such a provider gets a `501` with the
/// reason rather than a socket that cannot work.
fn dialect_speaks_realtime(dialect: Dialect) -> bool {
    matches!(dialect, Dialect::OpenAi)
}

/// The path to append to the provider's base URL, and whether it came from `route_overrides`.
///
/// The override is keyed `"realtime"`, a literal. `RouteKind` has entries for the two HTTP helpers
/// that sit beside this socket — `realtime-client-secrets` and `realtime-calls` — but none for the
/// socket itself, so there is no `as_config_key()` to ask: the literal is the whole of the lookup,
/// and a legacy raw-path key is reported rather than ignored in silence.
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

/// Build the upstream WebSocket URL from a provider's base URL.
///
/// Mirrors [`server::build_url`]'s version handling — a base that already carries a version keeps
/// it, a path that carries one does not repeat it — and adds the two things a socket needs: the
/// scheme becomes `ws`/`wss`, and the query string carries `model` plus whatever the client sent
/// that the relay did not consume.
///
/// `None` means the base URL cannot name a WebSocket at all: an empty base, an unsupported scheme,
/// or a base that already has a query or fragment of its own, where appending another query would
/// produce something no upstream would parse.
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

    // A provider whose base URL already ends at the socket — the way a realtime-only endpoint is
    // usually configured — must not have the default path appended twice. An operator's explicit
    // override is still appended, because naming a path is a decision about the whole address.
    let base_ends_at_socket = !is_operator_path
        && base_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|segment| segment == "realtime");

    if base_ends_at_socket {
        // The base already names the socket, so nothing is appended and no version is touched.
        segments.clear();
    } else {
        // The version rule from `server::build_url`, unchanged: the version appears exactly once,
        // so a path that begins with one gives it up when the base already carries one, and gains
        // the dialect's when it carries none. The base's own version always stands, and an
        // operator's path is literal — only a version identical to the base's is dropped from it.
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

    let mut query = format!("{MODEL_PARAM}={}", encode_query_value(model));
    if !passthrough.is_empty() {
        query.push('&');
        query.push_str(passthrough);
    }
    url.push('?');
    url.push_str(&query);
    Some(url)
}

/// Split the client's query string into the model it names and everything else, verbatim.
///
/// The passthrough is kept byte-for-byte, not re-encoded: an unknown parameter is the upstream's to
/// interpret, and re-encoding could change what it means. `model` is consumed (the relay sends the
/// *step's* model, which is the upstream's own name for it) and percent-decoded, because a model id
/// may legitimately contain a slash that the client had to encode.
fn split_query(query: &str) -> (Option<String>, String) {
    let mut model = None;
    let mut passthrough = String::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = match pair.split_once('=') {
            Some((key, value)) => (key, value),
            None => (pair, ""),
        };
        if decode_query_value(key) == MODEL_PARAM {
            if model.is_none() {
                model = Some(decode_query_value(value));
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

/// Percent-decode one query-string component — [`mr_core::oauth::flow::url_decode`], which this
/// module used to carry a byte-for-byte copy of. Both decode `%XX`, read `+` as a space, and
/// leave invalid escapes verbatim; sharing one implementation keeps the socket's query parsing
/// from drifting against the OAuth surfaces' form parsing.
fn decode_query_value(value: &str) -> String {
    mr_core::oauth::flow::url_decode(value)
}

/// Percent-encode one query-string value — [`mr_core::oauth::flow::url_encode`], which this
/// module used to carry a byte-for-byte copy of. Both leave only RFC 3986's unreserved set bare.
fn encode_query_value(value: &str) -> String {
    mr_core::oauth::flow::url_encode(value)
}

/// The provider's configured headers, as the handshake's starting set.
///
/// A header the HTTP layer will not accept is reported and left off, which is what the HTTP path
/// does with the same map: a typo in one header must not make the whole route unusable.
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

/// The outbound handshake request: the upgrade the protocol requires, plus the headers decided
/// above.
///
/// The request is *generated* rather than assembled, because a WebSocket handshake is more than a
/// `GET`: it needs a random `sec-websocket-key`, the version, and the `upgrade`/`connection`
/// headers, and `IntoClientRequest` is what supplies them. A hand-built request gets answered
/// `400 Missing, duplicated or incorrect header sec-websocket-key` — which is exactly what the
/// end-to-end test below saw before this used the generator.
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

/// Connect to the upstream socket, bounded by the provider's connect timeout.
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
        // The timeout is a connect failure like any other: the caller reports it as a `502` and
        // moves to the next account, which may be a host that answers.
        Err(_) => Err(tokio_tungstenite::tungstenite::Error::Io(
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("the upstream handshake did not complete within {connect_timeout_ms} ms"),
            ),
        )),
    }
}

/// What one account can contribute to a handshake.
enum Credential {
    /// A value to attach, plus any extra headers an OAuth platform adds.
    Found {
        value: String,
        headers: Vec<(HeaderName, HeaderValue)>,
    },
    /// Nothing is stored under this account's reference.
    Missing,
    /// Something is referenced but cannot be turned into a usable credential.
    Unusable,
}

/// Resolve one account's credential, exactly as the HTTP path does.
///
/// This mirrors `server::account_credential`, which is private to that module. The rules are the
/// same and must stay the same: an OAuth account refreshes through the shared refresher and adds the
/// platform's own headers, a static account reads the vault with the one re-read that makes a key
/// added after startup visible, and a vault that cannot be read at all is a relay fault rather than
/// an account fault.
async fn account_credential(
    app: &AppState,
    step: &StepPlan,
    account: &AccountPlan,
) -> Result<Credential, mr_core::error::Error> {
    let Some(oauth_ref) = account.oauth_ref.as_deref() else {
        let stored = match stored_credential(app, account) {
            Ok(stored) => stored,
            Err(error) => return Err(error),
        };
        return Ok(match stored {
            StoredCredential::Found(value) => Credential::Found {
                value,
                headers: Vec::new(),
            },
            StoredCredential::Miss => {
                tracing::warn!(account = %account.id, "no credential in the vault for this account");
                Credential::Missing
            }
        });
    };

    let oauth_id = mr_core::OAuthCredentialId::from_raw(oauth_ref);
    let AuthKind::OAuth { platform } = &step.auth else {
        tracing::warn!(
            account = %account.id,
            "an OAuth account is attached to a step that does not use OAuth auth"
        );
        return Ok(Credential::Unusable);
    };
    let record = match app.oauth_store.get_oauth_credential(&oauth_id) {
        Ok(Some(record)) if record.platform == *platform => record,
        _ => {
            tracing::warn!(account = %account.id, "OAuth credential metadata is missing or mismatched");
            return Ok(Credential::Unusable);
        }
    };
    let Some(oauth_platform) = mr_core::oauth::platform(platform) else {
        tracing::warn!(platform, "OAuth platform is not available in this build");
        return Ok(Credential::Unusable);
    };
    let Some(refresher) = app.oauth_refreshers.get(platform) else {
        tracing::warn!(
            platform,
            "no OAuth refresher is registered for this platform"
        );
        return Ok(Credential::Unusable);
    };
    match refresher.ensure_fresh(&record.vault_ref, false).await {
        Ok(tokens) => Ok(Credential::Found {
            value: tokens.access_token.clone(),
            headers: oauth_platform.apply_credential(&tokens),
        }),
        Err(failure) => {
            tracing::warn!(platform, class = %failure.class, "OAuth credential refresh failed");
            Ok(Credential::Unusable)
        }
    }
}

/// The result of looking an account's static credential up in the vault.
enum StoredCredential {
    Found(String),
    Miss,
}

/// Look up one account's static credential in the vault.
///
/// The vault self-refreshes: `Vault::get` re-reads the file when another process has written it,
/// so a credential added or rotated after the relay started is visible on the first lookup —
/// there is no second-chance re-open to mirror any more. Mirrors `server::stored_credential`.
fn stored_credential(
    app: &AppState,
    account: &AccountPlan,
) -> Result<StoredCredential, mr_core::error::Error> {
    let Some(reference) = account.secret_ref.as_deref() else {
        return Ok(StoredCredential::Miss);
    };
    match app.vault.get(reference)? {
        Some(secret) => Ok(StoredCredential::Found(secret)),
        None => Ok(StoredCredential::Miss),
    }
}

/// Attach a credential to the handshake headers, returning whether anything was attached.
///
/// Mirrors `server::apply_auth`, which is private to that module and returns nothing. The one
/// deliberate divergence is the return value: the HTTP path warns and sends the request without the
/// credential when it cannot be applied, but a WebSocket handshake sent without one is answered with
/// an opaque `401` that the client cannot act on, so this route counts the account as unusable and
/// either tries a sibling account or answers `502` naming the provider.
fn apply_auth(headers: &mut HeaderMap, auth: &AuthKind, credential: Option<&str>) -> bool {
    let Some(credential) = credential else {
        return false;
    };
    match auth {
        AuthKind::Bearer | AuthKind::OAuth { .. } => insert_header(
            headers,
            header::AUTHORIZATION,
            format!("Bearer {credential}"),
        ),
        AuthKind::ApiKeyHeader { header: name } => {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                tracing::warn!(
                    header = %name,
                    "the API-key header name is not a valid HTTP header; the credential cannot be attached"
                );
                return false;
            };
            insert_header(headers, name, credential.to_owned())
        }
        AuthKind::Header { name, prefix } => {
            let Ok(name) = HeaderName::from_bytes(name.as_bytes()) else {
                tracing::warn!(
                    header = %name,
                    "the auth header name is not a valid HTTP header; the credential cannot be attached"
                );
                return false;
            };
            insert_header(headers, name, format!("{prefix}{credential}"))
        }
        AuthKind::Modal => {
            let Some((key, secret)) = credential.split_once('.') else {
                tracing::warn!(
                    "a Modal credential is not \"TokenId.TokenSecret\"; the credential cannot be attached"
                );
                return false;
            };
            insert_header(
                headers,
                HeaderName::from_static("modal-key"),
                key.to_owned(),
            ) && insert_header(
                headers,
                HeaderName::from_static("modal-secret"),
                secret.to_owned(),
            )
        }
        AuthKind::QueryParam { param } => {
            // A handshake is a `GET` with no body; the credential would have to be in the URL. The
            // URL is built by `build_realtime_url`, which appends only `model` and the client's
            // passthrough, so this cannot be expressed without putting the secret somewhere it
            // would be logged. Refusing is the honest answer.
            tracing::warn!(
                param,
                "query-parameter authentication cannot be applied to a WebSocket handshake; \
                 the credential will be missing"
            );
            false
        }
    }
}

/// Insert one header, reporting whether the value was a valid header value.
fn insert_header(headers: &mut HeaderMap, name: HeaderName, value: String) -> bool {
    match HeaderValue::from_str(&value) {
        Ok(value) => {
            headers.insert(name, value);
            true
        }
        Err(_) => {
            tracing::warn!(
                header = %name,
                "could not build an auth header; the credential will be missing"
            );
            false
        }
    }
}

/// Move frames between the client and the upstream until either side closes.
///
/// Frames are forwarded as they arrive: `Text`, `Binary`, `Ping`, `Pong` and `Close` keep their
/// payloads and their order, and nothing is parsed, reassembled or dropped. The loop ends when a
/// side closes or fails, and the other side is closed with the same code and reason so neither end
/// is left waiting on a socket whose peer has gone.
///
/// There is deliberately **no idle timeout**. A realtime session is silent between utterances — the
/// client is recording, or the model is thinking, or the user has simply stopped talking — and any
/// timeout here would hang up on a session that is working exactly as intended.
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
                        // The close frame went upstream with its own code and reason; answering it
                        // here is what completes the handshake on the client side.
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

/// Translate a client frame for the upstream, or `None` for a frame that has no wire form.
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

/// Translate an upstream frame for the client, or `None` for a frame that has no wire form.
///
/// `tungstenite`'s message is `#[non_exhaustive]` and can carry a raw `Frame`, which is a
/// representation detail rather than something to forward; the arms below are the whole wire
/// vocabulary.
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
            quota_store: Arc::clone(&store),
            no_key_required: config.no_key_required,
            health: Arc::new(select::Health::new()),
            account_inflight: Arc::default(),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::default(),
            oauth_store: Arc::clone(&store),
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
            let store = Arc::clone(&app.quota_store);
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

            // A failed but admitted upstream handshake still consumes one request.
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
