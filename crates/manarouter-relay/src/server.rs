use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::body::Body as AxumBody;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Router;
use bytes::Bytes;
use futures_util::StreamExt;
use http_body_util::{BodyExt, BodyStream, StreamBody};
use mr_core::dialect::{AuthKind, Capability, Dialect, InputModality, ReasoningLevel, RouteKind};
use mr_core::ids::ProviderId;
use mr_core::oauth::platform as oauth_platform;
use mr_core::oauth::refresh::Refresher;
use mr_core::secret::Vault;
use mr_core::snapshot::{AccountPlan, ProviderPlan, Resolution, StepPlan};

use mr_dialects::{translate_request, TranslateCtx};

use crate::model_scan::{multipart_boundary, scan_multipart_model, scan_request_head, RequestHead};
use crate::proxy::ProxyEndpoint;
use crate::recovery::RerunFactory;
use crate::select::{self, Health};
use crate::state::{AuthOutcome, RelayState, RouteTable};
use crate::upstream::{UpstreamError, UpstreamRequest};

const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

const _: () = assert!(
    MAX_BODY_BYTES >= 16 * 1024 * 1024,
    "the limit must admit a realistic audio transcription"
);
const _: () = assert!(
    MAX_BODY_BYTES <= 64 * 1024 * 1024,
    "the limit must not be unbounded, or one client can exhaust memory"
);

pub(crate) enum BodyError {
    TooLarge,
    Read(String),
}

impl BodyError {
    pub(crate) fn into_response(self) -> Response {
        match self {
            Self::TooLarge => error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                Dialect::OpenAi,
                "payload_too_large",
                &format!("the request body exceeds {MAX_BODY_BYTES} bytes"),
            ),
            Self::Read(e) => error_response(
                StatusCode::BAD_REQUEST,
                Dialect::OpenAi,
                "invalid_request_error",
                &format!("the request body could not be read: {e}"),
            ),
        }
    }
}

#[derive(Clone)]
pub struct AppState {
    pub relay: Arc<RelayState>,
    pub no_key_required: bool,
    pub health: Arc<Health>,
    pub account_inflight: Arc<crate::state::AccountInflight>,
    pub vault: Arc<Vault>,
    pub oauth_refreshers: Arc<std::collections::HashMap<String, Arc<Refresher>>>,
    pub store: Arc<mr_core::store::Store>,
    pub quota: Arc<crate::quota::QuotaManager>,
    pub sticky_success: Arc<crate::sticky::StickySuccess>,
    pub activity: Arc<crate::activity::ActivityLog>,
    pub kv_usage: Arc<crate::kv_budget::AdmissionPool>,
    pub batch: Arc<crate::batch::BatchLane>,
    pub jobs: Arc<crate::jobs::JobLane>,
    pub auto_start_rentals: bool,
    pub waker: Arc<crate::modal_wake::ModalWaker>,

    pub kaggle_waker: Arc<crate::kaggle_wake::KaggleWaker>,
    pub rental_cooldown: mr_core::config::RentalCooldownConfig,
    pub control_token: Arc<str>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/hello", any(healthz))
        .route("/v1/chat/completions", any(dispatch_openai))
        .route("/v1/responses", any(dispatch_openai))
        .route("/v1/embeddings", any(dispatch_openai))
        .route("/v1/audio/transcriptions", any(dispatch_openai))
        .route("/v1/audio/translations", any(dispatch_openai))
        .route("/v1/audio/speech", any(dispatch_openai))
        .route("/v1/images/generations", any(dispatch_openai))
        .route("/v1/images/edits", any(dispatch_openai))
        .route("/v1/images/variations", any(dispatch_openai))
        .route("/v1/moderations", any(dispatch_openai))
        .route("/v1/ocr", any(dispatch_openai))
        .route("/v1/audio/voices", any(audio_voices))
        .route("/v1/videos", any(dispatch_openai))
        .route("/v1/videos/{*rest}", any(video_read))
        .route("/v1/realtime/client_secrets", post(realtime_session))
        .route("/v1/realtime/calls", post(realtime_session))
        .route("/v1/fine_tuning/jobs", any(fine_tuning))
        .route("/v1/fine_tuning/jobs/{*rest}", any(fine_tuning))
        .route("/v1/containers", any(containers))
        .route("/v1/containers/{*rest}", any(containers))
        .route("/v1/messages", any(dispatch_anthropic))
        .route("/v1/messages/count_tokens", any(dispatch_anthropic))
        .route("/v1/models", any(list_models))
        .route(
            "/v1/models/{*model}",
            get(retrieve_model).delete(delete_model),
        )
        .route(
            "/v1/files",
            post(crate::batch::create_file)
                .layer(DefaultBodyLimit::max(
                    crate::batch::MAX_FILE_BYTES + crate::uploads::MULTIPART_OVERHEAD_BYTES,
                ))
                .get(crate::batch::list_files),
        )
        .route(
            "/v1/files/{id}",
            get(crate::batch::retrieve_file).delete(crate::batch::delete_file),
        )
        .route("/v1/files/{id}/content", get(crate::batch::file_content))
        .route(
            "/v1/batches",
            post(crate::batch::create_batch).get(crate::batch::list_batches),
        )
        .route("/v1/batches/{id}", get(crate::batch::retrieve_batch))
        .route("/v1/batches/{id}/cancel", post(crate::batch::cancel_batch))
        .route(
            "/v1/jobs",
            post(crate::jobs::create_job).get(crate::jobs::list_jobs),
        )
        .route("/v1/jobs/{id}", get(crate::jobs::retrieve_job))
        .route("/v1/jobs/{id}/cancel", post(crate::jobs::cancel_job))
        .route(
            "/v1/jobs/{id}/artifacts/{name}",
            get(crate::jobs::artifact_download),
        )
        .route("/control/probe", post(control_probe))
        .route("/control/activity", get(control_activity))
        .route("/control/rental-death", post(control_rental_death))
        .merge(crate::responses::routes())
        .merge(crate::uploads::routes())
        .merge(crate::evals::routes())
        .merge(crate::vector_stores::routes())
        .merge(crate::realtime::routes())
        .merge(crate::workspace::routes())
        .with_state(state)
}

pub(crate) async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"status":"ok"}"#,
    )
}

#[derive(Debug, serde::Deserialize)]
struct ProbeRequest {
    model: String,
    #[serde(default)]
    prompt: Option<String>,
}

fn probe_payload(model: &str, prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": false,
    })
}

fn probe_responses_payload(model: &str, prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "input": [{"role": "user", "content": prompt}],
        "stream": false,
    })
}

fn probe_route(app: &AppState, model: &str) -> &'static str {
    let table = Arc::clone(&*app.relay.table());
    let steps: Vec<&StepPlan> = match table.snapshot.resolve(model) {
        Resolution::Direct { step, .. } => vec![step],
        Resolution::Combo { plan, .. } => plan.steps.iter().collect(),
        Resolution::NotFound { .. } => Vec::new(),
    };
    let declares = |capability: Capability| {
        steps.iter().any(|step| {
            table
                .snapshot
                .providers()
                .get(step.provider_index as usize)
                .is_some_and(|provider| provider.capabilities.contains(&capability))
        })
    };
    if declares(Capability::Chat) {
        "/v1/chat/completions"
    } else if declares(Capability::Responses) {
        "/v1/responses"
    } else {
        "/v1/chat/completions"
    }
}

fn probe_route_for_model(model: &str) -> Option<&'static str> {
    let bare = model
        .rsplit('/')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if bare.contains("embed") {
        return Some("/v1/embeddings");
    }
    let tts = bare.contains("-tts") || bare.contains("tts-") || bare.ends_with("tts");
    if tts {
        return Some("/v1/audio/speech");
    }
    None
}

const MAX_CONTROL_BODY_BYTES: usize = 64 * 1024;

fn control_auth_failure(
    peer: std::net::SocketAddr,
    app: &AppState,
    headers: &HeaderMap,
    not_local_code: &str,
    not_local_message: &str,
) -> Option<Response> {
    if !peer.ip().is_loopback() {
        return Some(json_response(
            StatusCode::FORBIDDEN,
            serde_json::json!({
                "error": {
                    "code": not_local_code,
                    "message": not_local_message,
                }
            }),
        ));
    }
    let presented = headers
        .get(mr_core::control_auth::HEADER)
        .and_then(|value| value.to_str().ok());
    if !presented.is_some_and(|presented| {
        mr_core::control_auth::tokens_match(app.control_token.as_ref(), presented)
    }) {
        return Some(json_response(
            StatusCode::UNAUTHORIZED,
            serde_json::json!({
                "error": {
                    "code": "control_unauthorized",
                    "message": "the control endpoint requires the relay's internal token",
                }
            }),
        ));
    }
    None
}

async fn control_json<T: serde::de::DeserializeOwned>(body: AxumBody) -> Result<T, Box<Response>> {
    let bytes = read_body(body, MAX_CONTROL_BODY_BYTES)
        .await
        .map_err(|error| Box::new(error.into_response()))?;
    serde_json::from_slice(&bytes).map_err(|e| {
        Box::new(json_response(
            StatusCode::BAD_REQUEST,
            serde_json::json!({
                "error": {
                    "code": "invalid_body",
                    "message": format!("the control request body could not be read: {e}"),
                }
            }),
        ))
    })
}

async fn control_probe(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    if let Some(response) = control_auth_failure(
        peer,
        &app,
        &headers,
        "probe_not_local",
        "the probe endpoint only accepts loopback callers",
    ) {
        return response;
    }
    let body: ProbeRequest = match control_json(body).await {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let prompt = body
        .prompt
        .filter(|prompt| !prompt.trim().is_empty())
        .unwrap_or_else(|| "Reply with the single word OK.".to_owned());
    let bare_model = body
        .model
        .rsplit('/')
        .next()
        .unwrap_or(&body.model)
        .to_ascii_lowercase();
    if bare_model.contains("ocr") {
        return json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "probe": "ocr",
                "ok": false,
                "code": "probe_needs_media",
                "message": "this model serves POST /v1/ocr and needs a document to read; the probe cannot invent one. Send a real request with a document_url to test it.",
            }),
        );
    }
    if bare_model.contains("voxtral") && !bare_model.contains("tts") {
        return json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "probe": "audio-transcription",
                "ok": false,
                "code": "probe_needs_media",
                "message": "this model transcribes audio; the probe carries none. Send a real multipart request to /v1/audio/transcriptions with a file to test it.",
            }),
        );
    }
    if probe_route_for_model(&body.model) == Some("/v1/audio/speech") {
        return json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            serde_json::json!({
                "probe": "audio-speech",
                "ok": false,
                "code": "probe_needs_voice",
                "message": "this model serves POST /v1/audio/speech and requires a voice_id (a cloned voice from your account) or ref_audio; the probe owns neither. Send a real request with a voice_id to test it.",
            }),
        );
    }
    let path = probe_route_for_model(&body.model).unwrap_or_else(|| probe_route(&app, &body.model));
    let payload = match path {
        "/v1/responses" => probe_responses_payload(&body.model, &prompt),
        "/v1/embeddings" => serde_json::json!({
            "model": body.model,
            "input": prompt,
        }),
        _ => probe_payload(&body.model, &prompt),
    };
    let Ok(bytes) = serde_json::to_vec(&payload) else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let Ok(uri) = path.parse::<Uri>() else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert("content-type", HeaderValue::from_static("application/json"));
    dispatch_routed(
        DispatchRequest {
            app,
            client_dialect: Dialect::OpenAi,
            method: Method::POST,
            uri,
            headers,
            body: AxumBody::from(bytes),
            pre_authorized: true,
            auth: None,
            pre_admitted: None,
            ticket: None,
            client_ip: None,
        },
        0,
        None,
    )
    .await
}

async fn control_activity(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = control_auth_failure(
        peer,
        &app,
        &headers,
        "activity_not_local",
        "the activity endpoint only accepts loopback callers",
    ) {
        return response;
    }
    let entries: Vec<serde_json::Value> = app
        .activity
        .snapshot()
        .iter()
        .map(crate::activity::Entry::to_json)
        .collect();
    let cooldowns = crate::select::Health::snapshot(&app.health);
    json_response(
        StatusCode::OK,
        serde_json::json!({ "entries": entries, "cooldowns": cooldowns }),
    )
}

#[derive(serde::Deserialize)]
struct PlatformDeath {
    platform: String,
    #[serde(default)]
    detail: Option<String>,
}

async fn control_rental_death(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    if let Some(response) = control_auth_failure(
        peer,
        &app,
        &headers,
        "rental_death_not_local",
        "the rental-death endpoint only accepts loopback callers",
    ) {
        return response;
    }
    let death: PlatformDeath = match control_json(body).await {
        Ok(death) => death,
        Err(response) => return *response,
    };
    let config = &app.rental_cooldown;
    if !config.enabled {
        return json_response(
            StatusCode::OK,
            serde_json::json!({ "parked": false, "reason": "rental cooldown is disabled" }),
        );
    }
    let (until_ms, secs) = app.health.park_platform(&death.platform, config);
    tracing::warn!(
        platform = %death.platform,
        secs,
        until_ms,
        detail = death.detail.as_deref().unwrap_or(""),
        "a rented machine died; the whole platform is parked before anything may try it again"
    );
    json_response(
        StatusCode::OK,
        serde_json::json!({ "parked": true, "platform": death.platform, "until_ms": until_ms, "secs": secs }),
    )
}

fn is_trusted_proxy_ip(ip: std::net::IpAddr) -> bool {
    let ip = ip.to_canonical();
    if ip.is_loopback() {
        return true;
    }
    match ip {
        std::net::IpAddr::V4(v4) => {
            let [a, b, _, _] = v4.octets();
            a == 100 && (b & 0b1100_0000) == 64
        }
        std::net::IpAddr::V6(v6) => {
            let [s0, s1, s2, ..] = v6.segments();
            s0 == 0xfd7a && s1 == 0x115c && s2 == 0xa1e0
        }
    }
}

pub(crate) fn resolve_client_ip(
    peer: Option<std::net::SocketAddr>,
    headers: &HeaderMap,
) -> Option<std::net::IpAddr> {
    let peer_ip = peer?.ip().to_canonical();
    if !is_trusted_proxy_ip(peer_ip) {
        return Some(peer_ip);
    }
    let mut forwarded = Vec::new();
    for value in headers.get_all("x-forwarded-for") {
        if let Ok(text) = value.to_str() {
            for part in text.split(',') {
                let candidate = part.trim().trim_start_matches('[').trim_end_matches(']');
                if let Ok(ip) = candidate.parse::<std::net::IpAddr>() {
                    forwarded.push(ip.to_canonical());
                }
            }
        }
    }
    if let Some(ip) = forwarded.into_iter().rev().find(|ip| !ip.is_loopback()) {
        return Some(ip);
    }
    if let Some(ip) = headers
        .get("x-real-ip")
        .and_then(|value| value.to_str().ok())
        .map(|s| s.trim().trim_start_matches('[').trim_end_matches(']'))
        .and_then(|s| s.parse::<std::net::IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_loopback())
    {
        return Some(ip);
    }
    Some(peer_ip)
}

async fn dispatch_openai(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    dispatch(app, Dialect::OpenAi, method, uri, headers, body, client_ip).await
}

async fn dispatch_anthropic(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    dispatch(app, Dialect::Anthropic, method, uri, headers, body, client_ip).await
}

fn model_listing_with_learning(
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    relay: Option<&RelayState>,
) -> Vec<serde_json::Value> {
    let mut data = Vec::new();
    for combo in snapshot.combos() {
        data.push(combo_model_row(combo, &combo.name, None));
        for level in combo_listed_levels(combo) {
            let id = format!("{}-{}", combo.name, level.as_str());
            data.push(combo_model_row(combo, &id, Some(level)));
        }
    }

    for provider in snapshot.providers() {
        for step in &provider.steps {
            let base = format!("{}/{}", provider.id, step.model);
            data.push(provider_model_row(provider, step, relay, &base, None));
            for level in listed_levels(step) {
                let id = format!("{base}-{}", level.as_str());
                data.push(provider_model_row(provider, step, relay, &id, Some(level)));
            }
        }
    }
    data
}

fn model_row(id: &str, owner: &str, metadata: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": id, "object": "model", "created": 0, "owned_by": owner,
        "manarouter": metadata,
    })
}

fn combo_model_row(
    combo: &mr_core::snapshot::ComboPlan,
    id: &str,
    level: Option<ReasoningLevel>,
) -> serde_json::Value {
    let mut metadata = serde_json::json!({
        "kind": "combo", "strategy": combo.strategy.as_str(), "steps": combo.steps.len(),
    });
    if let Some(level) = level {
        metadata["reasoning_level"] = level.as_str().into();
    }
    model_row(id, "manarouter", metadata)
}

fn provider_model_row(
    provider: &mr_core::snapshot::ProviderPlan,
    step: &StepPlan,
    relay: Option<&RelayState>,
    id: &str,
    level: Option<ReasoningLevel>,
) -> serde_json::Value {
    let mut metadata = serde_json::json!({
        "kind": "provider", "dialect": provider.dialect.as_str(),
    });
    if let Some(level) = level {
        metadata["reasoning_level"] = level.as_str().into();
    } else {
        let default = ReasoningLevel::from_u8(step.default_level).unwrap_or(ReasoningLevel::None);
        metadata["default_reasoning_level"] = default.as_str().into();
        metadata["reasoning_levels"] = step.levels().iter().map(|l| l.as_str()).collect();
        metadata["input_modalities"] = InputModality::ALL
            .into_iter()
            .filter(|&modality| {
                step.accepts_modality(modality)
                    && relay.is_none_or(|relay| {
                        !relay.modality_failed(step.provider_id.as_str(), &step.model, modality)
                    })
            })
            .map(InputModality::as_str)
            .collect();
    }
    model_row(id, provider.id.as_str(), metadata)
}

fn listed_levels(step: &StepPlan) -> Vec<ReasoningLevel> {
    if ends_in_level_word(&step.model) {
        return Vec::new();
    }
    step.levels()
}

fn combo_listed_levels(combo: &mr_core::snapshot::ComboPlan) -> Vec<ReasoningLevel> {
    if ends_in_level_word(&combo.name) {
        return Vec::new();
    }
    let mut mask = 0u32;
    for step in &combo.steps {
        for level in step.levels() {
            mask |= 1u32 << level.rank();
        }
    }
    ReasoningLevel::ALL
        .into_iter()
        .filter(|level| mask & (1u32 << level.rank()) != 0)
        .collect()
}

fn ends_in_level_word(name: &str) -> bool {
    ReasoningLevel::ALL.into_iter().any(|level| {
        let suffix = level.as_str();
        name.len() > suffix.len()
            && name.ends_with(suffix)
            && name.as_bytes()[name.len() - suffix.len() - 1] == b'-'
    })
}

fn listed_model_row(
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    relay: Option<&RelayState>,
    name: &str,
) -> Option<serde_json::Value> {
    for combo in snapshot.combos() {
        if let Some(level) = listed_model_match(name, &combo.name, || combo_listed_levels(combo)) {
            return Some(combo_model_row(combo, name, level));
        }
    }

    for provider in snapshot.providers() {
        let Some(model) = name
            .strip_prefix(provider.id.as_str())
            .and_then(|tail| tail.strip_prefix('/'))
        else {
            continue;
        };
        for step in &provider.steps {
            if let Some(level) = listed_model_match(model, &step.model, || listed_levels(step)) {
                return Some(provider_model_row(provider, step, relay, name, level));
            }
        }
    }
    None
}

fn listed_model_match(
    name: &str,
    base: &str,
    levels: impl FnOnce() -> Vec<ReasoningLevel>,
) -> Option<Option<ReasoningLevel>> {
    let tail = name.strip_prefix(base)?;
    if tail.is_empty() {
        return Some(None);
    }
    let suffix = tail.strip_prefix('-')?;
    levels()
        .into_iter()
        .find(|level| level.as_str() == suffix)
        .map(Some)
}

async fn list_models(State(app): State<AppState>, headers: HeaderMap) -> Response {
    let presented = presented_key(&headers);
    let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if !auth.is_allowed() {
        return auth_error(&auth, Dialect::OpenAi);
    }

    let table = app.relay.table();
    let data = match &auth {
        AuthOutcome::Ok(key) => model_listing_with_learning(&table.snapshot, Some(&app.relay))
            .into_iter()
            .filter(|row| {
                row.get("id")
                    .and_then(|id| id.as_str())
                    .is_some_and(|id| key_can_see_model(&table.snapshot, key, id))
            })
            .collect::<Vec<_>>(),
        _ => model_listing_with_learning(&table.snapshot, Some(&app.relay)),
    };

    json_response(
        StatusCode::OK,
        serde_json::json!({ "object": "list", "data": data }),
    )
}

fn key_can_see_model(
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    key: &crate::state::KeyEntry,
    id: &str,
) -> bool {
    if key.allow_combos.is_empty() && key.allow_models.is_empty() {
        return true;
    }
    let combo_ok = if key.allow_combos.is_empty() {
        true
    } else {
        snapshot.combos().iter().any(|plan| {
            let scoped = key
                .allow_combos
                .iter()
                .any(|scope| scope == plan.id.as_str() || scope == plan.name.as_str());
            if !scoped {
                return false;
            }
            if id == plan.name.as_str() {
                return true;
            }
            id.strip_prefix(&format!("{}-", plan.name))
                .is_some_and(|suffix| {
                    combo_listed_levels(plan)
                        .iter()
                        .any(|level| level.as_str() == suffix)
                })
                || plan.steps.iter().any(|step| {
                    step.model == id
                        || snapshot
                            .providers()
                            .get(step.provider_index as usize)
                            .is_some_and(|provider| format!("{}/{}", provider.id, step.model) == id)
                })
        })
    };
    if !combo_ok {
        return false;
    }
    key.allow_models.is_empty()
        || key
            .allow_models
            .iter()
            .any(|pattern| mr_core::model::glob_match(pattern, id) || pattern == "*")
}

async fn retrieve_model(
    State(app): State<AppState>,
    Path(model): Path<String>,
    headers: HeaderMap,
) -> Response {
    let presented = presented_key(&headers);
    let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if !auth.is_allowed() {
        return auth_error(&auth, Dialect::OpenAi);
    }

    let table = app.relay.table();
    let model = model.strip_prefix('/').unwrap_or(&model);
    let scoped = match &auth {
        AuthOutcome::Ok(key) => !key_can_see_model(&table.snapshot, key, model),
        _ => false,
    };
    if scoped {
        return error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "model_not_found",
            &format!("the model \"{model}\" is not in this key's scope"),
        );
    }
    match listed_model_row(&table.snapshot, Some(&app.relay), model) {
        Some(row) => json_response(StatusCode::OK, row),
        None => error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "model_not_found",
            &format!("the model \"{model}\" does not exist"),
        ),
    }
}

async fn delete_model(
    State(app): State<AppState>,
    Path(model): Path<String>,
    headers: HeaderMap,
) -> Response {
    let presented = presented_key(&headers);
    let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if !auth.is_allowed() {
        return auth_error(&auth, Dialect::OpenAi);
    }

    let table = app.relay.table();
    let model = model.strip_prefix('/').unwrap_or(&model);
    if listed_model_row(&table.snapshot, Some(&app.relay), model).is_none() {
        return error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "model_not_found",
            &format!("the model \"{model}\" does not exist"),
        );
    }

    error_response(
        StatusCode::BAD_REQUEST,
        Dialect::OpenAi,
        "invalid_request_error",
        "deleting a model is only possible for a fine-tuned model on a provider that serves fine-tuning, and this model is not one",
    )
}

#[allow(dead_code)]
struct ShapeTarget<'a> {
    app: &'a AppState,
    provider: &'a ProviderPlan,
    step: &'a StepPlan,
    account: &'a AccountPlan,
    credential: Option<&'a str>,
    proxy: Option<&'a ProxyEndpoint>,
}

type ShapedBody<'a> = Pin<Box<dyn Future<Output = Bytes> + Send + 'a>>;

type BodyShaper = for<'a> fn(Bytes, ShapeTarget<'a>) -> ShapedBody<'a>;

fn passthrough_body<'a>(body: Bytes, _target: ShapeTarget<'a>) -> ShapedBody<'a> {
    Box::pin(async move { body })
}

const FINE_TUNING_FILE_FIELDS: [&str; 2] = ["training_file", "validation_file"];

const MAX_STAGE_ANSWER_BYTES: usize = 64 * 1024;

fn fine_tuning_body<'a>(body: Bytes, target: ShapeTarget<'a>) -> ShapedBody<'a> {
    Box::pin(stage_fine_tuning_files(body, target))
}

async fn stage_fine_tuning_files(body: Bytes, target: ShapeTarget<'_>) -> Bytes {
    let Some(mut request) = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .filter(serde_json::Value::is_object)
    else {
        return body;
    };
    let mut staged = false;
    for field in FINE_TUNING_FILE_FIELDS {
        let Some(local_id) = request
            .get(field)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(bytes) = target.app.batch.file_bytes(&local_id).await else {
            continue;
        };
        let filename = target
            .app
            .batch
            .file_name(&local_id)
            .unwrap_or_else(|| format!("{local_id}.jsonl"));
        match upload_training_file(&target, &filename, bytes).await {
            Ok(provider_id) => {
                request[field] = serde_json::Value::String(provider_id);
                staged = true;
            }
            Err(reason) => tracing::warn!(
                field,
                file = %local_id,
                %reason,
                "a training file could not be staged; the provider is being asked for a local id"
            ),
        }
    }
    if !staged {
        return body;
    }
    serde_json::to_vec(&request)
        .map(Bytes::from)
        .unwrap_or(body)
}

async fn upload_training_file(
    target: &ShapeTarget<'_>,
    filename: &str,
    bytes: Vec<u8>,
) -> Result<String, String> {
    let Some(credential) = target.credential else {
        return Err("the account has no credential to authenticate the upload with".to_owned());
    };
    if matches!(
        target.step.auth,
        AuthKind::OAuth { .. } | AuthKind::QueryParam { .. }
    ) {
        return Err(
            "this account's authentication cannot be presented on a file upload".to_owned(),
        );
    }
    let Some(url) = build_url(target.step, UpstreamPath::Dialect("/v1/files")) else {
        return Err("the provider's base URL is empty".to_owned());
    };
    let filename: String = filename
        .chars()
        .map(|c| {
            if matches!(c, '"' | '\\' | '\r' | '\n') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let boundary = format!("manarouter-{}", mr_core::ids::new_id());
    let mut payload = Vec::with_capacity(bytes.len() + 512);
    payload.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"purpose\"\r\n\r\nfine-tune\r\n"
        )
        .as_bytes(),
    );
    payload.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/jsonl\r\n\r\n"
        )
        .as_bytes(),
    );
    payload.extend_from_slice(&bytes);
    payload.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let content_type = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(|_| "the multipart boundary is not a valid header value".to_owned())?;
    let mut client_headers = HeaderMap::new();
    client_headers.insert(axum::http::header::CONTENT_TYPE, content_type);
    client_headers.insert(
        axum::http::header::ACCEPT,
        HeaderValue::from_static("application/json"),
    );
    let head = RequestHead {
        model: None,
        model_decoded: None,
        stream: None,
        n: None,
    };
    let request = UpstreamRequest {
        method: Method::POST,
        url,
        headers: upstream_headers(
            target.provider,
            target.step,
            Some(credential),
            &client_headers,
            &head,
            false,
            None,
            &[],
        ),
        proxy: target.proxy.cloned(),
        body: Bytes::from(payload),
        http2: target.provider.http2,
        connect_timeout: Duration::from_millis(target.step.connect_timeout_ms),
        ttfb_timeout: Duration::from_millis(target.step.ttfb_timeout_ms.max(300_000)),
        total_timeout: Some(Duration::from_millis(
            target.step.total_timeout_ms.max(600_000),
        )),
    };
    let response = target
        .app
        .relay
        .upstream()
        .send(request)
        .await
        .map_err(|error| format!("the upload could not be sent: {error}"))?;
    let status = response.status;
    let answer = http_body_util::Limited::new(response.body, MAX_STAGE_ANSWER_BYTES)
        .collect()
        .await
        .map_err(|error| format!("the upload's answer could not be read: {error}"))?
        .to_bytes();
    if !status.is_success() {
        return Err(format!(
            "the provider answered {status} to the upload: {}",
            String::from_utf8_lossy(&answer[..answer.len().min(512)])
        ));
    }
    let answer: serde_json::Value = serde_json::from_slice(&answer)
        .map_err(|_| "the upload's answer was not JSON".to_owned())?;
    answer
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| "the upload's answer carried no file id".to_owned())
}

fn has_dot_segment(path: &str) -> bool {
    path.contains('\\')
        || path.split('/').any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
            )
        })
}

fn forwardable_query(query: Option<&str>) -> Option<String> {
    let kept: Vec<&str> = query?
        .split('&')
        .filter(|pair| !pair.is_empty() && pair.split('=').next() != Some("provider"))
        .collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

fn query_provider(query: Option<&str>) -> Option<String> {
    let query = query?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "provider" && !value.is_empty()).then(|| value.to_owned())
    })
}

fn model_optional_capability(route: RouteKind) -> Option<Capability> {
    match route {
        RouteKind::Moderations => Some(Capability::Moderations),
        RouteKind::ImagesEdits => Some(Capability::ImagesEdits),
        RouteKind::ImagesVariations => Some(Capability::ImagesVariations),
        _ => None,
    }
}

const FINE_TUNING_CREDIT_FLOOR_CENTS: u64 = 1_500;

const FINE_TUNING_CREDIT_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

fn credit_cents_from_usd(usd: f64) -> Option<u64> {
    (usd.is_finite() && usd >= 0.0).then(|| (usd * 100.0).round() as u64)
}

fn known_credit_cents(
    app: &AppState,
    provider: &ProviderPlan,
    account: &AccountPlan,
    now_ms: i64,
) -> Option<u64> {
    if let Some(cents) = account.credit_cents {
        return Some(cents);
    }
    let rows = app
        .store
        .provider_quota_state(provider.id.as_str())
        .ok()?;
    let row = rows.iter().find(|row| row.account_id == account.id)?;
    let age = now_ms.saturating_sub(row.fetched_at.as_millis());
    if !(0..=FINE_TUNING_CREDIT_MAX_AGE_MS).contains(&age) {
        return None;
    }
    cached_usd_credit_cents(&row.payload)
}

fn cached_usd_credit_cents(payload: &str) -> Option<u64> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    let usd = |figure: &serde_json::Value| -> bool {
        figure.get("unit").and_then(|unit| unit.as_str()) == Some("USD")
    };
    let reported = |figure: &serde_json::Value| -> bool {
        figure.get("unlimited").and_then(|flag| flag.as_bool()) != Some(true)
            && figure
                .get("fraction_reported")
                .and_then(|flag| flag.as_bool())
                == Some(true)
    };
    if let Some(credit) = value.get("credit") {
        if usd(credit) && reported(credit) {
            if let Some(cents) = credit
                .get("remaining")
                .and_then(|remaining| remaining.as_f64())
                .and_then(credit_cents_from_usd)
            {
                return Some(cents);
            }
        }
    }
    value
        .get("windows")
        .and_then(|windows| windows.as_array())
        .into_iter()
        .flatten()
        .filter(|window| usd(window) && reported(window))
        .filter_map(|window| {
            window
                .get("remaining")
                .and_then(|remaining| remaining.as_f64())
                .and_then(credit_cents_from_usd)
        })
        .max()
}

fn starts_a_fine_tuning_job(capability: Capability, method: &Method, path: &str) -> bool {
    capability == Capability::FineTuning
        && *method == Method::POST
        && path == "/v1/fine_tuning/jobs"
}

type FundedAccount<'a> = (
    u64,
    (
        &'a AccountPlan,
        Option<String>,
        Vec<(HeaderName, HeaderValue)>,
    ),
);

#[allow(clippy::too_many_arguments)]
async fn forward_to_capability(
    app: AppState,
    capability: Capability,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
    shape: BodyShaper,
    client_ip: Option<std::net::IpAddr>,
) -> Response {
    let presented = presented_key(&headers);
    let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if !auth.is_allowed() {
        return auth_error(&auth, Dialect::OpenAi);
    }

    let bytes = match read_body(body, MAX_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(e) => return e.into_response(),
    };
    let head = scan_request_head(&bytes);
    let route = route_kind_for(uri.path());

    if let AuthOutcome::Ok(key) = &auth {
        if !key.allow_combos.is_empty() {
            return error_response(
                StatusCode::FORBIDDEN,
                Dialect::OpenAi,
                "key_scope_refused",
                &format!(
                    "this client key is scoped to the combos: {}",
                    key.allow_combos.join(", ")
                ),
            );
        }
        let model_name = requested_model(&head, &bytes).unwrap_or_default();
        if !key.permits(&model_name, route) {
            return error_response(
                StatusCode::FORBIDDEN,
                Dialect::OpenAi,
                "key_scope_refused",
                "this client key is not permitted to call this route",
            );
        }
    }

    let ticket = match &auth {
        AuthOutcome::Ok(entry) if entry.is_metered() => {
            let request_id = mr_core::ids::new_id();
            let estimate = crate::quota::estimate_prompt_tokens(bytes.len());
            match app.quota.admit_with_ip(
                &entry.id,
                &entry.limits,
                entry.limit_requests,
                &request_id,
                estimate,
                mr_core::ids::Millis::now(),
                client_ip,
            ) {
                crate::quota::Admission::Allowed(ticket) => Some(ticket),
                crate::quota::Admission::Unmetered => Some(app.quota.observe(
                    &entry.id,
                    &request_id,
                    mr_core::ids::Millis::now(),
                    Some(bytes.len() as u64),
                )),
                crate::quota::Admission::Denied(denial) => {
                    return quota_error(&denial, Dialect::OpenAi);
                }
            }
        }
        AuthOutcome::Ok(entry) => Some(app.quota.observe(
            &entry.id,
            &mr_core::ids::new_id(),
            mr_core::ids::Millis::now(),
            Some(bytes.len() as u64),
        )),
        _ => None,
    };

    forward_with_bytes(
        &app, capability, method, uri, headers, bytes, head, shape, ticket,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn forward_with_bytes(
    app: &AppState,
    capability: Capability,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
    head: RequestHead,
    shape: BodyShaper,
    ticket: Option<Arc<crate::quota::QuotaTicket>>,
) -> Response {
    if has_dot_segment(uri.path()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            Dialect::OpenAi,
            "invalid_request_error",
            "the request path must not contain dot segments",
        );
    }
    let app = app.clone();
    let mut ticket = ticket;
    let table = app.relay.table();
    let wanted = query_provider(uri.query());
    let health = app.health.view();
    let now_ms = mr_core::ids::now_millis().max(0) as u64;

    let mut targets: Vec<(&ProviderPlan, &StepPlan)> = Vec::new();
    for provider in table.snapshot.providers() {
        if !provider.capabilities.contains(&capability) {
            continue;
        }
        if wanted
            .as_deref()
            .is_some_and(|wanted| provider.id.as_str() != wanted)
        {
            continue;
        }
        if let Some(step) = provider.steps.first() {
            targets.push((provider, step));
        }
    }
    if targets.is_empty() {
        let detail = match wanted.as_deref() {
            Some(wanted) => format!(
                "no provider named {wanted:?} declares the {} capability",
                capability.as_str()
            ),
            None => format!(
                "the route {} requires the {} capability, and no provider declares it",
                uri.path(),
                capability.as_str()
            ),
        };
        return error_response(
            StatusCode::NOT_FOUND,
            Dialect::OpenAi,
            "unsupported_endpoint",
            &detail,
        );
    }

    let mut last_failure: Option<Response> = None;
    let load = app.account_inflight.snapshot();
    for (provider, step) in targets {
        let counter = table.advance_account_rr(step);
        let candidates = select::account_candidates_with_load(
            provider,
            provider.key_strategy,
            counter,
            &health,
            now_ms,
            &step.model,
            &load,
        );
        let candidates = crate::account_spend::filter_spent_candidates(
            candidates,
            &app.store,
            &step.model,
            now_ms,
        );
        let mut usable = Vec::new();
        for account in candidates {
            match account_credential(&app, step, account).await {
                AccountCredential::Usable {
                    credential,
                    oauth_headers,
                    ..
                } => usable.push((account, credential, oauth_headers)),
                AccountCredential::Unusable(_) => continue,
                AccountCredential::VaultUnreadable(e) => {
                    tracing::error!(error = %e, "the credential vault could not be read");
                    return error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        Dialect::OpenAi,
                        "server_error",
                        "the credential vault could not be read, so no account's credential could be used",
                    );
                }
            }
        }
        if usable.is_empty() {
            last_failure = Some(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                Dialect::OpenAi,
                "no_usable_accounts",
                &format!(
                    "no account for `{}` has a usable credential; attach one with \
                     `mr account add {} --secret-stdin`",
                    provider.id, provider.id
                ),
            ));
            continue;
        }

        if starts_a_fine_tuning_job(capability, &method, uri.path()) {
            let mut funded: Vec<FundedAccount<'_>> = usable
                .drain(..)
                .filter_map(|entry| {
                    let cents = known_credit_cents(&app, provider, entry.0, now_ms as i64)?;
                    (cents > FINE_TUNING_CREDIT_FLOOR_CENTS).then_some((cents, entry))
                })
                .collect();
            funded.sort_by_key(|(cents, _)| std::cmp::Reverse(*cents));
            usable = funded.into_iter().map(|(_, entry)| entry).collect();
            if usable.is_empty() {
                last_failure = Some(error_response(
                    StatusCode::PAYMENT_REQUIRED,
                    Dialect::OpenAi,
                    "insufficient_credit",
                    &format!(
                        "no account for `{}` has more than $15.00 of known credit, and starting a \
                         fine-tuning job requires it; declare a balance with \
                         `mr account set-credit {} --usd <amount>` or refresh the provider's quota",
                        provider.id, provider.id
                    ),
                ));
                continue;
            }
        }

        for (account, credential, oauth_headers) in usable {
            let spend_ticket = crate::account_spend::AccountSpendTicket::open(
                std::sync::Arc::clone(&app.store),
                std::sync::Arc::clone(&app.health),
                provider.id.as_str(),
                account,
                Some(&step.model),
                now_ms,
            );
            let built_url = match build_url(step, UpstreamPath::Dialect(uri.path())) {
                Some(built_url) => built_url,
                None => {
                    tracing::warn!(
                        provider = %provider.id,
                        "the capability-addressed request skipped a provider with no usable base URL"
                    );
                    last_failure = Some(error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "upstream_error",
                        &format!("provider {:?} has no usable base URL", provider.id.as_str()),
                    ));
                    continue;
                }
            };
            let url = match mr_core::placeholders::substitute(&built_url, &account.placeholders) {
                Ok(url) => url,
                Err(problem) => {
                    tracing::warn!(
                        provider = %provider.id,
                        account = account.label.as_deref().unwrap_or(account.id.as_str()),
                        "the capability-addressed request skipped an account with an unfilled placeholder"
                    );
                    last_failure = Some(error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "account_placeholder_unfilled",
                        &format!(
                            "provider {:?} account {:?}: {}",
                            provider.id.as_str(),
                            account.label.as_deref().unwrap_or(account.id.as_str()),
                            problem.message()
                        ),
                    ));
                    continue;
                }
            };
            let url = match forwardable_query(uri.query()) {
                Some(query) => {
                    let separator = if url.contains('?') { '&' } else { '?' };
                    format!("{url}{separator}{query}")
                }
                None => url,
            };
            let proxy = match resolve_proxy(&app, &table.snapshot, provider, account) {
                Ok(proxy) => proxy,
                Err(message) => {
                    return error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "proxy_error",
                        message,
                    )
                }
            };
            let shaped = shape(
                bytes.clone(),
                ShapeTarget {
                    app: &app,
                    provider,
                    step,
                    account,
                    credential: credential.as_deref(),
                    proxy: proxy.as_ref(),
                },
            )
            .await;
            let request = UpstreamRequest {
                method: method.clone(),
                url,
                headers: upstream_headers(
                    provider,
                    step,
                    credential.as_deref(),
                    &headers,
                    &head,
                    false,
                    None,
                    &oauth_headers,
                ),
                proxy,
                body: shaped,
                http2: provider.http2,
                connect_timeout: Duration::from_millis(step.connect_timeout_ms),
                ttfb_timeout: Duration::from_millis(step.ttfb_timeout_ms),
                total_timeout: (step.total_timeout_ms > 0)
                    .then(|| Duration::from_millis(step.total_timeout_ms)),
            };
            match app.relay.upstream().send(request).await {
                Ok(response) => {
                    if response.status.is_success() {
                        app.health.record_success(
                            step.provider_id.as_str(),
                            account.id.as_str(),
                            &step.model,
                        );
                        return build_response_with_spend(response, ticket.take(), spend_ticket);
                    }
                    let refusal = response
                        .body
                        .first_frame_bytes()
                        .and_then(|bytes| RefusalBody::parse(bytes).exhausted());
                    let refused_account = matches!(
                        response.status,
                        StatusCode::UNAUTHORIZED
                            | StatusCode::FORBIDDEN
                            | StatusCode::TOO_MANY_REQUESTS
                            | StatusCode::PAYMENT_REQUIRED
                    ) || refusal.is_some();
                    if refused_account {
                        let reason = refusal.map(|refusal| refusal.reason).unwrap_or_else(|| {
                            classify_status(response.status, step.dialect == Dialect::ModalVllm)
                        });
                        let wait = refusal
                            .and_then(|refusal| refusal.wait_ms)
                            .or_else(|| retry_after_ms(&response.headers));
                        let scope = refusal
                            .and_then(|refusal| refusal.scope)
                            .unwrap_or(provider.cooldown_scope);
                        app.health.cool_down(
                            &select::cooldown_key(
                                scope,
                                provider.id.as_str(),
                                account.id.as_str(),
                                &step.model,
                                reason,
                            ),
                            select::cooldown_until(
                                reason,
                                app.health.failures(
                                    scope,
                                    provider.id.as_str(),
                                    account.id.as_str(),
                                    &step.model,
                                ),
                                wait,
                                &app.relay.quota_config(),
                            ),
                            reason,
                        );
                        tracing::warn!(
                            provider = %provider.id,
                            status = %response.status,
                            reason = ?reason,
                            "the capability-addressed request was refused for this account"
                        );
                        last_failure = Some(build_response(response, None));
                        continue;
                    }
                    return build_response_with_spend(response, ticket.take(), spend_ticket);
                }
                Err(error) => {
                    tracing::warn!(
                        provider = %provider.id,
                        error = %error,
                        "the capability-addressed upstream request failed"
                    );
                    last_failure = Some(error_response(
                        StatusCode::BAD_GATEWAY,
                        Dialect::OpenAi,
                        "upstream_error",
                        &format!(
                            "provider {:?} could not be reached: {error}",
                            provider.id.as_str()
                        ),
                    ));
                }
            }
        }
    }

    last_failure.unwrap_or_else(|| {
        error_response(
            StatusCode::BAD_GATEWAY,
            Dialect::OpenAi,
            "upstream_error",
            "no provider that declares this capability could be reached",
        )
    })
}

async fn fine_tuning(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    forward_to_capability(
        app,
        Capability::FineTuning,
        method,
        uri,
        headers,
        body,
        fine_tuning_body,
        client_ip,
    )
    .await
}

async fn video_read(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    forward_to_capability(
        app,
        Capability::Video,
        method,
        uri,
        headers,
        body,
        passthrough_body,
        client_ip,
    )
    .await
}

async fn realtime_session(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    forward_to_capability(
        app,
        Capability::Realtime,
        method,
        uri,
        headers,
        body,
        passthrough_body,
        client_ip,
    )
    .await
}

async fn audio_voices(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let declares = app
        .relay
        .table()
        .snapshot
        .providers()
        .iter()
        .any(|provider| provider.capabilities.contains(&Capability::AudioSpeech));
    if !declares {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            Dialect::OpenAi,
            "unsupported_endpoint",
            "the route audio.voices requires the audio-speech capability, and no step's provider declares it",
        );
    }
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    forward_to_capability(
        app,
        Capability::AudioSpeech,
        method,
        uri,
        headers,
        body,
        passthrough_body,
        client_ip,
    )
    .await
}

async fn containers(
    State(app): State<AppState>,
    peer: Option<axum::Extension<ConnectInfo<std::net::SocketAddr>>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    let declares = app
        .relay
        .table()
        .snapshot
        .providers()
        .iter()
        .any(|provider| provider.capabilities.contains(&Capability::Containers));
    if !declares {
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            Dialect::OpenAi,
            "unsupported_endpoint",
            "the route containers requires the containers capability, and no provider declares it: \
             this router does not run containers itself, so it serves this surface only by proxying \
             to a provider that does",
        );
    }
    let client_ip = resolve_client_ip(peer.map(|axum::Extension(ConnectInfo(a))| a), &headers);
    forward_to_capability(
        app,
        Capability::Containers,
        method,
        uri,
        headers,
        body,
        passthrough_body,
        client_ip,
    )
    .await
}

enum OutgoingJson {
    Json(serde_json::Value),
    NonJson,
    InvalidJson,
}

fn parse_outgoing_json(headers: &HeaderMap, translated: bool, body: &[u8]) -> OutgoingJson {
    let declared_json = if translated {
        true
    } else if let Some(value) = headers.get("content-type").and_then(|v| v.to_str().ok()) {
        let media_type = value.split(';').next().unwrap_or_default().trim();
        let is_json = media_type.eq_ignore_ascii_case("application/json")
            || media_type.eq_ignore_ascii_case("text/json")
            || media_type
                .get(media_type.len().saturating_sub(5)..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case("+json"));
        if !is_json {
            return OutgoingJson::NonJson;
        }
        true
    } else {
        false
    };
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(value) => OutgoingJson::Json(value),
        Err(_) if declared_json => OutgoingJson::InvalidJson,
        Err(_) => OutgoingJson::NonJson,
    }
}

const DEFAULT_TRANSLATED_THINKING_CEILING: u32 = 32_000;

fn apply_reasoning_level(
    body: &mut serde_json::Value,
    step: &StepPlan,
    translated: bool,
    client_stated_cap: Option<u32>,
    level_override: Option<mr_core::dialect::ReasoningLevel>,
    route: RouteKind,
) -> Result<bool, String> {
    let chat_family = matches!(
        route,
        RouteKind::ChatCompletions
            | RouteKind::Responses
            | RouteKind::Messages
            | RouteKind::CountTokens
    );
    let rename_model = !translated;
    let level = match level_override {
        Some(level) if step.supports_level(level) => level,
        Some(_) => mr_core::dialect::ReasoningLevel::from_u8(
            step.default_level.max(
                step.levels()
                    .last()
                    .map(|l| l.rank())
                    .unwrap_or(mr_core::dialect::ReasoningLevel::None.rank()),
            ),
        )
        .unwrap_or(mr_core::dialect::ReasoningLevel::None),
        None => mr_core::dialect::ReasoningLevel::from_u8(step.level)
            .unwrap_or(mr_core::dialect::ReasoningLevel::None),
    };
    let fragment = step.reasoning_fragment_for(level);
    if fragment.is_none() && !rename_model {
        return Ok(false);
    }

    let anthropic_family = matches!(
        step.dialect,
        Dialect::Anthropic | Dialect::Zcode | Dialect::ClaudeCli | Dialect::Freecode
    );
    let synthesized_max_tokens = translated && anthropic_family && client_stated_cap.is_none();
    let output_cap = if synthesized_max_tokens {
        Some(
            step.max_output_tokens
                .unwrap_or(DEFAULT_TRANSLATED_THINKING_CEILING),
        )
    } else {
        stated_output_cap(body)
    };
    let Some(object) = body.as_object_mut() else {
        return Ok(false);
    };

    let mut changed = false;
    if rename_model {
        let differs = object
            .get("model")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|current| current != step.model);
        if differs {
            object.insert(
                "model".into(),
                serde_json::Value::String(step.model.clone()),
            );
            changed = true;
        }
    }

    if let (true, Some(fragment)) = (chat_family, fragment) {
        let mut fragment: serde_json::Value = serde_json::from_str(fragment)
            .map_err(|_| "the compiled reasoning fragment is not valid JSON".to_string())?;
        if !mr_core::snapshot::fit_thinking_budget(step.dialect, &mut fragment, output_cap) {
            fragment = serde_json::Value::Object(serde_json::Map::new());
        }
        if merge_reasoning(object, &fragment) {
            changed = true;
            if synthesized_max_tokens {
                if let Some(budget) = object
                    .get("thinking")
                    .and_then(serde_json::Value::as_object)
                    .filter(|t| {
                        t.get("type").and_then(serde_json::Value::as_str) == Some("enabled")
                    })
                    .and_then(|t| t.get("budget_tokens"))
                    .and_then(serde_json::Value::as_u64)
                {
                    let ceiling = u64::from(
                        step.max_output_tokens
                            .unwrap_or(DEFAULT_TRANSLATED_THINKING_CEILING),
                    );
                    let needed = budget
                        .saturating_add(u64::from(mr_core::snapshot::THINKING_HEADROOM_TOKENS))
                        .min(ceiling);
                    let current = object
                        .get("max_tokens")
                        .and_then(serde_json::Value::as_u64)
                        .unwrap_or(0);
                    if needed > current {
                        object.insert("max_tokens".into(), serde_json::json!(needed));
                    }
                }
            }
        }
    }

    Ok(changed)
}

fn apply_system_message(
    body: &mut serde_json::Value,
    dialect: mr_core::dialect::Dialect,
    message: Option<&str>,
) -> bool {
    let Some(message) = message.filter(|text| !text.trim().is_empty()) else {
        return false;
    };
    let Some(object) = body.as_object_mut() else {
        return false;
    };

    match dialect {
        mr_core::dialect::Dialect::Google
        | mr_core::dialect::Dialect::GoogleAiStudio
        | mr_core::dialect::Dialect::Antigravity => {
            let existing = object
                .get("systemInstruction")
                .and_then(|value| value.get("parts"))
                .and_then(|value| value.as_array())
                .cloned()
                .unwrap_or_default();
            let mut parts = vec![serde_json::json!({"text": message})];
            parts.extend(existing);
            object.insert(
                "systemInstruction".to_owned(),
                serde_json::json!({ "parts": parts }),
            );
            true
        }
        mr_core::dialect::Dialect::Anthropic
        | mr_core::dialect::Dialect::Zcode
        | mr_core::dialect::Dialect::ClaudeCli
        | mr_core::dialect::Dialect::Freecode => {
            let existing = object.get("system").cloned();
            let merged = match existing {
                None => serde_json::json!(message),
                Some(serde_json::Value::String(text)) => {
                    serde_json::json!(format!("{message}\n\n{text}"))
                }
                Some(serde_json::Value::Array(blocks)) => {
                    let mut all = vec![serde_json::json!({"type": "text", "text": message})];
                    all.extend(blocks);
                    serde_json::Value::Array(all)
                }
                Some(other) => other,
            };
            object.insert("system".to_owned(), merged);
            true
        }
        _ => {
            if let Some(messages) = object.get_mut("messages").and_then(|v| v.as_array_mut()) {
                messages.insert(0, serde_json::json!({"role": "system", "content": message}));
                true
            } else {
                false
            }
        }
    }
}

fn apply_request_overrides(
    body: &mut serde_json::Value,
    overrides: Option<&str>,
) -> Result<bool, String> {
    let Some(overrides) = overrides else {
        return Ok(false);
    };
    let fragment: serde_json::Value = serde_json::from_str(overrides)
        .map_err(|_| "the compiled request overrides are not valid JSON".to_string())?;
    if !fragment.is_object() {
        return Ok(false);
    }
    let Some(object) = body.as_object_mut() else {
        return Ok(false);
    };
    Ok(merge_reasoning(object, &fragment))
}

fn stated_output_cap(body: &serde_json::Value) -> Option<u32> {
    fn read(object: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u32> {
        keys.iter()
            .find_map(|key| object.get(*key).and_then(serde_json::Value::as_u64))
            .and_then(|value| u32::try_from(value).ok())
    }
    let top = body.as_object()?;
    read(
        top,
        &["max_tokens", "max_completion_tokens", "max_output_tokens"],
    )
    .or_else(|| {
        let generation = top
            .get("generationConfig")
            .or_else(|| top.get("request")?.get("generationConfig"))?
            .as_object()?;
        read(generation, &["maxOutputTokens", "max_output_tokens"])
    })
}

fn merge_reasoning(
    object: &mut serde_json::Map<String, serde_json::Value>,
    fragment: &serde_json::Value,
) -> bool {
    let Some(fragment) = fragment.as_object() else {
        return false;
    };
    let mut changed = false;
    for (key, value) in fragment {
        if key == "thinking" {
            if let Some(serde_json::Value::Object(existing)) = object.get(key) {
                if matches!(
                    existing.get("type").and_then(serde_json::Value::as_str),
                    Some("adaptive" | "disabled")
                ) {
                    continue;
                }
            }
        }
        match object.get_mut(key) {
            Some(serde_json::Value::Object(existing)) if value.is_object() => {
                changed |= merge_reasoning(existing, value);
            }
            Some(_) => {}
            None => {
                object.insert(key.clone(), value.clone());
                changed = true;
            }
        }
    }
    changed
}

fn apply_stream_usage(value: &mut serde_json::Value, token_budgeted: bool) -> (bool, bool) {
    if value.get("stream") != Some(&serde_json::Value::Bool(true)) {
        return (false, false);
    }
    let preference = value.pointer("/stream_options/include_usage");
    if preference == Some(&serde_json::Value::Bool(true))
        || (!token_budgeted && preference.is_some())
    {
        return (false, false);
    }
    let hide_usage = preference == Some(&serde_json::Value::Bool(false));
    let Some(object) = value.as_object_mut() else {
        return (false, false);
    };
    match object.get_mut("stream_options") {
        Some(serde_json::Value::Object(options)) => {
            options.insert("include_usage".into(), serde_json::Value::Bool(true));
        }
        _ => {
            object.insert(
                "stream_options".into(),
                serde_json::json!({"include_usage": true}),
            );
        }
    }
    (true, hide_usage)
}

fn drop_reasoning_fields(value: &mut serde_json::Value) -> bool {
    let mut dropped = false;
    if let Some(object) = value.as_object_mut() {
        for field in ["reasoning_content", "reasoning", "reasoning_details"] {
            if object.remove(field).is_some() {
                dropped = true;
            }
        }
        if let Some(assistant) = object.get_mut("assistant") {
            if drop_reasoning_fields(assistant) {
                dropped = true;
            }
        }
        if let Some(content) = object.get_mut("content") {
            if drop_reasoning_fields(content) {
                dropped = true;
            }
        }
        return dropped;
    }
    if let Some(array) = value.as_array_mut() {
        for entry in array {
            if drop_reasoning_fields(entry) {
                dropped = true;
            }
        }
        return dropped;
    }
    dropped
}

fn normalize_developer_role(body: &mut serde_json::Value, keep_metadata: bool) -> bool {
    let mut changed = false;
    if let Some(object) = body.as_object_mut() {
        for field in [
            "store",
            "metadata",
            "prompt_cache_key",
            "safety_identifier",
            "service_tier",
            "verbosity",
            "web_search_options",
        ] {
            if keep_metadata && field == "metadata" {
                continue;
            }
            if object.remove(field).is_some() {
                changed = true;
            }
        }
    }
    let Some(messages) = body.get_mut("messages").and_then(|m| m.as_array_mut()) else {
        return changed;
    };
    for message in messages {
        if drop_reasoning_fields(message) {
            changed = true;
        }
        let is_developer =
            message.get("role").and_then(serde_json::Value::as_str) == Some("developer");
        if is_developer {
            if let Some(message) = message.as_object_mut() {
                message.insert("role".into(), serde_json::Value::String("system".into()));
                changed = true;
            }
        }
    }
    changed
}

fn strip_auto_tool_choice(body: &mut serde_json::Value) -> bool {
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    if object.get("tool_choice") != Some(&serde_json::Value::String("auto".into())) {
        return false;
    }
    object.remove("tool_choice");
    true
}

static VIBE_SESSION_ID: OnceLock<String> = OnceLock::new();

fn vibe_session_id() -> &'static str {
    VIBE_SESSION_ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

fn inject_vibe_metadata(value: &mut serde_json::Value) -> (bool, bool) {
    let Some(object) = value.as_object_mut() else {
        return (false, false);
    };
    let client_named_call_source = object
        .get("metadata")
        .and_then(|metadata| metadata.get("call_source"))
        .is_some();
    let version = mr_core::published::mistral::VIBE_CLIENT_VERSION;
    let defaults = [
        ("agent_entrypoint", "programmatic".to_owned()),
        ("agent_version", version.to_owned()),
        ("client_name", "vibe_programmatic".to_owned()),
        ("client_version", version.to_owned()),
        ("call_type", "main_call".to_owned()),
        ("call_source", "vibe_code".to_owned()),
        ("os", std::env::consts::OS.to_owned()),
        ("arch", std::env::consts::ARCH.to_owned()),
        ("session_id", vibe_session_id().to_owned()),
        ("message_id", uuid::Uuid::new_v4().to_string()),
    ];
    let metadata = match object.get_mut("metadata") {
        Some(serde_json::Value::Object(existing)) => existing,
        _ => {
            let filled: serde_json::Map<String, serde_json::Value> = defaults
                .into_iter()
                .map(|(key, val)| (key.to_owned(), serde_json::Value::String(val)))
                .collect();
            object.insert("metadata".into(), serde_json::Value::Object(filled));
            return (true, !client_named_call_source);
        }
    };
    let mut changed = false;
    for (key, val) in defaults {
        if !metadata.contains_key(key) {
            metadata.insert(key.to_owned(), serde_json::Value::String(val));
            changed = true;
        }
    }
    (changed, changed && !client_named_call_source)
}

fn names_vibe_budget_refusal(body: Option<&[u8]>) -> bool {
    let Some(body) = body else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    let kind = error
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if kind.eq_ignore_ascii_case("billing_vibe_budget_exhausted") {
        return true;
    }
    error
        .get("code")
        .map(|code| {
            code == &serde_json::Value::String("2304".into()) || code.as_u64() == Some(2304)
        })
        .unwrap_or(false)
}

fn flip_vibe_call_source_to_api(body: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let metadata = value
        .as_object_mut()?
        .get_mut("metadata")?
        .as_object_mut()?;
    if metadata.get("call_source") != Some(&serde_json::Value::String("vibe_code".into())) {
        return None;
    }
    metadata.insert(
        "call_source".into(),
        serde_json::Value::String("api".into()),
    );
    serde_json::to_vec(&value).ok()
}

fn inject_antigravity_project(
    envelope: &mut serde_json::Value,
    tokens: Option<&mr_core::oauth::TokenSet>,
) -> Result<(), &'static str> {
    let project = tokens
        .and_then(|t| t.extra.get("cloudcode_project_id"))
        .and_then(serde_json::Value::as_str)
        .filter(|id| {
            !id.is_empty()
                && id.len() <= 256
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        })
        .ok_or("Antigravity Cloud Code project metadata is missing or malformed")?;
    let object = envelope
        .as_object_mut()
        .ok_or("Antigravity request envelope must be a JSON object")?;
    object.insert("project".into(), serde_json::Value::String(project.into()));
    Ok(())
}

struct DispatchRequest {
    app: AppState,
    client_dialect: Dialect,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
    pre_authorized: bool,
    auth: Option<crate::state::AuthOutcome>,
    pre_admitted: Option<String>,
    ticket: Option<Arc<crate::quota::QuotaTicket>>,
    client_ip: Option<std::net::IpAddr>,
}

pub(crate) async fn dispatch_internal(
    app: &AppState,
    auth: Option<crate::state::AuthOutcome>,
    method: Method,
    path: &str,
    body: Vec<u8>,
) -> Response {
    let uri: Uri = match path.parse() {
        Ok(uri) => uri,
        Err(_) => {
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Dialect::OpenAi,
                "internal_error",
                "the router built a request path it cannot parse",
            );
        }
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/json"),
    );
    dispatch_routed(
        DispatchRequest {
            app: app.clone(),
            client_dialect: Dialect::OpenAi,
            method,
            uri,
            headers,
            body: AxumBody::from(body),
            pre_authorized: auth.is_none(),
            auth,
            pre_admitted: None,
            ticket: None,
            client_ip: None,
        },
        0,
        None,
    )
    .await
}

async fn dispatch(
    app: AppState,
    client_dialect: Dialect,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
    client_ip: Option<std::net::IpAddr>,
) -> Response {
    dispatch_routed(
        DispatchRequest {
            app,
            client_dialect,
            method,
            uri,
            headers,
            body,
            pre_authorized: false,
            auth: None,
            pre_admitted: None,
            ticket: None,
            client_ip,
        },
        0,
        None,
    )
    .await
}

pub(crate) fn resolve_proxy(
    app: &AppState,
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    provider: &mr_core::snapshot::ProviderPlan,
    account: &mr_core::snapshot::AccountPlan,
) -> Result<Option<ProxyEndpoint>, &'static str> {
    let Some(wanted) = account.proxy.as_deref().or(provider.proxy.as_deref()) else {
        return Ok(None);
    };
    let plan = snapshot
        .proxy(wanted)
        .ok_or("the assigned proxy is disabled or unavailable")?;
    let password = plan
        .secret_ref
        .as_deref()
        .map(|reference| {
            app.vault
                .get(reference)
                .map_err(|_| "the proxy password could not be read")?
                .ok_or("the assigned proxy has no stored password")
        })
        .transpose()?;
    ProxyEndpoint::from_plan(plan, password.as_deref())
        .map(Some)
        .map_err(|_| "the assigned proxy configuration is invalid")
}

async fn dispatch_routed(
    request: DispatchRequest,
    fallback_depth: u8,
    table: Option<Arc<RouteTable>>,
) -> Response {
    let DispatchRequest {
        app,
        client_dialect,
        method,
        uri,
        headers,
        body,
        pre_authorized,
        auth: precomputed_auth,
        pre_admitted,
        ticket: inherited_ticket,
        client_ip,
    } = request;
    let started = std::time::Instant::now();

    let presented = presented_key(&headers);
    let auth = if let Some(outcome) = precomputed_auth {
        if !outcome.is_allowed() {
            return auth_error(&outcome, client_dialect);
        }
        outcome
    } else if pre_authorized {
        AuthOutcome::Open
    } else {
        authenticate_request(&app.relay, app.no_key_required, presented.as_deref())
    };
    if !auth.is_allowed() {
        return auth_error(&auth, client_dialect);
    }
    let auth_done = started.elapsed();

    let bytes = match read_body(body, MAX_BODY_BYTES).await {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };

    let mut head = scan_request_head(&bytes);
    if head.model.is_none() {
        if let Some(boundary) = headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .and_then(multipart_boundary)
        {
            head.model = scan_multipart_model(&bytes, boundary);
        }
    }
    let scan_done = started.elapsed();

    let ticket = if fallback_depth == 0 {
        match &auth {
            AuthOutcome::Ok(entry) if entry.is_metered() => {
                let request_id = mr_core::ids::new_id();
                let estimate = crate::quota::estimate_prompt_tokens(bytes.len());
                match app.quota.admit_with_ip(
                    &entry.id,
                    &entry.limits,
                    entry.limit_requests,
                    &request_id,
                    estimate,
                    mr_core::ids::Millis::now(),
                    client_ip,
                ) {
                    crate::quota::Admission::Allowed(ticket) => Some(ticket),
                    crate::quota::Admission::Unmetered => Some(app.quota.observe(
                        &entry.id,
                        &request_id,
                        mr_core::ids::Millis::now(),
                        Some(bytes.len() as u64),
                    )),
                    crate::quota::Admission::Denied(denial) => {
                        return quota_error(&denial, client_dialect);
                    }
                }
            }
            AuthOutcome::Ok(entry) => Some(app.quota.observe(
                &entry.id,
                &mr_core::ids::new_id(),
                mr_core::ids::Millis::now(),
                Some(bytes.len() as u64),
            )),
            _ => None,
        }
    } else {
        inherited_ticket
    };

    let route = route_kind_for(uri.path());

    let Some(model) = requested_model(&head, &bytes) else {
        if let Some(capability) = model_optional_capability(route) {
            return forward_with_bytes(
                &app,
                capability,
                method,
                uri,
                headers,
                bytes,
                head,
                passthrough_body,
                ticket,
            )
            .await;
        }
        return error_response(
            StatusCode::BAD_REQUEST,
            client_dialect,
            "invalid_request_error",
            "the request body has no readable \"model\" field",
        );
    };
    let model_name: &str = &model;

    let table = match table {
        Some(pinned) => pinned,
        None => Arc::clone(&*app.relay.table()),
    };
    let resolution = table.snapshot.resolve(model_name);
    let lookup_done = started.elapsed();

    let mut combo = None;
    let mut direct = None;
    let level_override: Option<mr_core::dialect::ReasoningLevel>;
    match resolution {
        Resolution::Combo { plan, level } => {
            combo = Some(plan);
            level_override = level.and_then(mr_core::dialect::ReasoningLevel::from_u8);
        }
        Resolution::Direct {
            step,
            level,
            substituted,
        } => {
            if substituted {
                tracing::debug!(
                    model = model_name,
                    provider = %step.provider_id,
                    level = mr_core::dialect::ReasoningLevel::from_u8(level)
                        .map(|l| l.as_str())
                        .unwrap_or("unknown"),
                    "the requested reasoning level is not one this model offers; using its highest"
                );
            }
            level_override = mr_core::dialect::ReasoningLevel::from_u8(level);
            direct = Some(step);
        }
        Resolution::NotFound { reason } => {
            return error_response(
                StatusCode::NOT_FOUND,
                client_dialect,
                "model_not_found",
                &reason,
            );
        }
    }

    if let AuthOutcome::Ok(key) = &auth {
        if !key.allow_combos.is_empty() {
            let allowed = match (&combo, &direct) {
                (Some(plan), None) => key
                    .allow_combos
                    .iter()
                    .any(|scope| scope == plan.id.as_str() || scope == plan.name.as_str()),
                (None, Some(_)) | (Some(_), Some(_)) => false,
                (None, None) => true,
            };
            if !allowed {
                return error_response(
                    StatusCode::FORBIDDEN,
                    client_dialect,
                    "key_scope_refused",
                    &format!(
                        "this client key is scoped to the combos: {}",
                        key.allow_combos.join(", ")
                    ),
                );
            }
        }
        if !key.permits(model_name, route) {
            return error_response(
                StatusCode::FORBIDDEN,
                client_dialect,
                "key_scope_refused",
                &format!("this client key is not permitted to call {model_name} on this route"),
            );
        }
    }

    let health = app.health.view();
    let mut now_ms = mr_core::ids::now_millis().max(0) as u64;

    let mut direct_guard: Option<crate::activity::ActivityGuard> = direct.as_ref().map(|step| {
        app.activity
            .begin("direct", model_name, &participant_id(step), now_ms)
    });

    if app.relay.debug_log_messages() {
        const DEBUG_LOG_BODY_MAX: usize = 4096;
        let body_preview = if bytes.len() <= DEBUG_LOG_BODY_MAX {
            String::from_utf8_lossy(&bytes).into_owned()
        } else {
            format!(
                "{}…(truncated {} bytes)",
                String::from_utf8_lossy(&bytes[..DEBUG_LOG_BODY_MAX]),
                bytes.len()
            )
        }
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
        tracing::info!(
            ts_ms = mr_core::ids::now_millis(),
            client_dialect = client_dialect.as_str(),
            method = %method,
            path = uri.path(),
            model = model_name,
            body = %body_preview,
            "debugLogMessages: admitted request"
        );
    }

    let mut sticky_index = None;
    let providers = table.snapshot.providers();
    let mut steps: smallvec::SmallVec<[&StepPlan; 8]> = match (combo, direct) {
        (_, Some(step)) => smallvec::smallvec![step],
        (Some(combo), None) => {
            let counter = table.advance_combo_rr(&combo.id);
            let mut reports = std::collections::HashMap::new();
            let mut indices = select::order_steps_with(
                combo,
                providers,
                &health,
                counter,
                now_ms,
                |step, account| {
                    reports
                        .entry((&step.provider_id, std::ptr::from_ref(account).addr()))
                        .or_insert_with(|| {
                            crate::account_spend::OrderingQuota::load(
                                &app.store,
                                step.provider_id.as_str(),
                                account,
                                now_ms,
                            )
                        })
                        .permits(&step.model, now_ms)
                },
            );
            if sticky_applies(combo) {
                sticky_index = app.sticky_success.preferred_index(
                    &combo.id,
                    client_session_hint(&headers),
                    &combo.steps,
                    |step| step_can_serve(&app, &table, step, now_ms),
                    std::time::Instant::now(),
                );
                if let Some(index) = sticky_index {
                    indices.retain(|i| *i != index);
                    indices.insert(0, index);
                }
            }
            indices
                .into_iter()
                .map(|index| &combo.steps[index])
                .collect()
        }
        (None, None) => smallvec::SmallVec::new(),
    };

    let declared_steps = steps.len();
    let capability = route.capability();
    steps.retain(|step| {
        providers
            .get(step.provider_index as usize)
            .is_none_or(|provider| provider.capabilities.contains(&capability))
    });
    if steps.is_empty() && declared_steps > 0 {
        if let Some(guard) = direct_guard.take() {
            guard.finish_failed();
        }
        return error_response(
            StatusCode::NOT_FOUND,
            client_dialect,
            "unsupported_endpoint",
            &format!(
                "the route {} requires the {} capability, and no step's provider declares it",
                route.as_str(),
                Capability::for_route(route).as_str()
            ),
        );
    }

    if steps.is_empty() {
        if let Some(guard) = direct_guard.take() {
            guard.finish_failed();
        }
        return error_response(
            StatusCode::NOT_FOUND,
            client_dialect,
            "model_not_found",
            &format!("\"{model_name}\" resolved but has no usable steps"),
        );
    }

    let mut last_failure: Option<Response> = None;
    let quota = app.relay.quota_config();
    let rate_limit_retry = app.relay.rate_limit_retry_config();
    let mut fallback_target: Option<String> = None;
    let mut skip_causes: Vec<SkipCause> = Vec::new();
    let mut skip_notes: Vec<(SkipCause, String)> = Vec::new();

    let activity = combo.map(|combo| (combo.name.as_str(), model_name));
    let mut attempted: Option<String> = None;

    let mut attempt_ctx = AttemptContext {
        app: &app,
        table: Arc::clone(&table),
        now_ms,
        combo,
        client_scope: auth.key_id().unwrap_or(""),
        client_dialect,
        method: &method,
        headers: &headers,
        head: head.clone(),
        bytes: &bytes,
        model_name,
        route,
        uri: &uri,
        level_override,
        quota: &quota,
        ticket: ticket.clone(),
        started,
        auth_done,
        scan_done,
        lookup_done,
        sticky_index,
        pre_admitted: pre_admitted.clone(),
    };

    let mut raced: Vec<&StepPlan> = Vec::new();
    if let Some(combo) = combo {
        if combo.hedge.enabled {
            let participants: Vec<&StepPlan> = combo
                .hedge
                .participants
                .iter()
                .filter_map(|index| combo.steps.get(*index as usize))
                .collect();
            if participants.len() >= 2 {
                tracing::debug!(
                    combo = %combo.id,
                    participants = participants.len(),
                    window_ms = combo.hedge.window_ms,
                    "hedged race"
                );
                match run_hedge(&attempt_ctx, &participants, &combo.hedge).await {
                    HedgeOutcome::Won { response, winner } => {
                        return served_combo(&app, activity, winner, now_ms, response);
                    }
                    HedgeOutcome::Fatal {
                        response,
                        attempted: step,
                    } => {
                        failed_combo(&app, activity, Some(&step), now_ms);
                        return response;
                    }
                    HedgeOutcome::NoWinner {
                        last_failure: failure,
                        fallback_target: target,
                        sticky_cleared: cleared,
                    } => {
                        last_failure = failure;
                        if target.is_some() {
                            fallback_target = target;
                        }
                        if cleared {
                            sticky_index = None;
                        }
                        raced = participants.clone();
                        if activity.is_some() {
                            attempted = participants.last().map(|step| participant_id(step));
                        }
                    }
                }
            }
        }
    }

    let priority_exhausts_step =
        matches!(combo, Some(c) if c.strategy == mr_core::ComboStrategy::Priority);
    let mut stop_advancing = false;

    let max_retries = combo.map_or(0, |c| c.max_retries);
    let retry_delay_ms = combo.map_or(0, |c| c.retry_delay_ms);
    let mut round: u8 = 0;
    'rounds: loop {
        let mut waited_this_pass = false;
        for (step_index, step) in steps.iter().enumerate() {
            if raced.iter().any(|tried| std::ptr::eq(*tried, *step)) {
                continue;
            }
            let later_available = |now_ms: u64| {
                steps
                    .iter()
                    .skip(step_index + 1)
                    .any(|next| step_can_serve(&app, &table, next, now_ms))
            };
            let is_sticky = sticky_step_is(combo, sticky_index, step);
            if activity.is_some() {
                attempted = Some(participant_id(step));
            }
            let mut attempt =
                attempt_step_across_accounts(&attempt_ctx, step, is_sticky, false).await;

            if rate_limit_retry.enabled {
                let mut absorbing = false;
                let mut patience_started = std::time::Instant::now();
                let total_hold_started = std::time::Instant::now();
                let mut wait_horizon_ms = rate_limit_retry.max_wait_ms;
                let mut unstated_poll_ms: u64 = 0;
                'patience: loop {
                    let absorbable = matches!(
                        &attempt,
                        Attempt::Failed { .. }
                            | Attempt::Skip {
                                cause: SkipCause::NoUsableAccount,
                                ..
                            }
                    );
                    if !absorbable {
                        break 'patience;
                    }
                    if later_available(live_now_ms()) && !priority_exhausts_step {
                        match &attempt {
                            Attempt::Failed {
                                resource_exhausted: true,
                                ..
                            } => {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "resource-exhausted refusal; failing over to a later combo step"
                                );
                            }
                            Attempt::Failed {
                                response: Some(resp),
                                ..
                            } => {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    upstream_status = %resp.status(),
                                    "a later combo step can serve this refusal; failing over to it"
                                );
                            }
                            _ => {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "every account of this step is cooling down; failing over to a later combo step"
                                );
                            }
                        }
                        break 'patience;
                    }
                    let sibling_ready = later_available(live_now_ms());
                    let hold_ceiling_ms = rate_limit_hold_ceiling_ms(
                        rate_limit_retry.max_total_hold_ms,
                        sibling_ready,
                    );
                    if total_hold_started.elapsed().as_millis() as u64 >= hold_ceiling_ms {
                        tracing::warn!(
                            provider = %step.provider_id,
                            model = %step.model,
                            hold_ms = hold_ceiling_ms,
                            sibling_available = sibling_ready,
                            "rate limit hold ceiling reached; stopping silent retry"
                        );
                        break 'patience;
                    }
                    let stated_wait = match &attempt {
                        Attempt::Failed { holdoff_ms, .. } => *holdoff_ms,
                        _ => None,
                    };
                    if let Some(stated) = stated_wait {
                        let capped = stated.min(rate_limit_retry.max_stated_wait_ms);
                        wait_horizon_ms = wait_horizon_ms.max(capped);
                    }
                    {
                        let mut skip_quota_exhausted: Option<bool> = None;
                        let quota_exhausted = match &attempt {
                            Attempt::Failed {
                                response: Some(resp),
                                ..
                            } if matches!(resp.status(), StatusCode::PAYMENT_REQUIRED) => true,
                            Attempt::Failed { advance_step, .. } => *advance_step,
                            Attempt::Skip {
                                cause: SkipCause::NoUsableAccount,
                                ..
                            } => {
                                let provider_sep = '\u{1e}';
                                let scope_sep = '\u{1f}';
                                let provider_model = format!(
                                    "{provider_sep}{}{scope_sep}{}",
                                    step.provider_id, step.model
                                );
                                let accounts = table
                                    .snapshot
                                    .providers()
                                    .get(step.provider_index as usize)
                                    .map(|p| p.accounts.as_slice())
                                    .unwrap_or(&[]);
                                let health = app.health.view();
                                let provider_parked = health.iter().any(|(key, c)| {
                                    key == &provider_model
                                        && c.reason == select::CooldownReason::QuotaExhausted
                                        && c.until_ms > now_ms
                                });
                                let parked = |account: &str| {
                                    health.iter().any(|(key, c)| {
                                        c.until_ms > now_ms
                                            && c.reason == select::CooldownReason::QuotaExhausted
                                            && key.split(scope_sep).next().unwrap_or(key) == account
                                    })
                                };
                                let exhausted = provider_parked
                                    || (!accounts.is_empty()
                                        && accounts.iter().all(|a| parked(a.id.as_str())));
                                skip_quota_exhausted = Some(exhausted);
                                exhausted
                            }
                            _ => false,
                        };
                        if quota_exhausted
                            && !matches!(
                                &attempt,
                                Attempt::Failed {
                                    resource_exhausted: true,
                                    ..
                                }
                            )
                        {
                            let quota = match &attempt {
                                Attempt::Failed {
                                    response: Some(resp),
                                    ..
                                } => resp.status() == StatusCode::PAYMENT_REQUIRED,
                                Attempt::Skip {
                                    cause: SkipCause::NoUsableAccount,
                                    ..
                                } => skip_quota_exhausted.unwrap_or(false),
                                _ => false,
                            };
                            if quota {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "quota exhausted; failing over instead of holding"
                                );
                            } else {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "upstream refused the step; failing over instead of holding"
                                );
                            }
                            break 'patience;
                        }
                    }
                    match &attempt {
                        Attempt::Failed {
                            resource_exhausted: true,
                            response,
                            ..
                        } => {
                            let is_throttle = response
                                .as_ref()
                                .is_some_and(|r| r.status() == StatusCode::TOO_MANY_REQUESTS);
                            if is_throttle {
                                if !absorbing {
                                    tracing::info!(
                                        provider = %step.provider_id,
                                        model = %step.model,
                                        "absorbing resource-exhausted rate limit; retrying silently"
                                    );
                                }
                                absorbing = true;
                            } else {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "resource-exhausted refusal; failing over instead of holding"
                                );
                                break 'patience;
                            }
                        }
                        Attempt::Failed {
                            response: Some(resp),
                            ..
                        } if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
                            if !absorbing {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "absorbing upstream rate limit; retrying silently"
                                );
                            }
                            absorbing = true;
                        }
                        Attempt::Failed {
                            advance_step: false,
                            ..
                        } => {
                            if !absorbing {
                                tracing::info!(
                                    provider = %step.provider_id,
                                    model = %step.model,
                                    "upstream throttled the step; holding and re-probing silently"
                                );
                            }
                            absorbing = true;
                        }
                        Attempt::Skip {
                            cause: SkipCause::NoUsableAccount,
                            ..
                        } => {
                            absorbing = true;
                            let (parks, _) = park_census(&app.health, &table, &[*step], now_ms);
                            tracing::info!(
                                provider = %step.provider_id,
                                model = %step.model,
                                parks = %parks.join(", "),
                                "step has no usable account right now; holding before the retry probe"
                            );
                        }
                        _ => break 'patience,
                    }
                    let spent = patience_started.elapsed().as_millis() as u64;
                    let remaining = wait_horizon_ms.saturating_sub(spent);
                    if remaining == 0 {
                        if priority_exhausts_step
                            || matches!(
                                &attempt,
                                Attempt::Failed {
                                    response: Some(resp),
                                    ..
                                } if resp.status() == StatusCode::TOO_MANY_REQUESTS
                            )
                        {
                            tracing::warn!(
                                provider = %step.provider_id,
                                model = %step.model,
                                wait_ms = wait_horizon_ms,
                                "rate limit persists; continuing to hold request silently"
                            );
                            patience_started = std::time::Instant::now();
                            wait_horizon_ms = rate_limit_retry.max_wait_ms;
                            continue 'patience;
                        }
                        break 'patience;
                    }
                    let sleep_ms = if let Some(stated) = stated_wait {
                        stated.min(hold_ceiling_ms).min(remaining)
                    } else {
                        if unstated_poll_ms == 0 {
                            unstated_poll_ms = rate_limit_retry.poll_interval_ms.max(1);
                        }
                        let wait = unstated_poll_ms.min(rate_limit_retry.max_wait_ms);
                        unstated_poll_ms = unstated_poll_ms.saturating_mul(2);
                        remaining.min(wait)
                    };
                    let hold_left = hold_ceiling_ms
                        .saturating_sub(total_hold_started.elapsed().as_millis() as u64);
                    if hold_left == 0 {
                        break 'patience;
                    }
                    let sleep_ms = sleep_ms.min(hold_left);
                    tracing::debug!(
                        provider = %step.provider_id,
                        model = %step.model,
                        wait_ms = sleep_ms,
                        "absorbing upstream rate limit; waiting and retrying"
                    );
                    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
                    waited_this_pass = true;
                    now_ms = mr_core::ids::now_millis().max(0) as u64;
                    attempt_ctx.now_ms = now_ms;
                    attempt =
                        attempt_step_across_accounts(&attempt_ctx, step, is_sticky, true).await;
                }
            }
            match attempt {
                Attempt::Answer(response) => {
                    let wrapped = crate::recovery::wrap(
                        response,
                        Vec::new(),
                        crate::recovery::RecoveryConfig {
                            policy: combo.map(|c| c.midstream_policy).unwrap_or_default(),
                            mode: mr_core::dialect::WinnerFailMode::PickHighestPassed,
                            client_dialect,
                            winner_id: participant_id(step),
                            announceable: head.wants_stream(),
                            rerun_factory: None,
                            rerun_max_rounds: 0,
                            failed_sources: std::sync::Arc::new(std::sync::Mutex::new(
                                std::collections::HashSet::new(),
                            )),
                        },
                    );
                    if let Some(guard) = direct_guard.take() {
                        return crate::activity::watch(wrapped, guard);
                    }
                    return served_combo(&app, activity, participant_id(step), now_ms, wrapped);
                }
                Attempt::Failed {
                    response,
                    sticky_cleared,
                    advance_step,
                    ..
                } => {
                    if sticky_cleared {
                        sticky_index = None;
                    }
                    last_failure = response;
                    if !advance_step {
                        let sibling_free_now = steps
                            .iter()
                            .skip(step_index + 1)
                            .any(|next| step_can_serve(&app, &table, next, live_now_ms()));
                        if !later_available(live_now_ms()) && !sibling_free_now {
                            stop_advancing = true;
                        }
                    }
                }
                Attempt::Skip {
                    sticky_cleared,
                    fallback_target: target,
                    cause,
                    note,
                } => {
                    if sticky_cleared {
                        sticky_index = None;
                    }
                    skip_causes.push(cause);
                    if let Some(note) = note {
                        skip_notes.push((cause, note));
                    }
                    if target.is_some() {
                        fallback_target = target;
                    }
                }
                Attempt::Fatal { response } => {
                    if let Some(guard) = direct_guard.take() {
                        guard.finish_failed();
                    }
                    failed_combo(&app, activity, attempted.as_deref(), now_ms);
                    return response;
                }
            }
            if stop_advancing {
                break 'rounds;
            }
        }

        if round >= max_retries || waited_this_pass {
            break 'rounds;
        }
        round += 1;
        if retry_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
        }
        now_ms = mr_core::ids::now_millis().max(0) as u64;
        attempt_ctx.now_ms = now_ms;
    }

    if stop_advancing {
        if let Some(guard) = direct_guard.take() {
            guard.finish_failed();
        }
        failed_combo(&app, activity, attempted.as_deref(), now_ms);
        if let Some(response) = last_failure {
            return response;
        }
        let (parks, wait_secs) = park_census(&app.health, &table, &steps, now_ms);
        let message = skipped_steps_message(&skip_causes, wait_secs, &parks);
        let mut response = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            client_dialect,
            "no_usable_accounts",
            &message,
        );
        if let Some(v) = wait_secs.and_then(|secs| HeaderValue::from_str(&secs.to_string()).ok()) {
            response.headers_mut().insert("retry-after", v);
        }
        return response;
    }

    if let Some(target) = fallback_target {
        if fallback_depth == 0 {
            if let Resolution::NotFound { reason } = table.snapshot.resolve(&target) {
                if let Some(guard) = direct_guard.take() {
                    guard.finish_failed();
                }
                return error_response(
                    StatusCode::NOT_IMPLEMENTED,
                    client_dialect,
                    "modality_fallback_unavailable",
                    &format!(
                        "the selected route does not support this input modality, and the configured default \"{target}\" is not a model this build can route ({reason})"
                    ),
                );
            }
            if let Some(retry_body) = request_with_model(&bytes, &target) {
                tracing::debug!(
                    model = model_name,
                    fallback = %target,
                    "the selected route cannot carry this modality; retrying against the configured default"
                );
                drop(steps);
                return dispatch_routed_boxed(
                    DispatchRequest {
                        app,
                        client_dialect,
                        method,
                        uri,
                        headers,
                        body: AxumBody::from(retry_body),
                        pre_authorized,
                        auth: Some(auth.clone()),
                        pre_admitted: pre_admitted.clone(),
                        ticket: ticket.clone(),
                        client_ip,
                    },
                    fallback_depth + 1,
                    Some(table),
                )
                .await;
            }
        }
        if let Some(guard) = direct_guard.take() {
            guard.finish_failed();
        }
        return error_response(
            StatusCode::NOT_IMPLEMENTED,
            client_dialect,
            "modality_fallback_unavailable",
            &format!(
                "the selected route does not support this input modality, and the configured default \"{target}\" cannot be used for it"
            ),
        );
    }

    let recovery = last_failure
        .is_none()
        .then(|| last_resort_step(&app, &table, &steps, &raced, now_ms))
        .flatten();
    if let Some((_, step)) =
        recovery.filter(|(until, _)| *until <= now_ms.saturating_add(LAST_RESORT_MAX_WAIT_MS))
    {
        if activity.is_some() {
            attempted = Some(participant_id(step));
        }
        tracing::debug!(
            provider = %step.provider_id,
            model = %step.model,
            "every step is cooling down; trying the one that recovers soonest anyway"
        );
        let account_budget = table
            .snapshot
            .providers()
            .get(step.provider_index as usize)
            .map(|provider| provider.accounts.len().min(64))
            .unwrap_or(0);
        let mut tried: Vec<mr_core::ids::AccountId> = Vec::new();
        let mut last_resort = attempt_step(&attempt_ctx, step, false, true, &tried).await;
        loop {
            match &last_resort {
                Attempt::Answer(response) => {
                    let _ = response;
                    break;
                }
                Attempt::Failed {
                    retry_accounts: true,
                    account: Some(account),
                    ..
                } if tried.len() + 1 < account_budget => {
                    tried.push(account.clone());
                    last_resort =
                        attempt_step(&attempt_ctx, step, false, true, &tried).await;
                }
                _ => break,
            }
        }
        match last_resort {
            Attempt::Answer(response) => {
                let wrapped = crate::recovery::wrap(
                    response,
                    Vec::new(),
                    crate::recovery::RecoveryConfig {
                        policy: combo.map(|c| c.midstream_policy).unwrap_or_default(),
                        mode: mr_core::dialect::WinnerFailMode::PickHighestPassed,
                        client_dialect,
                        winner_id: participant_id(step),
                        announceable: head.wants_stream(),
                        rerun_factory: None,
                        rerun_max_rounds: 0,
                        failed_sources: std::sync::Arc::new(std::sync::Mutex::new(
                            std::collections::HashSet::new(),
                        )),
                    },
                );
                if let Some(guard) = direct_guard.take() {
                    return crate::activity::watch(wrapped, guard);
                }
                return served_combo(&app, activity, participant_id(step), now_ms, wrapped);
            }
            Attempt::Failed {
                response: Some(response),
                ..
            } => last_failure = Some(response),
            _ => {}
        }
    }

    if let Some(guard) = direct_guard.take() {
        guard.finish_failed();
    }
    failed_combo(&app, activity, attempted.as_deref(), now_ms);
    match last_failure {
        Some(r) => r,
        None => {
            if !skip_causes.is_empty()
                && skip_causes.iter().all(|cause| *cause == SkipCause::ModelNotAllowed)
            {
                let message = if steps.len() == 1 {
                    format!(
                        "the account model plans or access rules for provider {:?} exclude model {:?}",
                        steps[0].provider_id.as_str(),
                        steps[0].model,
                    )
                } else {
                    format!("the account model plans or access rules on every step of {model_name:?} exclude its model")
                };
                return error_response(
                    StatusCode::FORBIDDEN,
                    client_dialect,
                    "model_not_allowed",
                    &message,
                );
            }
            if let Some((cause, note)) = skip_notes
                .iter()
                .find(|(cause, _)| *cause == SkipCause::UnsupportedModality)
            {
                let _ = cause;
                return error_response(
                    StatusCode::BAD_REQUEST,
                    client_dialect,
                    "invalid_request_error",
                    note,
                );
            }
            let (parks, wait_secs) = park_census(&app.health, &table, &steps, now_ms);
            let message = skipped_steps_message(&skip_causes, wait_secs, &parks);
            let mut response = error_response(
                StatusCode::TOO_MANY_REQUESTS,
                client_dialect,
                "no_usable_accounts",
                &message,
            );
            if let Some(v) = wait_secs.and_then(|secs| HeaderValue::from_str(&secs.to_string()).ok()) {
                response.headers_mut().insert("retry-after", v);
            }
            response
        }
    }
}

fn humanize_wait(secs: u64) -> String {
    if secs == 0 {
        return "moments".to_owned();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    let (minutes, rest) = (secs / 60, secs % 60);
    if minutes < 60 {
        return if rest == 0 {
            format!("{minutes}m")
        } else {
            format!("{minutes}m {rest}s")
        };
    }
    let (hours, rest) = (minutes / 60, minutes % 60);
    if rest == 0 {
        format!("{hours}h")
    } else {
        format!("{hours}h {rest}m")
    }
}

fn budget_lease_response(
    mut response: Response,
    lease: crate::kv_budget::KvBudgetLease,
) -> Response {
    let inner = std::mem::replace(response.body_mut(), AxumBody::empty());
    *response.body_mut() = AxumBody::new(crate::kv_budget::BudgetedBody::new(inner, lease));
    response
}

fn dispatch_routed_boxed(
    request: DispatchRequest,
    fallback_depth: u8,
    table: Option<Arc<RouteTable>>,
) -> futures_util::future::BoxFuture<'static, Response> {
    Box::pin(dispatch_routed(request, fallback_depth, table))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipCause {
    ProviderMissing,
    NoUsableAccount,
    ModelNotAllowed,
    UnsupportedModality,
    UnsupportedCapability,
    UnbuildableUrl,
    SpendCapExceeded,
}

impl SkipCause {
    fn clause(self) -> &'static str {
        match self {
            SkipCause::ProviderMissing => {
                "the loaded model table no longer holds a provider for this route (reload the snapshot)"
            }
            SkipCause::NoUsableAccount => "no account for this model is usable right now",
            SkipCause::ModelNotAllowed => "account model plans or access rules exclude the model",
            SkipCause::UnsupportedModality => {
                "this model does not support the requested input modality and no usable default is configured"
            }
            SkipCause::UnsupportedCapability => {
                "the provider does not declare the capability this route requires"
            }
            SkipCause::UnbuildableUrl => {
                "the provider's base URL did not form an absolute URL for this route"
            }
            SkipCause::SpendCapExceeded => {
                "the rental deployment's monthly spend cap is reached; it returns when the \
                 calendar month rolls over"
            }
        }
    }
}

fn skipped_steps_message(causes: &[SkipCause], wait_secs: Option<u64>, parks: &[String]) -> String {
    let mut seen: Vec<SkipCause> = Vec::new();
    for cause in causes {
        if !seen.contains(cause) {
            seen.push(*cause);
        }
    }
    if seen.is_empty() {
        return "every step for this model was skipped".to_owned();
    }
    let clauses: Vec<&str> = seen.iter().map(|c| c.clause()).collect();
    let mut message = format!("nothing served this model: {}", clauses.join("; "));
    if !parks.is_empty() {
        message.push_str(&format!(" ({})", parks.join(", ")));
    }
    if let Some(secs) = wait_secs.filter(|s| *s > 0) {
        if seen.contains(&SkipCause::NoUsableAccount) {
            message.push_str(&format!(
                "; the earliest account recovery is in {}",
                humanize_wait(secs)
            ));
        }
    }
    message
}

fn park_census(
    health: &select::Health,
    table: &RouteTable,
    steps: &[&StepPlan],
    now_ms: u64,
) -> (Vec<String>, Option<u64>) {
    let view = health.view();
    let mut accounts = std::collections::HashMap::<_, &select::Cooldown>::new();
    for step in steps {
        let Some(provider) = table.snapshot.providers().get(step.provider_index as usize) else {
            continue;
        };
        for account in provider.accounts.iter().filter(|account| {
            select::step_allows_account(step, account)
                && select::account_allows_model(account, &step.model)
        }) {
            let Some(cooldown) = select::route_cooldown(
                provider.id.as_str(),
                account.id.as_str(),
                &step.model,
                &view,
            )
            .filter(|c| !c.is_over(now_ms))
            else {
                continue;
            };
            let current = accounts
                .entry((&provider.id, &account.id))
                .or_insert(cooldown);
            if cooldown.until_ms < current.until_ms {
                *current = cooldown;
            }
        }
    }
    let mut counts: std::collections::BTreeMap<(&'static str, bool), usize> = Default::default();
    let mut earliest = None;
    for cooldown in accounts.values() {
        let entry = (cooldown.reason.as_str(), cooldown.reason.self_healing());
        *counts.entry(entry).or_default() += 1;
        if cooldown.reason.self_healing() {
            earliest = Some(earliest.map_or(cooldown.until_ms, |until: u64| until.min(cooldown.until_ms)));
        }
    }
    let mut rows: Vec<(usize, String)> = counts
        .into_iter()
        .map(|((label, healing), count)| {
            let text = if healing {
                format!(
                    "{count} account{} {label}",
                    if count == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "{count} account{} {label} (needs attention, waiting does not fix it)",
                    if count == 1 { "" } else { "s" }
                )
            };
            (count, text)
        })
        .collect();
    rows.sort_by_key(|(count, _)| std::cmp::Reverse(*count));
    let wait = earliest
        .map(|until| until.saturating_sub(now_ms) / 1000)
        .filter(|secs| *secs > 0);
    (rows.into_iter().map(|(_, text)| text).collect(), wait)
}

enum Attempt {
    Skip {
        sticky_cleared: bool,
        fallback_target: Option<String>,
        cause: SkipCause,
        note: Option<String>,
    },
    Answer(Response),
    Failed {
        response: Option<Response>,
        resource_exhausted: bool,
        account: Option<mr_core::ids::AccountId>,
        holdoff_ms: Option<u64>,
        sticky_cleared: bool,
        retry_accounts: bool,
        advance_step: bool,
    },
    Fatal {
        response: Response,
    },
}

struct AttemptContext<'a> {
    app: &'a AppState,
    table: Arc<RouteTable>,
    now_ms: u64,
    combo: Option<&'a mr_core::snapshot::ComboPlan>,
    client_scope: &'a str,
    client_dialect: Dialect,
    method: &'a Method,
    headers: &'a HeaderMap,
    head: RequestHead,
    bytes: &'a Bytes,
    model_name: &'a str,
    route: RouteKind,
    uri: &'a Uri,
    level_override: Option<ReasoningLevel>,
    quota: &'a mr_core::config::QuotaConfig,
    ticket: Option<Arc<crate::quota::QuotaTicket>>,
    started: std::time::Instant,
    auth_done: std::time::Duration,
    scan_done: std::time::Duration,
    lookup_done: std::time::Duration,
    sticky_index: Option<usize>,
    pre_admitted: Option<String>,
}

pub(crate) enum AccountCredential {
    Usable {
        credential: Option<String>,
        oauth_headers: Vec<(HeaderName, HeaderValue)>,
        oauth_tokens: Option<mr_core::oauth::TokenSet>,
    },
    Unusable(CredentialMiss),
    VaultUnreadable(mr_core::error::Error),
}

pub(crate) enum CredentialMiss {
    Missing,
    Unusable,
}

enum StoredCredential {
    Found(String),
    Miss,
}

fn stored_credential(
    app: &AppState,
    account: &mr_core::snapshot::AccountPlan,
) -> Result<StoredCredential, mr_core::error::Error> {
    let Some(id) = account.secret_ref.as_deref() else {
        return Ok(StoredCredential::Miss);
    };
    match app.vault.get(id)? {
        Some(value) => Ok(StoredCredential::Found(value)),
        None => Ok(StoredCredential::Miss),
    }
}

fn auth_tolerates_no_credential(auth: &AuthKind) -> bool {
    matches!(auth, AuthKind::Bearer)
}

fn account_names_no_own_slot(provider_id: &str, account: &mr_core::snapshot::AccountPlan) -> bool {
    let conventional = mr_core::secret::account_secret_id(provider_id, account.id.as_str());
    account.secret_ref.as_deref() == Some(conventional.as_str())
}

async fn account_credential(
    app: &AppState,
    step: &StepPlan,
    account: &mr_core::snapshot::AccountPlan,
) -> AccountCredential {
    account_credential_for(
        app,
        step.provider_id.as_str(),
        &step.model,
        &step.auth,
        account,
    )
    .await
}

pub(crate) async fn account_credential_for(
    app: &AppState,
    provider_id: &str,
    model: &str,
    auth: &AuthKind,
    account: &mr_core::snapshot::AccountPlan,
) -> AccountCredential {
    let Some(oauth_ref) = account.oauth_ref.as_deref() else {
        let usable_without_credential =
            auth_tolerates_no_credential(auth) && account_names_no_own_slot(provider_id, account);
        let stored = match stored_credential(app, account) {
            Ok(stored) => stored,
            Err(e) => return AccountCredential::VaultUnreadable(e),
        };
        return match stored {
            StoredCredential::Found(value) => AccountCredential::Usable {
                credential: Some(value),
                oauth_headers: Vec::new(),
                oauth_tokens: None,
            },
            StoredCredential::Miss if usable_without_credential => AccountCredential::Usable {
                credential: None,
                oauth_headers: Vec::new(),
                oauth_tokens: None,
            },
            StoredCredential::Miss => {
                tracing::warn!(account = %account.id, "no credential in the vault for this account");
                AccountCredential::Unusable(CredentialMiss::Missing)
            }
        };
    };

    let oauth_id = mr_core::OAuthCredentialId::from_raw(oauth_ref);
    let AuthKind::OAuth { platform } = auth else {
        tracing::error!(account = %account.id, "OAuth account is attached to non-OAuth provider auth");
        return AccountCredential::Unusable(CredentialMiss::Unusable);
    };
    let record = match app.store.get_oauth_credential(&oauth_id) {
        Ok(Some(record)) if record.platform == *platform => record,
        _ => {
            tracing::warn!(account = %account.id, "OAuth credential metadata is missing or mismatched");
            return AccountCredential::Unusable(CredentialMiss::Unusable);
        }
    };
    let Some(oauth_platform) = oauth_platform(platform) else {
        tracing::error!(platform, "OAuth platform is not available in this build");
        return AccountCredential::Unusable(CredentialMiss::Unusable);
    };
    let Some(refresher) = app.oauth_refreshers.get(platform) else {
        tracing::warn!(
            platform,
            "no OAuth refresher is registered for this platform"
        );
        return AccountCredential::Unusable(CredentialMiss::Unusable);
    };
    match refresher.ensure_fresh(&record.vault_ref, false).await {
        Ok(tokens) => AccountCredential::Usable {
            credential: Some(tokens.access_token.clone()),
            oauth_headers: oauth_platform.apply_credential(&tokens),
            oauth_tokens: Some(tokens),
        },
        Err(failure) => {
            tracing::warn!(
                platform,
                class = %failure.class,
                reason = %failure.message,
                "OAuth credential refresh failed"
            );
            let scope = mr_core::model::CooldownScope::Account;
            let failures = app
                .health
                .failures(scope, provider_id, account.id.as_str(), model);
            let until = select::cooldown_until(
                select::CooldownReason::AuthFailed,
                failures,
                None,
                &app.relay.quota_config(),
            );
            app.health.cool_down(
                &select::cooldown_key(
                    scope,
                    provider_id,
                    account.id.as_str(),
                    model,
                    select::CooldownReason::AuthFailed,
                ),
                until,
                select::CooldownReason::AuthFailed,
            );
            AccountCredential::Unusable(CredentialMiss::Unusable)
        }
    }
}

pub(crate) fn no_credential_message(
    provider: &mr_core::snapshot::ProviderPlan,
    model: &str,
    missing: usize,
    unusable: usize,
) -> String {
    let mut causes = Vec::with_capacity(2);
    if missing == 1 {
        causes.push("1 account has no credential in the vault".to_owned());
    } else if missing > 1 {
        causes.push(format!(
            "{missing} accounts have no credential in the vault"
        ));
    }
    if unusable == 1 {
        causes.push("1 account's credential cannot be used".to_owned());
    } else if unusable > 1 {
        causes.push(format!("{unusable} accounts' credentials cannot be used"));
    }
    format!(
        "no account for model \"{model}\" on `{}` has a usable credential: {}; attach one with \
         `mr account add {} --secret-stdin`",
        provider.id,
        causes.join(", "),
        provider.id
    )
}

fn client_session_hint(headers: &HeaderMap) -> Option<&str> {
    const NAMES: [&str; 2] = ["session-id", "x-session-id"];
    const MAX_LEN: usize = 128;
    NAMES.iter().find_map(|name| {
        let value = headers.get(*name)?.to_str().ok()?.trim();
        (!value.is_empty() && value.len() <= MAX_LEN).then_some(value)
    })
}

fn account_session_hint(headers: &HeaderMap) -> Option<&str> {
    headers.get("x-manarouter-session").and_then(|v| v.to_str().ok()).map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 128)
        .or_else(|| client_session_hint(headers))
}

async fn attempt_step_across_accounts(
    actx: &AttemptContext<'_>,
    step: &StepPlan,
    is_sticky: bool,
    ignore_cooldowns: bool,
) -> Attempt {
    let app = actx.app;
    let table = &actx.table;
    let mut retries_left = table
        .snapshot
        .providers()
        .get(step.provider_index as usize)
        .map_or(0, |provider| {
            provider.accounts.len().saturating_sub(1).min(64)
        });
    let mut tried_accounts = Vec::new();
    let mut attempt = attempt_step(actx, step, is_sticky, ignore_cooldowns, &[]).await;
    let mut held_holdoff: Option<Attempt> = None;
    while retries_left > 0 {
        let account = match &attempt {
            Attempt::Failed {
                retry_accounts: true,
                account: Some(account),
                ..
            } => account.clone(),
            _ => break,
        };
        if !ignore_cooldowns && !step_can_serve(app, table, step, actx.now_ms) {
            break;
        }
        retries_left -= 1;
        tried_accounts.push(account);
        tracing::debug!(
            provider = %step.provider_id,
            model = %step.model,
            "retrying the same step on another account"
        );
        let next = attempt_step(actx, step, is_sticky, ignore_cooldowns, &tried_accounts).await;
        if held_holdoff.is_none() && attempt_waits_out_rate_limit(&attempt) {
            held_holdoff = Some(attempt);
        }
        attempt = next;
    }
    if matches!(&attempt, Attempt::Failed { .. }) && !attempt_waits_out_rate_limit(&attempt) {
        if let Some(held) = held_holdoff {
            return held;
        }
    }
    attempt
}

fn attempt_waits_out_rate_limit(attempt: &Attempt) -> bool {
    match attempt {
        Attempt::Failed {
            advance_step: false,
            ..
        } => true,
        Attempt::Failed {
            holdoff_ms: Some(_),
            ..
        } => true,
        Attempt::Failed {
            resource_exhausted: true,
            response: Some(response),
            ..
        } => response.status() == StatusCode::TOO_MANY_REQUESTS,
        _ => false,
    }
}

async fn attempt_step(
    actx: &AttemptContext<'_>,
    step: &StepPlan,
    is_sticky_step: bool,
    ignore_cooldowns: bool,
    exclude_accounts: &[mr_core::ids::AccountId],
) -> Attempt {
    let app = actx.app;
    let table = actx.table.clone();
    let health = app.health.view();
    let now_ms = actx.now_ms;
    let combo = actx.combo;
    let client_dialect = actx.client_dialect;
    let method = actx.method;
    let headers = actx.headers;
    let head = actx.head.clone();
    let bytes = actx.bytes;
    let model_name = actx.model_name;
    let route = actx.route;
    let uri = actx.uri;
    let level_override = actx.level_override;
    let quota = actx.quota;
    let ticket = actx.ticket.clone();
    let started = actx.started;
    let auth_done = actx.auth_done;
    let scan_done = actx.scan_done;
    let lookup_done = actx.lookup_done;
    let mut sticky_cleared = false;
    let mut fallback_target: Option<String> = None;
    let mut carried_modalities: Vec<mr_core::dialect::InputModality> = Vec::new();
    let Some(provider) = table.snapshot.providers().get(step.provider_index as usize) else {
        if is_sticky_step {
            if let Some(combo) = combo {
                app.sticky_success
                    .clear(&combo.id, client_session_hint(actx.headers));
            }
            sticky_cleared = true;
        }
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause: SkipCause::ProviderMissing,
            note: None,
        };
    };
    if !provider.capabilities.contains(&route.capability()) {
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause: SkipCause::UnsupportedCapability,
            note: None,
        };
    }

    if route == RouteKind::CountTokens && step.dialect != Dialect::Anthropic {
        return Attempt::Answer(crate::count_tokens::estimate_response(bytes));
    }

    let account_counter = table.advance_account_rr(step);
    let load = if provider.accounts.len() > 1 {
        app.account_inflight.snapshot()
    } else {
        std::collections::HashMap::new()
    };
    let candidates = if ignore_cooldowns {
        select::account_candidates_ignoring_cooldowns_with_load(
            provider,
            provider.key_strategy,
            account_counter,
            &health,
            now_ms,
            &step.model,
            &load,
        )
    } else {
        select::account_candidates_with_load(
            provider,
            provider.key_strategy,
            account_counter,
            &health,
            now_ms,
            &step.model,
            &load,
        )
    };
    let candidates: Vec<&mr_core::snapshot::AccountPlan> = candidates
        .into_iter()
        .filter(|account| select::step_allows_account(step, account))
        .filter(|account| !exclude_accounts.contains(&account.id))
        .collect();
    let candidates = crate::account_spend::filter_spent_candidates(
        candidates,
        &app.store,
        &step.model,
        now_ms,
    );
    let candidates = candidates
        .into_iter()
        .filter(|account| {
            match crate::account_spend::model_spent_until(
                &app.store,
                step.provider_id.as_str(),
                account,
                &step.model,
                now_ms,
            ) {
                Some(reset_at_ms) => {
                    app.health.cool_down(
                        &select::cooldown_key(
                            mr_core::model::CooldownScope::Model,
                            step.provider_id.as_str(),
                            account.id.as_str(),
                            &step.model,
                            select::CooldownReason::QuotaExhausted,
                        ),
                        reset_at_ms,
                        select::CooldownReason::QuotaExhausted,
                    );
                    tracing::info!(
                        provider = %step.provider_id,
                        account = %account.id,
                        model = %step.model,
                        reset_at_ms,
                        "account skipped: the provider's own quota report has this model spent"
                    );
                    false
                }
                None => true,
            }
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        if is_sticky_step {
            if let Some(combo) = combo {
                app.sticky_success
                    .clear(&combo.id, client_session_hint(actx.headers));
            }
            sticky_cleared = true;
        }
        let mut selected = provider
            .accounts
            .iter()
            .filter(|account| select::step_allows_account(step, account))
            .peekable();
        let cause = if selected.peek().is_some()
            && !selected.any(|account| select::account_allows_model(account, &step.model))
        {
            SkipCause::ModelNotAllowed
        } else {
            SkipCause::NoUsableAccount
        };
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause,
            note: None,
        };
    }

    let mut candidates = candidates;
    if let Some(session) = account_session_hint(headers) {
        if let Some(preferred) = app.sticky_success.account(
            actx.client_scope,
            session,
            step.provider_id.as_str(),
            &step.model,
            std::time::Instant::now(),
        ) {
            if let Some(index) = candidates
                .iter()
                .position(|account| account.id.as_str() == preferred)
            {
                candidates[..=index].rotate_right(1);
            }
        }
    }

    if let Some(cap) = provider.monthly_cap_usd {
        let spent = crate::account_spend::rental_month_spend_usd(
            &app.store,
            step.provider_id.as_str(),
            &step.model,
        );
        if spent >= cap {
            tracing::info!(
                provider = %step.provider_id,
                model = %step.model,
                spent_usd = spent,
                cap_usd = cap,
                "provider skipped: the rental's monthly spend cap is reached"
            );
            if is_sticky_step {
                if let Some(combo) = combo {
                    app.sticky_success
                        .clear(&combo.id, client_session_hint(actx.headers));
                }
                sticky_cleared = true;
            }
            return Attempt::Skip {
                sticky_cleared,
                fallback_target: fallback_target.take(),
                cause: SkipCause::SpendCapExceeded,
                note: Some(format!(
                    "the rental's monthly spend cap of ${cap:.2} is reached \
                     (${spent:.2} spent this month)"
                )),
            };
        }
    }

    let mut without_credential = 0usize;
    let mut unusable_credential = 0usize;
    let mut chosen = None;
    for candidate in candidates {
        match account_credential(app, step, candidate).await {
            AccountCredential::Usable {
                credential,
                oauth_headers,
                oauth_tokens,
            } => {
                chosen = Some((candidate, credential, oauth_headers, oauth_tokens));
                break;
            }
            AccountCredential::Unusable(CredentialMiss::Missing) => without_credential += 1,
            AccountCredential::Unusable(CredentialMiss::Unusable) => unusable_credential += 1,
            AccountCredential::VaultUnreadable(e) => {
                tracing::error!(error = %e, "the credential vault could not be read");
                return Attempt::Fatal {
                    response: error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        client_dialect,
                        "vault_error",
                        "the credential vault could not be read",
                    ),
                };
            }
        }
    }
    let Some((account, credential, oauth_headers, oauth_tokens)) = chosen else {
        return Attempt::Failed {
            response: Some(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                client_dialect,
                "no_usable_accounts",
                &no_credential_message(
                    provider,
                    &step.model,
                    without_credential,
                    unusable_credential,
                ),
            )),
            account: None,
            holdoff_ms: None,
            sticky_cleared,
            resource_exhausted: false,
            retry_accounts: true,
            advance_step: true,
        };
    };

    let ctx = TranslateCtx {
        route,
        client_dialect,
        upstream_dialect: provider.dialect,
        upstream_model: step.model.as_str(),
        client_streaming: head.wants_stream(),
        session_id: client_session_hint(headers),
    };
    let translated = match translate_request(&ctx, bytes) {
        Ok(t) => t,
        Err(e) => {
            return Attempt::Fatal {
                response: error_response(
                    StatusCode::BAD_REQUEST,
                    client_dialect,
                    "invalid_request_error",
                    &e.to_string(),
                ),
            };
        }
    };
    let (mut outgoing, force_stream, dialect_content_type, dialect_path, translated_body) =
        match translated {
            Some(t) => (
                t.body,
                t.force_stream,
                Some(t.content_type),
                t.path_override,
                true,
            ),
            None => (bytes.clone(), false, None, None, false),
        };
    let mut hide_stream_usage = false;
    let mut relay_chose_vibe_billing = false;
    match parse_outgoing_json(headers, translated_body, &outgoing) {
        OutgoingJson::InvalidJson => {
            return Attempt::Fatal {
                response: error_response(
                    StatusCode::BAD_REQUEST,
                    client_dialect,
                    "invalid_request_error",
                    "the request body must be valid JSON to inspect its modalities",
                ),
            };
        }
        OutgoingJson::NonJson => {
            if let Some(range) = head.model {
                let current = range.slice(bytes);
                if current != step.model.as_bytes() {
                    let mut retargeted =
                        Vec::with_capacity(bytes.len() + step.model.len() - current.len());
                    retargeted.extend_from_slice(&bytes[..range.start]);
                    retargeted.extend_from_slice(step.model.as_bytes());
                    retargeted.extend_from_slice(&bytes[range.end..]);
                    outgoing = retargeted.into();
                }
            }
        }
        OutgoingJson::Json(mut body_json) => {
            let mut dirty = false;
            let openai_stream_options = matches!(
                step.dialect,
                Dialect::OpenAi | Dialect::Copilot | Dialect::MistralVibeApi | Dialect::ModalVllm
            );
            let token_budgeted = openai_stream_options
                && matches!(route, RouteKind::ChatCompletions | RouteKind::Messages)
                && ticket
                    .as_ref()
                    .is_some_and(|ticket| ticket.is_token_budgeted());
            if openai_stream_options {
                let (changed, hide) = apply_stream_usage(&mut body_json, token_budgeted);
                dirty |= changed;
                hide_stream_usage = hide;
            }
            if !translated_body && !provider.base_url.as_str().contains("api.openai.com") {
                if strip_auto_tool_choice(&mut body_json) {
                    dirty = true;
                    tracing::debug!(provider = %provider.id, "dropped tool_choice=auto for endpoint");
                }
                let keep_metadata = step.dialect == Dialect::MistralVibeApi;
                if normalize_developer_role(&mut body_json, keep_metadata) {
                    dirty = true;
                    tracing::debug!(
                        provider = %step.provider_id,
                        model = %step.model,
                        "the developer role was normalized to system for this upstream"
                    );
                }
            }
            if step.dialect == Dialect::Antigravity {
                if let Err(message) = inject_antigravity_project(&mut body_json, oauth_tokens.as_ref()) {
                    return Attempt::Fatal {
                        response: error_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            client_dialect,
                            "server_error",
                            message,
                        ),
                    };
                }
                dirty = true;
            }
            if step.dialect == Dialect::MistralVibeApi && route == RouteKind::ChatCompletions {
                let (changed, chose_vibe) = inject_vibe_metadata(&mut body_json);
                dirty |= changed;
                relay_chose_vibe_billing = chose_vibe;
            }
            let client_stated_cap = if translated_body {
                serde_json::from_slice::<serde_json::Value>(bytes)
                    .ok()
                    .and_then(|v| stated_output_cap(&v))
            } else {
                None
            };
            match apply_reasoning_level(
                &mut body_json,
                step,
                translated_body,
                client_stated_cap,
                level_override,
                route,
            ) {
                Ok(changed) => dirty |= changed,
                Err(message) => {
                    return Attempt::Fatal {
                        response: error_response(
                            StatusCode::BAD_REQUEST,
                            client_dialect,
                            "invalid_request_error",
                            &message,
                        ),
                    };
                }
            }
            match apply_request_overrides(&mut body_json, step.request_overrides.as_deref()) {
                Ok(true) => {
                    dirty = true;
                    if token_budgeted {
                        apply_stream_usage(&mut body_json, true);
                    }
                }
                Ok(false) => {}
                Err(message) => {
                    return Attempt::Fatal {
                        response: error_response(
                            StatusCode::BAD_REQUEST,
                            client_dialect,
                            "invalid_request_error",
                            &message,
                        ),
                    };
                }
            }
            if let Some(message) = combo.and_then(|c| c.system_message.as_deref()) {
                dirty |= apply_system_message(&mut body_json, step.dialect, Some(message));
            }
            if let Ok(carried) = crate::upstream::detect_input_modalities(&body_json) {
                carried_modalities = carried;
            }
            match crate::upstream::rewrite_model_for_modalities(
                &mut body_json,
                |modality| {
                    step.accepts_modality(modality)
                        && !app
                            .relay
                            .modality_failed(step.provider_id.as_str(), &step.model, modality)
                },
                table.snapshot.routing_defaults(),
            ) {
                Ok(Some(target)) => {
                    fallback_target = Some(target);
                    return Attempt::Skip {
                        sticky_cleared,
                        fallback_target: fallback_target.take(),
                        cause: SkipCause::UnsupportedModality,
                        note: None,
                    };
                }
                Ok(None) => {}
                Err(error) => {
                    if matches!(
                        &error,
                        crate::upstream::ModalityError::UnsupportedType { .. }
                    ) {
                        return Attempt::Fatal {
                            response: error_response(
                                StatusCode::BAD_REQUEST,
                                client_dialect,
                                "invalid_request_error",
                                &error.with_model(&step.model).to_string(),
                            ),
                        };
                    }
                    let detail = error.with_model(&step.model).to_string();
                    tracing::info!(
                        provider = %step.provider_id,
                        model = %step.model,
                        modality_error = %detail,
                        "this step cannot carry the request's modality; trying the next step"
                    );
                    return Attempt::Skip {
                        sticky_cleared,
                        fallback_target: fallback_target.take(),
                        cause: SkipCause::UnsupportedModality,
                        note: Some(detail),
                    };
                }
            }
            if dirty {
                match serde_json::to_vec(&body_json) {
                    Ok(encoded) => outgoing = encoded.into(),
                    Err(_) => {
                        return Attempt::Fatal {
                            response: error_response(
                                StatusCode::BAD_REQUEST,
                                client_dialect,
                                "invalid_request_error",
                                "the rewritten request body could not be encoded",
                            ),
                        };
                    }
                }
            }
            if step.dialect == Dialect::ClaudeCli {
                match mr_dialects::claudecli::sanitize_cli_extensions(&outgoing) {
                    Ok(body) => outgoing = body,
                    Err(message) => {
                        return Attempt::Fatal {
                            response: error_response(
                                StatusCode::BAD_REQUEST,
                                client_dialect,
                                "invalid_request_error",
                                &message.to_string(),
                            ),
                        };
                    }
                }
                let tier = level_override
                    .or_else(|| mr_core::dialect::ReasoningLevel::from_u8(step.level))
                    .map(|level| level.as_str().to_owned());
                match mr_dialects::claudecli::steer_adaptive_effort(
                    &outgoing,
                    &step.model,
                    tier.as_deref(),
                ) {
                    Ok(body) => outgoing = body,
                    Err(message) => {
                        return Attempt::Fatal {
                            response: error_response(
                                StatusCode::BAD_REQUEST,
                                client_dialect,
                                "invalid_request_error",
                                &message.to_string(),
                            ),
                        };
                    }
                }
            }
        }
    }

    let copilot_host = oauth_tokens
        .as_ref()
        .and_then(|t| t.extra_str("copilot_api_host"));
    let mut url_step = (*step).clone();
    if step.dialect == Dialect::Copilot {
        if let Some(host) =
            copilot_host.filter(|host| host.starts_with("https://") && !host.contains('@'))
        {
            url_step.base_url = host.trim_end_matches('/').to_owned();
        }
    }
    let operator_path = if step.dialect == Dialect::Copilot {
        None
    } else {
        route_override_for(provider, route, uri.path())
    };
    let url_path = upstream_path(step.dialect, route, dialect_path.as_deref(), operator_path);
    let Some(built_url) = build_url(&url_step, url_path) else {
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause: SkipCause::UnbuildableUrl,
            note: None,
        };
    };

    let url = match mr_core::placeholders::substitute(&built_url, &account.placeholders) {
        Ok(url) => url,
        Err(problem) => {
            let message = format!(
                "provider {:?} account {:?}: {}",
                provider.id.as_str(),
                account.label.as_deref().unwrap_or(account.id.as_str()),
                problem.message()
            );
            return Attempt::Failed {
                response: Some(error_response(
                    StatusCode::BAD_GATEWAY,
                    client_dialect,
                    "account_placeholder_unfilled",
                    &message,
                )),
                account: Some(account.id.clone()),
                holdoff_ms: None,
                sticky_cleared,
                resource_exhausted: false,
                retry_accounts: true,
                advance_step: true,
            };
        }
    };

    let proxy_endpoint = match resolve_proxy(app, &table.snapshot, provider, account) {
        Ok(proxy) => proxy,
        Err(message) => {
            return Attempt::Fatal {
                response: error_response(
                    StatusCode::BAD_GATEWAY,
                    client_dialect,
                    "proxy_error",
                    message,
                ),
            }
        }
    };
    let pre_admitted_here = actx.pre_admitted.as_deref() == Some(step.provider_id.as_str());
    let budget_lease = if pre_admitted_here {
        None
    } else if provider.kv_pool_tokens.is_some()
        || provider.max_concurrent.is_some()
        || (step.dialect == Dialect::ModalVllm && provider.price_per_second.is_some())
    {
        let request_tokens = crate::quota::estimate_prompt_tokens(outgoing.len()).tokens;
        match app.kv_usage.reserve(
            step.provider_id.as_str().to_owned(),
            mr_core::ids::new_id(),
            request_tokens,
            crate::kv_budget::KvBudgetLimits {
                pool_tokens: provider.kv_pool_tokens,
                max_context: step.context_length.map(u64::from).or(provider.max_context),
                max_concurrent: provider.max_concurrent,
            },
            Some(crate::kv_budget::GpuBilling {
                store: Arc::clone(&app.store),
                provider_id: step.provider_id.as_str().to_owned(),
                model: step.model.clone(),
                price_per_second: provider.price_per_second,
                account_id: Some(account.id.as_str().to_owned()),
                started: std::time::Instant::now(),
            }),
        ) {
            Ok(lease) => Some(lease),
            Err(reason) => {
                let message = match reason {
                    crate::kv_budget::KvBudgetDenial::ContextExceeded => {
                        "the request exceeds the endpoint's configured model context"
                    }
                    crate::kv_budget::KvBudgetDenial::PoolTooSmall => {
                        "the request exceeds the endpoint's configured KV-token pool"
                    }
                    crate::kv_budget::KvBudgetDenial::PoolFull => {
                        "the endpoint's KV-token pool is fully reserved by in-flight requests"
                    }
                    crate::kv_budget::KvBudgetDenial::ConcurrencyFull => {
                        "the endpoint is at its configured maximum concurrent requests"
                    }
                };
                return Attempt::Failed {
                    response: Some(error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        client_dialect,
                        "kv_budget_exceeded",
                        message,
                    )),
                    account: Some(account.id.clone()),
                    holdoff_ms: None,
                    sticky_cleared,
                    resource_exhausted: false,
                    retry_accounts: false,
                    advance_step: true,
                };
            }
        }
    } else {
        None
    };

    let mut cursor_prepared = if step.dialect == Dialect::Cursor {
        if proxy_endpoint.is_some() {
            return Attempt::Fatal {
                response: error_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    client_dialect,
                    "server_error",
                    "this Cursor provider has a proxy configured, and the Cursor transport speaks \
                     HTTP/2 directly: a proxied bidirectional stream is not implemented, so the \
                     turn was refused rather than sent around your egress policy. Remove the proxy \
                     from this provider, or route to Cursor without one.",
                ),
            };
        }
        let mut auth_headers = HeaderMap::new();
        apply_auth(&mut auth_headers, &step.auth, credential.as_deref());
        let authorization = auth_headers
            .get(http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok());
        match authorization {
            None => {
                return Attempt::Fatal {
                    response: error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        client_dialect,
                        "server_error",
                        "the Cursor agent endpoint is authenticated with a bearer credential, and \
                         this provider's account has none: attach one with `mr account add` and set \
                         the provider's auth to `bearer`.",
                    ),
                };
            }
            Some(authorization) => {
                match crate::cursor_transport::prepare(
                    &ctx,
                    &outgoing,
                    authorization,
                    crate::cursor_transport::GHOST_MODE_DEFAULT,
                    Some(step.base_url.as_str()),
                ) {
                    Ok(prepared) => Some(prepared),
                    Err(error) => {
                        let (status, kind) = match error {
                            crate::cursor_transport::Error::Request(_) => {
                                (StatusCode::BAD_REQUEST, "invalid_request_error")
                            }
                            _ => (StatusCode::SERVICE_UNAVAILABLE, "server_error"),
                        };
                        return Attempt::Fatal {
                            response: error_response(
                                status,
                                client_dialect,
                                kind,
                                &error.to_string(),
                            ),
                        };
                    }
                }
            }
        }
    } else {
        None
    };

    let initial_body = outgoing.clone();
    let mut current_body = outgoing;
    current_body = clamp_generation_caps(current_body, step.max_output_tokens);
    let mut reconciled_once = false;
    let mut vibe_fallback_used = false;
    let mut auto_start_hold: Option<AutoStartHold> = None;

    let _inflight = app.account_inflight.begin(account.id.as_str());
    let spend_ticket = crate::account_spend::AccountSpendTicket::open(
        std::sync::Arc::clone(&app.store),
        std::sync::Arc::clone(&app.health),
        provider.id.as_str(),
        account,
        Some(&step.model),
        now_ms,
    );

    let response = loop {
        let sent = match cursor_prepared.take() {
            None if step.dialect != Dialect::Freebuff => {
                let per_send_headers = if matches!(&step.auth, AuthKind::OAuth { platform } if platform == "freecode")
                {
                    match oauth_tokens.as_ref().ok_or(()).and_then(|tokens| {
                        mr_core::oauth::freecode::request_headers(tokens, method.as_str(), &url).map_err(|_| ())
                    }) {
                        Ok(headers) => Some(headers),
                        Err(()) => return Attempt::Fatal { response: error_response(
                            StatusCode::SERVICE_UNAVAILABLE, client_dialect, "server_error",
                            "the Freecode account is missing a valid proof-of-possession credential",
                        ) },
                    }
                } else {
                    None
                };
                let request = UpstreamRequest {
                    method: method.clone(),
                    url: url.clone(),
                    headers: upstream_headers(
                        provider,
                        step,
                        credential.as_deref(),
                        headers,
                        &head,
                        force_stream,
                        dialect_content_type,
                        per_send_headers.as_deref().unwrap_or(&oauth_headers),
                    ),
                    proxy: proxy_endpoint.clone(),
                    body: current_body.clone(),
                    http2: provider.http2,
                    connect_timeout: Duration::from_millis(
                        provider
                            .cold_start_ttfb_timeout_ms
                            .map(|_| step.connect_timeout_ms.max(300_000))
                            .unwrap_or(step.connect_timeout_ms),
                    ),
                    ttfb_timeout: Duration::from_millis(
                        provider
                            .cold_start_ttfb_timeout_ms
                            .unwrap_or(step.ttfb_timeout_ms),
                    ),
                    total_timeout: (step.total_timeout_ms > 0).then(|| {
                        Duration::from_millis(
                            step.total_timeout_ms
                                .max(provider.cold_start_ttfb_timeout_ms.unwrap_or(0)),
                        )
                    }),
                };
                app.relay.upstream().send(request).await
            }
            None => {
                let credential = credential.as_deref().unwrap_or("");
                let data_collection = "deny";
                let freebuff_user_id = oauth_tokens
                    .as_ref()
                    .and_then(|t| t.extra.get("user_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_owned();
                crate::freebuff_transport::run_turn(
                    crate::freebuff_transport::Turn {
                        upstream: app.relay.upstream(),
                        state: &crate::freebuff_transport::FreebuffState::shared(),
                        credential,
                        user_id: &freebuff_user_id,
                        base_url: step.base_url.as_str(),
                        model: step.model.as_str(),
                        data_collection,
                        proxy: proxy_endpoint.as_ref(),
                    },
                    current_body.clone(),
                )
                .await
                .map_err(|error| UpstreamError::Connect(error.to_string()))
            }
            Some(prepared) => match crate::cursor_transport::default_exchange() {
                Ok(exchange) => crate::cursor_transport::run(
                    exchange,
                    prepared,
                    crate::cursor_transport::TOTAL_TIMEOUT,
                )
                .await
                .map_err(|error| UpstreamError::Connect(error.to_string())),
                Err(error) => Err(UpstreamError::Tls(error.to_string())),
            },
        };

        match sent {
            Ok(resp) if resp.status.is_success() => break Ok(resp),
            Ok(resp)
                if !vibe_fallback_used
                    && relay_chose_vibe_billing
                    && step.dialect == Dialect::MistralVibeApi
                    && !step.model.contains("-vibe-free")
                    && names_vibe_budget_refusal(resp.body.first_frame_bytes().map(|b| b.as_ref())) =>
            {
                vibe_fallback_used = true;
                match flip_vibe_call_source_to_api(&current_body) {
                    Some(flipped) => {
                        tracing::info!(
                            provider = %step.provider_id,
                            model = %step.model,
                            account = %account.id,
                            "vibe budget exhausted on a relay-injected billing choice; re-dialling once on the api budget"
                        );
                        current_body = Bytes::from(flipped);
                        continue;
                    }
                    None => break Ok(resp),
                }
            }
            Ok(resp)
                if !reconciled_once
                    && step.dialect != Dialect::Cursor
                    && resp.status.is_client_error()
                    && resp.status != StatusCode::UNAUTHORIZED
                    && resp.status != StatusCode::FORBIDDEN
                    && !(resp.status == StatusCode::NOT_FOUND
                        && is_modal_no_such_function(
                            resp.body.first_frame_bytes().map(|b| b.as_ref()),
                        ))
                    && resp.status != StatusCode::TOO_MANY_REQUESTS =>
            {
                let first_frame = resp.body.first_frame_bytes();
                let error_text = first_frame
                    .map(|b| String::from_utf8_lossy(b))
                    .unwrap_or_default();
                let requested_effort = crate::reasoning::extract_requested_effort(&initial_body);

                if let Some(action) =
                    crate::reasoning::inspect_refusal(&error_text, requested_effort.as_deref())
                {
                    if let Some(new_body) =
                        crate::reasoning::apply_reconcile_to_body(&initial_body, &action)
                    {
                        reconciled_once = true;
                        let target_desc = match &action {
                            crate::reasoning::ReconcileAction::Remap(target) => target.as_str(),
                            crate::reasoning::ReconcileAction::DropField => "none (dropped)",
                        };
                        tracing::warn!(
                            provider = %step.provider_id,
                            model = model_name,
                            original = requested_effort.as_deref().unwrap_or("unspecified"),
                            reconciled = target_desc,
                            "reconciling unsupported reasoning effort and retrying upstream attempt once"
                        );
                        current_body = Bytes::from(new_body);
                        continue;
                    }
                }
                break Ok(resp);
            }
            other => {
                if app.auto_start_rentals
                    && is_rental_endpoint(provider, step.dialect)
                    && dial_is_down(&other)
                {
                    if let Some(platform) = provider.rental_platform.as_deref() {
                        if let Some(until_ms) = app.health.platform_parked_until(platform) {
                            match app.rental_cooldown.while_cooling {
                                mr_core::config::RentalCoolingAction::Reject => {
                                    tracing::info!(
                                        provider = %step.provider_id,
                                        model = model_name,
                                        platform,
                                        until_ms,
                                        "not holding: the rental platform is inside its post-death quiet period and the action is to reject"
                                    );
                                    break other;
                                }
                                mr_core::config::RentalCoolingAction::Hold => {
                                    tracing::info!(
                                        provider = %step.provider_id,
                                        model = model_name,
                                        platform,
                                        until_ms,
                                        "holding: the rental platform is inside its post-death quiet period but is expected back"
                                    );
                                }
                            }
                        }
                    }
                    let wake_account = account
                        .secret_ref
                        .as_deref()
                        .and_then(|r| r.strip_prefix("rental:"))
                        .unwrap_or_else(|| account.id.as_str());
                    let api_credential = account
                        .secret_ref
                        .as_deref()
                        .filter(|r| r.starts_with("rental:"))
                        .and_then(|r| app.vault.get(&format!("{r}:api")).ok().flatten());
                    let outcome = if step.dialect == Dialect::ModalVllm {
                        app.waker
                            .wake(
                                step.provider_id.as_str(),
                                wake_account,
                                api_credential.as_deref().or(credential.as_deref()),
                            )
                            .await
                    } else {
                        let serve = provider.serve.as_ref();
                        let kaggle_token = crate::kaggle_wake::serve_account(serve)
                            .and_then(|acct| app.vault.get(&format!("rental:{acct}")).ok().flatten());
                        app.kaggle_waker
                            .wake(
                                step.provider_id.as_str(),
                                provider.rental_platform.as_deref(),
                                serve,
                                kaggle_token.as_deref(),
                            )
                            .await
                    };
                    let holds = outcome.holds() || step.dialect != Dialect::ModalVllm;
                    if holds {
                        let now = std::time::Instant::now();
                        let hold = auto_start_hold.get_or_insert_with(|| {
                            let budget = Duration::from_millis(
                                provider.cold_start_ttfb_timeout_ms.unwrap_or(300_000),
                            );
                            let deadline = now + budget;
                            let deadline = if step.total_timeout_ms > 0 {
                                std::cmp::min(
                                    deadline,
                                    started + Duration::from_millis(step.total_timeout_ms),
                                )
                            } else {
                                deadline
                            };
                            AutoStartHold {
                                deadline,
                                next_wait: crate::modal_wake::RETRY_BACKOFF_START,
                            }
                        });
                        if now < hold.deadline {
                            let wait = std::cmp::min(
                                hold.next_wait,
                                hold.deadline.saturating_duration_since(now),
                            );
                            hold.next_wait = std::cmp::min(
                                hold.next_wait.saturating_mul(2),
                                crate::modal_wake::RETRY_BACKOFF_MAX,
                            );
                            tracing::info!(
                                provider = %step.provider_id,
                                account = %account.id,
                                model = model_name,
                                wait_ms = wait.as_millis(),
                                remaining_ms = hold.deadline.saturating_duration_since(now).as_millis(),
                                "holding the request behind the down endpoint; re-dialing"
                            );
                            tokio::time::sleep(wait).await;
                            auto_start_hold = Some(hold.clone());
                            continue;
                        }
                        tracing::info!(
                            provider = %step.provider_id,
                            account = %account.id,
                            model = model_name,
                            "the cold-start hold budget elapsed; parking and failing over"
                        );
                    }
                }
                break other;
            }
        }
    };

    match response {
        Ok(response) if response.status.is_success() => {
            let response_translated =
                translated_body || matches!(step.dialect, Dialect::Cursor | Dialect::Freecode);
            let client_response = match build_client_response(
                ctx,
                response_translated,
                hide_stream_usage,
                response,
                ticket,
                spend_ticket,
            )
            .await
            {
                Ok(response) => response,
                Err(err) => {
                    if is_sticky_step {
                        if let Some(combo) = combo {
                            app.sticky_success
                                .clear(&combo.id, client_session_hint(actx.headers));
                        }
                        sticky_cleared = true;
                    }
                    return Attempt::Failed {
                        response: Some(error_response(
                            StatusCode::BAD_GATEWAY,
                            client_dialect,
                            "upstream_body_incomplete",
                            &err,
                        )),
                        account: Some(account.id.clone()),
                        holdoff_ms: None,
                        sticky_cleared,
                        resource_exhausted: false,
                        retry_accounts: true,
                        advance_step: true,
                    };
                }
            };
            app.health
                .record_success(step.provider_id.as_str(), account.id.as_str(), &step.model);
            if let Some(session) = account_session_hint(headers) {
                app.sticky_success.record_account(
                    actx.client_scope,
                    session,
                    step.provider_id.as_str(),
                    &step.model,
                    account.id.as_str(),
                    std::time::Instant::now(),
                );
            }
            if let Some(combo) = combo.filter(|c| sticky_applies(c)) {
                let position = combo.steps.iter().position(|candidate| {
                    candidate.provider_id.as_str() == step.provider_id.as_str()
                        && candidate.model == step.model
                        && candidate.level == step.level
                });
                if position == Some(0) {
                    app.sticky_success
                        .clear(&combo.id, client_session_hint(actx.headers));
                } else {
                    app.sticky_success.record_success(
                        &combo.id,
                        client_session_hint(actx.headers),
                        &combo.steps,
                        step,
                        Duration::from_secs(combo.sticky_success_window_secs as u64),
                        std::time::Instant::now(),
                    );
                }
            }
            tracing::debug!(
                model = model_name,
                provider = %step.provider_id,
                auth_us = auth_done.as_micros() as u64,
                scan_us = (scan_done - auth_done).as_micros() as u64,
                lookup_us = (lookup_done - scan_done).as_micros() as u64,
                total_us = started.elapsed().as_micros() as u64,
                "served"
            );
            let client_response = if route == RouteKind::Responses
                && !response_translated
                && crate::responses::asked_to_store(&initial_body)
            {
                crate::responses::record_while_streaming(
                    app.clone(),
                    initial_body.to_vec(),
                    client_response,
                )
            } else {
                client_response
            };
            Attempt::Answer(match budget_lease {
                Some(mut lease) => {
                    lease.mark_success();
                    budget_lease_response(client_response, lease)
                }
                None => client_response,
            })
        }
        Ok(response) => {
            if is_sticky_step {
                if let Some(combo) = combo {
                    app.sticky_success
                        .clear(&combo.id, client_session_hint(actx.headers));
                }
                sticky_cleared = true;
            }
            let parsed_refusal = response
                .body
                .first_frame_bytes()
                .map(|bytes| RefusalBody::parse(bytes));
            if response.status == StatusCode::FORBIDDEN
                && parsed_refusal
                    .as_ref()
                    .is_some_and(RefusalBody::desktop_client_required)
            {
                tracing::warn!(provider = %step.provider_id, "upstream requires its desktop client");
                return Attempt::Failed {
                    response: Some(build_response(response, None)),
                    account: Some(account.id.clone()),
                    holdoff_ms: None,
                    sticky_cleared,
                    resource_exhausted: false,
                    retry_accounts: false,
                    advance_step: true,
                };
            }
            let mut reason = classify_status(response.status, step.dialect == Dialect::ModalVllm);
            let modal_cold_start = reason == select::CooldownReason::ColdStart;
            let mut named_wait = retry_after_ms(&response.headers);
            let refusal_wait = if matches!(
                response.status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::PAYMENT_REQUIRED
                    | StatusCode::FORBIDDEN
                    | StatusCode::BAD_REQUEST
                    | StatusCode::CONFLICT
            ) {
                parsed_refusal.as_ref().and_then(RefusalBody::exhausted)
            } else {
                None
            };
            if let Some(refusal) = refusal_wait {
                if response.status != StatusCode::TOO_MANY_REQUESTS
                    || refusal.reason != select::CooldownReason::RateLimited
                {
                    reason = refusal.reason;
                }
                named_wait = refusal.wait_ms.or(named_wait);
            }
            let stated_holdoff = named_wait;
            if reason == select::CooldownReason::RateLimited && named_wait.is_none() {
                named_wait = Some(UNSTATED_RATE_LIMIT_COOLDOWN_MS);
                tracing::debug!(
                    model = model_name,
                    provider = %step.provider_id,
                    "429 without a stated recovery; failing over and cooling briefly"
                );
            }
            let model_unavailable = parsed_refusal
                .as_ref()
                .is_some_and(RefusalBody::is_model_unavailable);
            if model_unavailable {
                reason = select::CooldownReason::QuotaExhausted;
            }
            let unroutable_model = response.status == StatusCode::NOT_FOUND
                && parsed_refusal
                    .as_ref()
                    .is_some_and(RefusalBody::is_google_not_found);
            if unroutable_model {
                reason = select::CooldownReason::QuotaExhausted;
                named_wait = Some(UNROUTABLE_MODEL_PARK_MS);
            }
            let workspace_disabled = response.status == StatusCode::NOT_FOUND
                && parsed_refusal
                    .as_ref()
                    .is_some_and(RefusalBody::is_modal_workspace_disabled);
            if workspace_disabled {
                reason = select::CooldownReason::QuotaExhausted;
                named_wait = Some(MODAL_WORKSPACE_DISABLED_PARK_MS);
            }
            let capacity_exhausted = response.status == StatusCode::SERVICE_UNAVAILABLE
                && parsed_refusal
                    .as_ref()
                    .is_some_and(RefusalBody::is_model_capacity_exhausted);
            if capacity_exhausted {
                reason = select::CooldownReason::RateLimited;
                named_wait = Some(UNSTATED_RATE_LIMIT_COOLDOWN_MS);
            }
            let resource_exhausted = parsed_refusal
                .as_ref()
                .is_some_and(RefusalBody::is_resource_exhausted);
            let excerpt = response
                .body
                .first_frame_bytes()
                .map(|bytes| String::from_utf8_lossy(&bytes[..bytes.len().min(2000)]).into_owned())
                .unwrap_or_default();
            tracing::warn!(
                model = model_name,
                provider = %step.provider_id,
                account = %account.id,
                status = response.status.as_u16(),
                reason = ?reason,
                model_unavailable,
                named_wait_ms = named_wait,
                body = %excerpt,
                "upstream refused the request"
            );
            if matches!(reason, select::CooldownReason::InvalidRequest)
                && !carried_modalities.is_empty()
            {
                let is_count_limit = carried_modalities.len() == 1
                    && matches!(carried_modalities.first(), Some(InputModality::Image))
                    && parsed_refusal
                        .as_ref()
                        .is_some_and(RefusalBody::is_media_count_limit);
                let names_modality_unsupported = parsed_refusal
                    .as_ref()
                    .is_some_and(RefusalBody::is_modality_unsupported);
                if is_count_limit {
                    tracing::info!(
                        provider = %step.provider_id,
                        model = %step.model,
                        modality = "image",
                        "media count limit; not marking the modality unsupported"
                    );
                } else if !names_modality_unsupported {
                    tracing::info!(
                        provider = %step.provider_id,
                        model = %step.model,
                        "upstream refused an image-bearing request without naming the modality; not marking it unsupported"
                    );
                } else {
                    for modality in &carried_modalities {
                        app.relay.learn_modality_failure(
                            step.provider_id.as_str(),
                            &step.model,
                            *modality,
                        );
                        tracing::info!(
                            provider = %step.provider_id,
                            model = %step.model,
                            modality = %modality.as_str(),
                            "input modality failed upstream; marking it unsupported for this model"
                        );
                    }
                }
                return Attempt::Failed {
                    response: Some(build_response(response, None)),
                    account: Some(account.id.clone()),
                    holdoff_ms: None,
                    sticky_cleared,
                    resource_exhausted: false,
                    retry_accounts: false,
                    advance_step: true,
                };
            }
            let rebuilt = response;
            let effective_scope = if modal_cold_start || model_unavailable || unroutable_model {
                mr_core::model::CooldownScope::Model
            } else if reason == select::CooldownReason::RateLimited {
                mr_core::model::CooldownScope::Account
            } else {
                refusal_wait
                    .and_then(|refusal| refusal.scope)
                    .unwrap_or(provider.cooldown_scope)
            };
            app.health.cool_down(
                &select::cooldown_key(
                    effective_scope,
                    step.provider_id.as_str(),
                    account.id.as_str(),
                    &step.model,
                    reason,
                ),
                select::cooldown_until(
                    reason,
                    app.health.failures(
                        effective_scope,
                        step.provider_id.as_str(),
                        account.id.as_str(),
                        &step.model,
                    ),
                    named_wait,
                    quota,
                ),
                reason,
            );
            Attempt::Failed {
                response: Some(build_response(rebuilt, None)),
                account: Some(account.id.clone()),
                holdoff_ms: if reason == select::CooldownReason::RateLimited {
                    stated_holdoff
                } else {
                    None
                },
                sticky_cleared,
                resource_exhausted,
                retry_accounts: !workspace_disabled,
                advance_step: reason != select::CooldownReason::RateLimited || resource_exhausted,
            }
        }
        Err(e) => {
            if is_sticky_step {
                if let Some(combo) = combo {
                    app.sticky_success
                        .clear(&combo.id, client_session_hint(actx.headers));
                }
                sticky_cleared = true;
            }
            if let UpstreamError::Proxy(message) = &e {
                tracing::warn!(
                    model = model_name,
                    provider = %step.provider_id,
                    error = %e,
                    "the configured proxy could not be used; the request is not being rerouted"
                );
                return Attempt::Fatal {
                    response: error_response(
                        StatusCode::BAD_GATEWAY,
                        client_dialect,
                        "proxy_error",
                        &format!(
                            "the request could not be sent through the configured proxy: {message}"
                        ),
                    ),
                };
            }
            let reason = select::CooldownReason::Backoff;
            let scope = mr_core::model::CooldownScope::Account;
            app.health.cool_down(
                &select::cooldown_key(
                    scope,
                    step.provider_id.as_str(),
                    account.id.as_str(),
                    &step.model,
                    reason,
                ),
                select::cooldown_until(
                    reason,
                    app.health.failures(
                        scope,
                        step.provider_id.as_str(),
                        account.id.as_str(),
                        &step.model,
                    ),
                    None,
                    quota,
                ),
                reason,
            );
            tracing::warn!(
                model = model_name,
                provider = %step.provider_id,
                account = %account.id,
                error = %e,
                "upstream failed"
            );
            Attempt::Failed {
                response: None,
                account: Some(account.id.clone()),
                holdoff_ms: None,
                sticky_cleared,
                resource_exhausted: false,
                retry_accounts: true,
                advance_step: true,
            }
        }
    }
}

type PendingAttempt<'a> = Pin<Box<dyn Future<Output = (usize, Attempt)> + Send + 'a>>;

enum HedgeOutcome {
    Won {
        response: Response,
        winner: String,
    },
    NoWinner {
        last_failure: Option<Response>,
        fallback_target: Option<String>,
        sticky_cleared: bool,
    },
    Fatal {
        response: Response,
        attempted: String,
    },
}

fn participant_id(step: &StepPlan) -> String {
    format!("{}/{}", step.provider_id, step.model)
}

fn served_combo(
    app: &AppState,
    activity: Option<(&str, &str)>,
    step: String,
    started_at: u64,
    response: Response,
) -> Response {
    let Some((combo, requested)) = activity else {
        return response;
    };
    let guard = app.activity.begin(combo, requested, &step, started_at);
    crate::activity::watch(response, guard)
}

fn failed_combo(
    app: &AppState,
    activity: Option<(&str, &str)>,
    attempted: Option<&str>,
    started_at: u64,
) {
    let (Some((combo, requested)), Some(step)) = (activity, attempted) else {
        return;
    };
    app.activity.failed(combo, requested, step, started_at);
}

fn passed_replacements(
    outcomes: &mut [Option<Attempt>],
    states: &[select::Participant],
    winner: usize,
    window_ms: u64,
    participants: &[&StepPlan],
    exclude_provider: Option<ProviderId>,
) -> Vec<crate::recovery::Replacement> {
    let mut passed = Vec::new();
    for (index, outcome) in outcomes.iter_mut().enumerate() {
        if index == winner {
            continue;
        }
        if !states[index].replied_in_window(window_ms) {
            continue;
        }
        if let Some(ref excluded) = exclude_provider {
            if participants[index].provider_id == *excluded {
                continue;
            }
        }
        if let Some(Attempt::Answer(response)) = outcome.take() {
            passed.push(crate::recovery::Replacement {
                id: participant_id(participants[index]),
                body: response.into_body(),
            });
        }
    }
    passed
}

fn commit_hedge_winner(
    actx: &AttemptContext<'_>,
    hedge: &mr_core::snapshot::HedgePlan,
    outcomes: &mut [Option<Attempt>],
    states: &[select::Participant],
    participants: &[&StepPlan],
    winner: usize,
    response: Response,
) -> Response {
    let exclude_provider = match &hedge.on_winner_fail {
        mr_core::dialect::WinnerFailMode::PickHighestPassedDifferentProvider => {
            Some(participants[winner].provider_id.clone())
        }
        _ => None,
    };
    let replacements = passed_replacements(
        outcomes,
        states,
        winner,
        u64::from(hedge.window_ms),
        participants,
        exclude_provider,
    );

    let mode = hedge.on_winner_fail.clone();
    let rerun_max_rounds = match mode {
        mr_core::dialect::WinnerFailMode::RerunExcluding { max_rounds } => max_rounds,
        mr_core::dialect::WinnerFailMode::StableFallback { .. } => 1,
        _ => 0,
    };
    let stable_step = match mode {
        mr_core::dialect::WinnerFailMode::StableFallback { step } => Some(step),
        _ => None,
    };
    let failed_sources: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let rerun_factory = if rerun_max_rounds > 0 {
        let owned = owned_from_actx(actx);
        let failed_in_factory = std::sync::Arc::clone(&failed_sources);
        let remaining: Vec<StepPlan> = participants
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != winner)
            .filter(|(i, _step)| {
                !matches!(outcomes[*i], Some(Attempt::Failed { .. }))
            })
            .filter(|(i, _)| match stable_step {
                Some(nominated) => actx
                    .combo
                    .map(|combo| combo.hedge.participants.get(*i).copied() == Some(nominated))
                    .unwrap_or(false),
                None => true,
            })
            .map(|(_, s)| (*s).clone())
            .collect();
        let factory: RerunFactory = Box::new(move || {
            let owned = owned.clone();
            let remaining = remaining.clone();
            let failed_in_factory = std::sync::Arc::clone(&failed_in_factory);
            Box::pin(async move {
                let remaining: Vec<StepPlan> = {
                    let dead = failed_in_factory.lock().unwrap_or_else(|e| e.into_inner());
                    remaining
                        .into_iter()
                        .filter(|step| !dead.contains(&participant_id(step)))
                        .collect()
                };
                let mut found: Vec<crate::recovery::Replacement> = Vec::new();
                for step in remaining {
                    let is_sticky = sticky_step_is(owned.combo.as_ref(), owned.sticky_index, &step);
                    let attempt = attempt_from_owned(&owned, &step, is_sticky).await;
                    if let Attempt::Answer(response) = attempt {
                        found.push(crate::recovery::Replacement {
                            id: participant_id(&step),
                            body: response.into_body(),
                        });
                        break;
                    }
                }
                Ok::<Vec<crate::recovery::Replacement>, axum::Error>(found)
            })
                as Pin<
                    Box<
                        dyn Future<Output = Result<Vec<crate::recovery::Replacement>, axum::Error>>
                            + Send,
                    >,
                >
        });
        Some(factory)
    } else {
        None
    };

    let policy = actx
        .combo
        .map(|combo| combo.midstream_policy)
        .unwrap_or_default();
    crate::recovery::wrap(
        response,
        replacements,
        crate::recovery::RecoveryConfig {
            policy,
            mode,
            client_dialect: actx.client_dialect,
            winner_id: participant_id(participants[winner]),
            announceable: actx.head.wants_stream(),
            rerun_factory,
            rerun_max_rounds,
            failed_sources,
        },
    )
}

#[derive(Clone)]
struct OwnedAttempt {
    app: AppState,
    table: Arc<RouteTable>,
    now_ms: u64,
    combo: Option<mr_core::snapshot::ComboPlan>,
    client_scope: String,
    client_dialect: Dialect,
    method: Method,
    headers: HeaderMap,
    head: RequestHead,
    bytes: Bytes,
    model_name: String,
    route: RouteKind,
    uri: Uri,
    level_override: Option<ReasoningLevel>,
    quota: mr_core::config::QuotaConfig,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    started: std::time::Instant,
    auth_done: std::time::Duration,
    scan_done: std::time::Duration,
    lookup_done: std::time::Duration,
    sticky_index: Option<usize>,
    pre_admitted: Option<String>,
}

fn owned_from_actx(actx: &AttemptContext<'_>) -> OwnedAttempt {
    OwnedAttempt {
        app: actx.app.clone(),
        table: actx.table.clone(),
        now_ms: actx.now_ms,
        combo: actx.combo.cloned(),
        client_scope: actx.client_scope.to_owned(),
        client_dialect: actx.client_dialect,
        method: actx.method.clone(),
        headers: actx.headers.clone(),
        head: actx.head.clone(),
        bytes: actx.bytes.clone(),
        model_name: actx.model_name.to_owned(),
        route: actx.route,
        uri: actx.uri.clone(),
        level_override: actx.level_override,
        quota: actx.quota.clone(),
        ticket: actx.ticket.clone(),
        started: actx.started,
        auth_done: actx.auth_done,
        scan_done: actx.scan_done,
        lookup_done: actx.lookup_done,
        sticky_index: actx.sticky_index,
        pre_admitted: actx.pre_admitted.clone(),
    }
}

async fn attempt_from_owned(owned: &OwnedAttempt, step: &StepPlan, is_sticky: bool) -> Attempt {
    let ctx = AttemptContext {
        app: &owned.app,
        table: owned.table.clone(),
        now_ms: owned.now_ms,
        combo: owned.combo.as_ref(),
        client_scope: &owned.client_scope,
        client_dialect: owned.client_dialect,
        method: &owned.method,
        headers: &owned.headers,
        head: owned.head.clone(),
        bytes: &owned.bytes,
        model_name: &owned.model_name,
        route: owned.route,
        uri: &owned.uri,
        level_override: owned.level_override,
        quota: &owned.quota,
        ticket: owned.ticket.clone(),
        started: owned.started,
        auth_done: owned.auth_done,
        scan_done: owned.scan_done,
        lookup_done: owned.lookup_done,
        sticky_index: owned.sticky_index,
        pre_admitted: owned.pre_admitted.clone(),
    };
    attempt_step(&ctx, step, is_sticky, false, &[]).await
}

async fn run_hedge(
    actx: &AttemptContext<'_>,
    participants: &[&StepPlan],
    hedge: &mr_core::snapshot::HedgePlan,
) -> HedgeOutcome {
    let started = std::time::Instant::now();
    let window_ms = u64::from(hedge.window_ms);

    let mut pending: Vec<PendingAttempt<'_>> = participants
        .iter()
        .enumerate()
        .map(|(index, step)| {
            let future = attempt_step(
                actx,
                step,
                sticky_step_is(actx.combo, actx.sticky_index, step),
                false,
                &[],
            );
            Box::pin(async move { (index, future.await) }) as PendingAttempt<'_>
        })
        .collect();

    let mut states: Vec<select::Participant> =
        vec![select::Participant::PENDING; participants.len()];
    let mut outcomes: Vec<Option<Attempt>> = (0..participants.len()).map(|_| None).collect();
    let mut fallback_target: Option<String> = None;
    let mut sticky_cleared = false;

    while !pending.is_empty() {
        let loop_now_ms = started.elapsed().as_millis() as u64;
        let remaining_ms = window_ms.saturating_sub(loop_now_ms);
        let settled = match tokio::time::timeout(
            std::time::Duration::from_millis(remaining_ms),
            futures_util::future::select_all(pending.drain(..)),
        )
        .await
        {
            Ok((result, index, rest)) => {
                pending = rest;
                Some((result, index))
            }
            Err(_) => {
                pending = Vec::new();
                None
            }
        };
        let (participant, attempt) = match settled {
            Some(((participant, attempt), _index)) => (participant, attempt),
            None => {
                let elapsed_now = started.elapsed().as_millis() as u64;
                match select::hedge_decide(&states, window_ms, elapsed_now) {
                    select::HedgeDecision::Resolved(winner) => {
                        match outcomes[winner].take() {
                            Some(Attempt::Answer(response)) => {
                                let winner_id = participant_id(participants[winner]);
                                let response = commit_hedge_winner(
                                    actx,
                                    hedge,
                                    &mut outcomes,
                                    &states,
                                    participants,
                                    winner,
                                    response,
                                );
                                return HedgeOutcome::Won {
                                    response,
                                    winner: winner_id,
                                };
                            }
                            other => {
                                outcomes[winner] = other;
                                break;
                            }
                        }
                    }
                    select::HedgeDecision::NoWinner => break,
                    select::HedgeDecision::Waiting => {
                        if let Some(index) = outcomes
                            .iter()
                            .position(|o| matches!(o, Some(Attempt::Answer(_))))
                        {
                            if let Some(Attempt::Answer(response)) = outcomes[index].take() {
                                let winner_id = participant_id(participants[index]);
                                let response = commit_hedge_winner(
                                    actx,
                                    hedge,
                                    &mut outcomes,
                                    &states,
                                    participants,
                                    index,
                                    response,
                                );
                                return HedgeOutcome::Won {
                                    response,
                                    winner: winner_id,
                                };
                            }
                        }
                        let wait = window_ms.saturating_sub(elapsed_now).max(1);
                        tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                        continue;
                    }
                }
            }
        };

        let now_ms = started.elapsed().as_millis() as u64;
        states[participant] = match &attempt {
            Attempt::Answer(_) => select::Participant::arrived(now_ms),
            _ => select::Participant::FAILED,
        };
        match &attempt {
            Attempt::Failed {
                sticky_cleared: cleared,
                ..
            } => {
                sticky_cleared = sticky_cleared || *cleared;
            }
            Attempt::Skip {
                fallback_target: target,
                sticky_cleared: cleared,
                cause: _,
                note: _,
            } => {
                if target.is_some() {
                    fallback_target = target.clone();
                }
                sticky_cleared = sticky_cleared || *cleared;
            }
            Attempt::Fatal { .. } => {}
            Attempt::Answer(_) => {}
        }

        if let Attempt::Fatal { response } = attempt {
            return HedgeOutcome::Fatal {
                response,
                attempted: participant_id(participants[participant]),
            };
        }

        outcomes[participant] = Some(attempt);

        if let select::HedgeDecision::Resolved(winner) =
            select::hedge_decide(&states, window_ms, now_ms)
        {
            let response = match outcomes[winner].take() {
                Some(Attempt::Answer(response)) => response,
                _ => {
                    outcomes[winner] = None;
                    continue;
                }
            };

            let winner_id = participant_id(participants[winner]);
            let response = commit_hedge_winner(
                actx,
                hedge,
                &mut outcomes,
                &states,
                participants,
                winner,
                response,
            );
            return HedgeOutcome::Won {
                response,
                winner: winner_id,
            };
        }
    }

    let mut last_failure: Option<Response> = None;
    for outcome in outcomes.into_iter().flatten() {
        if let Attempt::Failed { response, .. } = outcome {
            last_failure = response;
        }
    }

    HedgeOutcome::NoWinner {
        last_failure,
        fallback_target,
        sticky_cleared,
    }
}

fn sticky_applies(combo: &mr_core::snapshot::ComboPlan) -> bool {
    matches!(
        combo.strategy,
        mr_core::ComboStrategy::Priority | mr_core::ComboStrategy::ResetAwarePriority
    ) && combo.sticky_success_window_secs > 0
}

const UNSTATED_RATE_LIMIT_COOLDOWN_MS: u64 = 2_000;

const LAST_RESORT_MAX_WAIT_MS: u64 = 5 * 60_000;

const HOLD_CEILING_WITH_SIBLING_MS: u64 = 15_000;

fn rate_limit_hold_ceiling_ms(configured_total_hold_ms: u64, sibling_available: bool) -> u64 {
    if sibling_available {
        configured_total_hold_ms.min(HOLD_CEILING_WITH_SIBLING_MS)
    } else {
        configured_total_hold_ms
    }
}

fn last_resort_step<'a>(
    app: &AppState,
    table: &RouteTable,
    steps: &[&'a StepPlan],
    raced: &[&StepPlan],
    now_ms: u64,
) -> Option<(u64, &'a StepPlan)> {
    let health = app.health.view();
    steps
        .iter()
        .copied()
        .filter(|step| !raced.iter().any(|tried| std::ptr::eq(*tried, *step)))
        .filter_map(|step| {
            let provider = table
                .snapshot
                .providers()
                .get(step.provider_index as usize)?;
            let soonest = provider
                .accounts
                .iter()
                .filter(|account| select::account_allows_model(account, &step.model))
                .filter(|account| {
                    select::step_allows_account(step, account)
                        && crate::account_spend::exhaustion_for(
                            &app.store,
                            account,
                            Some(&step.model),
                            now_ms,
                        )
                        .is_none()
                })
                .map(|account| {
                    select::route_reset_instant(
                        provider.id.as_str(),
                        account.id.as_str(),
                        &step.model,
                        &health,
                    )
                    .unwrap_or(now_ms)
                })
                .min()?;
            Some((soonest, step))
        })
        .min_by_key(|(soonest, _)| *soonest)
}

fn sticky_step_is(
    combo: Option<&mr_core::snapshot::ComboPlan>,
    sticky_index: Option<usize>,
    step: &StepPlan,
) -> bool {
    sticky_index.is_some_and(|index| {
        combo.is_some_and(|combo| {
            combo
                .steps
                .get(index)
                .is_some_and(|candidate| std::ptr::eq(candidate, step))
        })
    })
}

fn request_with_model(body: &Bytes, model: &str) -> Option<Bytes> {
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object_mut()?;
    if !object.contains_key("model") {
        return None;
    }
    object.insert("model".into(), serde_json::Value::String(model.to_owned()));
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

pub(crate) async fn read_body(mut body: AxumBody, max: usize) -> Result<Bytes, BodyError> {
    use http_body_util::BodyExt as _;
    let mut first = Bytes::new();
    let mut joined = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|error| BodyError::Read(error.to_string()))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        if data.is_empty() {
            continue;
        }
        if data.len() > max - first.len() - joined.len() {
            return Err(BodyError::TooLarge);
        }
        if joined.is_empty() && first.is_empty() {
            first = data;
        } else {
            joined.reserve(first.len() + data.len());
            joined.extend_from_slice(&std::mem::take(&mut first));
            joined.extend_from_slice(&data);
        }
    }
    Ok(if joined.is_empty() {
        first
    } else {
        joined.into()
    })
}

fn requested_model<'a>(head: &RequestHead, body: &'a [u8]) -> Option<std::borrow::Cow<'a, str>> {
    head.model_str_decoded(body)
}

pub(crate) fn presented_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_owned());
        }
    }
    let raw = headers.get("authorization")?.to_str().ok()?.trim();

    let raw = match raw.len() >= 6 && raw[..6].eq_ignore_ascii_case("bearer") {
        true => raw[6..].trim(),
        false => raw,
    };

    if raw.is_empty() {
        None
    } else {
        Some(raw.to_owned())
    }
}

pub(crate) fn recovery_response(headers: &HeaderMap, uri: &Uri, message: &str) -> Response {
    if presented_key(headers).is_some() {
        let dialect = if uri.path().starts_with("/v1/messages") {
            Dialect::Anthropic
        } else {
            Dialect::OpenAi
        };
        return auth_error(&AuthOutcome::Rejected, dialect);
    }
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        Dialect::OpenAi,
        "configuration_error",
        message,
    )
}

pub(crate) fn authenticate_request(
    relay: &RelayState,
    no_key_required: bool,
    presented: Option<&str>,
) -> AuthOutcome {
    if presented.is_none() && no_key_required {
        return AuthOutcome::Open;
    }
    match relay.authenticate(presented) {
        AuthOutcome::Open if presented.is_some() => AuthOutcome::Rejected,
        outcome => outcome,
    }
}

pub(crate) fn auth_error(outcome: &AuthOutcome, dialect: Dialect) -> Response {
    let message = match outcome {
        AuthOutcome::Missing => {
            "no client key was presented. Send one as `Authorization: Bearer <key>` or `x-api-key: <key>`."
        }
        _ => "the client key is not valid",
    };
    let mut response = error_response(
        StatusCode::UNAUTHORIZED,
        dialect,
        "invalid_api_key",
        message,
    );
    if let Ok(v) = HeaderValue::from_str("Bearer") {
        response.headers_mut().insert("www-authenticate", v);
    }
    response
}

fn capacity_refusal(body: &[u8]) -> Option<u64> {
    const MARKER: &str = "prefill_cap_refused";
    const FALLBACK_MS: u64 = 30_000;
    let text = std::str::from_utf8(body).ok()?;
    let at = text.find(MARKER)?;
    let mut words = text[at + MARKER.len()..]
        .split_whitespace()
        .map(|word| word.trim_matches(|c: char| !c.is_ascii_alphanumeric()));
    let hinted = words
        .by_ref()
        .find(|word| word.eq_ignore_ascii_case("after"))
        .and_then(|_| words.next())
        .and_then(|seconds| seconds.parse::<u64>().ok())
        .map(|seconds| seconds.min(86_400).saturating_mul(1000));
    Some(hinted.unwrap_or(FALLBACK_MS))
}

struct RefusalBody<'a> {
    raw: &'a [u8],
    raw_lower: String,
    json: Option<serde_json::Value>,
    msg_lower: String,
}

impl<'a> RefusalBody<'a> {
    fn parse(raw: &'a [u8]) -> Self {
        let raw_lower = String::from_utf8_lossy(raw).to_ascii_lowercase();
        let json = serde_json::from_slice::<serde_json::Value>(raw).ok();
        let msg_lower = json
            .as_ref()
            .map(refusal_text)
            .unwrap_or_default()
            .to_ascii_lowercase();
        Self {
            raw,
            raw_lower,
            json,
            msg_lower,
        }
    }

    fn desktop_client_required(&self) -> bool {
        self.json.as_ref().is_some_and(|body| {
            [body.get("code"), body.pointer("/error/code")]
                .into_iter()
                .flatten()
                .any(|code| code.as_str() == Some("desktop_client_required"))
        })
    }

    fn is_model_capacity_exhausted(&self) -> bool {
        self.raw_lower.contains("model_capacity_exhausted")
            || self.raw_lower.contains("no capacity available for model")
    }

    fn is_google_not_found(&self) -> bool {
        self.json
            .as_ref()
            .and_then(|value| {
                value
                    .get("error")
                    .and_then(|e| e.get("status"))
                    .or_else(|| value.get("status"))
                    .and_then(serde_json::Value::as_str)
            })
            == Some("NOT_FOUND")
    }

    fn is_model_unavailable(&self) -> bool {
        self.json
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(|error| error.get("type"))
            .and_then(serde_json::Value::as_str)
            == Some("model_unavailable")
    }

    fn is_modal_workspace_disabled(&self) -> bool {
        self.raw_lower.contains("workspace") && self.raw_lower.contains("is disabled")
    }

    fn is_resource_exhausted(&self) -> bool {
        self.raw_lower.contains("resource_exhausted")
            || self.raw_lower.contains("resource has been exhausted")
    }

    fn is_media_count_limit(&self) -> bool {
        contains_media_count_limit_phrase(&self.msg_lower)
            || contains_media_count_limit_phrase(&self.raw_lower)
    }

    fn is_modality_unsupported(&self) -> bool {
        contains_modality_unsupported_phrase(&self.msg_lower)
            || contains_modality_unsupported_phrase(&self.raw_lower)
    }

    fn exhausted(&self) -> Option<BodyRefusal> {
        if let Some(wait) = capacity_refusal(self.raw) {
            return Some(BodyRefusal {
                reason: select::CooldownReason::RateLimited,
                wait_ms: Some(wait),
                scope: None,
            });
        }
        let value = self.json.as_ref()?;
        let error = value.get("error").unwrap_or(value);
        let kind = error
            .get("type")
            .or_else(|| error.get("code"))
            .and_then(|kind| kind.as_str())
            .unwrap_or_default();
        let status_kind = error
            .get("status")
            .or_else(|| value.get("status"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let kind_lower = kind.to_ascii_lowercase();
        let status_lower = status_kind.to_ascii_lowercase();
        let resource_exhausted =
            kind_lower == "resource_exhausted" || status_lower.contains("resource_exhausted");
        let exhausted = matches!(
            kind_lower.as_str(),
            "usage_limit_reached" | "rate_limit_reached" | "insufficient_quota"
        ) || resource_exhausted;
        let seconds: Option<u64> = {
            let mut candidates: Vec<u64> = Vec::new();
            collect_reset_candidates(error, 0, &mut candidates);
            candidates.iter().copied().min()
        };
        let msg = self.msg_lower.as_str();
        let spoken = seconds.is_none().then(|| stated_wait_ms(msg)).flatten();
        let announced = seconds
            .map(|s| s.min(86_400).saturating_mul(1000))
            .or(spoken);
        let google_short_wait = resource_exhausted.then_some(10_000);

        let freecode_throttle = |code: &str| {
            matches!(
                code,
                "model_device_rate_limited" | "model_rate_limited" | "model_risk_throttled"
            )
        };
        let freecode_concurrency = |code: &str| {
            matches!(
                code,
                "model_account_concurrency_limited" | "model_concurrency_exhausted"
            )
        };
        let body_code = value
            .get("code")
            .and_then(serde_json::Value::as_str)
            .or_else(|| error.get("code").and_then(serde_json::Value::as_str))
            .unwrap_or_default();
        if freecode_concurrency(&kind_lower) || freecode_concurrency(body_code) {
            return Some(BodyRefusal {
                reason: select::CooldownReason::RateLimited,
                wait_ms: Some(CONCURRENCY_RETRY_MS),
                scope: Some(mr_core::model::CooldownScope::Account),
            });
        }
        if freecode_throttle(&kind_lower) || freecode_throttle(body_code) {
            return Some(BodyRefusal {
                reason: select::CooldownReason::RateLimited,
                wait_ms: announced,
                scope: Some(mr_core::model::CooldownScope::Account),
            });
        }

        let freecode_model_pool = |code: &str| {
            matches!(
                code,
                "model_promo_credit_exhausted"
                    | "model_openai_credit_exhausted"
                    | "ergo_voucher_required"
                    | "ergo_voucher_expired"
                    | "ergo_voucher_exhausted"
            )
        };
        if freecode_model_pool(&kind_lower)
            || freecode_model_pool(body_code)
            || msg.contains("weekly gemini allowance")
            || (msg.contains("choose another model") && msg.contains("allowance"))
        {
            return Some(BodyRefusal {
                reason: select::CooldownReason::QuotaExhausted,
                wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
                scope: Some(mr_core::model::CooldownScope::Model),
            });
        }
        let plan_limit = names_a_plan_limit(msg);
        if plan_limit {
            return Some(BodyRefusal {
                reason: select::CooldownReason::QuotaExhausted,
                wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
                scope: Some(mr_core::model::CooldownScope::Model),
            });
        }
        if kind_lower == "billing_api_budget_exhausted"
            || kind_lower == "billing_no_api_budget_configured"
            || kind_lower == "billing_vibe_budget_exhausted"
            || msg.contains("api budget")
            || msg.contains("vibe budget")
        {
            return Some(BodyRefusal {
                reason: select::CooldownReason::QuotaExhausted,
                wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
                scope: Some(mr_core::model::CooldownScope::Model),
            });
        }
        let spent_balance = names_a_spent_balance(msg);
        let spent_account = spent_balance || mentions_a_spent_window(msg);
        let concurrency = is_concurrency_refusal(msg);
        if !exhausted && spoken.is_none() && !spent_account && !concurrency {
            return None;
        }
        let wait_ms = announced
            .or(google_short_wait)
            .or_else(|| spent_balance.then_some(SPENT_BALANCE_PARK_MS));
        if concurrency {
            return Some(BodyRefusal {
                reason: select::CooldownReason::RateLimited,
                wait_ms: Some(CONCURRENCY_RETRY_MS),
                scope: Some(mr_core::model::CooldownScope::Account),
            });
        }
        if resource_exhausted
            || (!exhausted && !spent_account && !plan_limit && is_rate_limit_message(msg))
        {
            return Some(BodyRefusal {
                reason: select::CooldownReason::RateLimited,
                wait_ms: announced.or(google_short_wait),
                scope: Some(mr_core::model::CooldownScope::Account),
            });
        }
        Some(BodyRefusal {
            reason: select::CooldownReason::QuotaExhausted,
            wait_ms,
            scope: None,
        })
    }
}

fn contains_media_count_limit_phrase(text: &str) -> bool {
    text.contains("total number of images exceeds the maximum allowed")
        || text.contains("image count exceeds")
        || text.contains("too many images")
        || text.contains("maximum number of images")
        || text.contains("image limit")
        || text.contains("number of images exceeds")
        || text.contains("images exceed the maximum")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BodyRefusal {
    reason: select::CooldownReason,
    wait_ms: Option<u64>,
    scope: Option<mr_core::model::CooldownScope>,
}

const SPENT_BALANCE_PARK_MS: u64 = 3_600_000;
const UNROUTABLE_MODEL_PARK_MS: u64 = 86_400_000;
const MODAL_WORKSPACE_DISABLED_PARK_MS: u64 = 600_000;
const CONCURRENCY_RETRY_MS: u64 = 1_500;

fn refusal_text(value: &serde_json::Value) -> &str {
    let error = value.get("error").unwrap_or(value);
    [
        error.get("message"),
        error.get("detail"),
        value.get("detail"),
        value.get("message"),
        Some(error),
    ]
    .into_iter()
    .flatten()
    .filter_map(serde_json::Value::as_str)
    .next()
    .unwrap_or_default()
}

fn is_concurrency_refusal(lower: &str) -> bool {
    const PHRASES: [&str; 6] = [
        "concurrency",
        "concurrent request",
        "concurrent_requests",
        "requests in flight",
        "in-flight request",
        "parallel request",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn is_rate_limit_message(lower: &str) -> bool {
    ["rate limit", "too many requests", "throttl"]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

fn mentions_a_spent_window(lower: &str) -> bool {
    const WINDOWS: [&str; 10] = [
        "quota exceeded",
        "quota exhausted",
        "exceeded your quota",
        "exceeded your current quota",
        "spend limit",
        "credit limit",
        "resource has been exhausted",
        "check quota",
        "usage limit exceeded",
        "daily usage limit",
    ];
    WINDOWS.iter().any(|phrase| lower.contains(phrase))
}

fn names_a_spent_balance(lower: &str) -> bool {
    const PHRASES: [&str; 23] = [
        "insufficient credit",
        "insufficient balance",
        "insufficient funds",
        "enough credit",
        "out of credit",
        "no credit",
        "credit balance",
        "billing issue",
        "billing problem",
        "payment required",
        "exhausted balance",
        "balance exhausted",
        "balance is exhausted",
        "budget exhausted",
        "no balance",
        "zero balance",
        "out of balance",
        "top up",
        "add funds",
        "add credit",
        "recharge",
        "user is locked",
        "account is locked",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn names_a_plan_limit(lower: &str) -> bool {
    const PLAN: [&str; 6] = [
        "free plan",
        "free tier",
        "your plan",
        "your current plan",
        "your subscription",
        "subscription tier",
    ];
    const LIMIT: [&str; 8] = [
        "upgrade to",
        "upgrade for",
        "upgrade your",
        "does not include",
        "not included in",
        "is not included",
        "isn't included",
        "not available in",
    ];
    PLAN.iter().any(|phrase| lower.contains(phrase))
        && LIMIT.iter().any(|phrase| lower.contains(phrase))
}

fn stated_wait_ms(lower: &str) -> Option<u64> {
    const ANCHORS: [&str; 10] = [
        "resets in",
        "reset in",
        "resets every",
        "reset every",
        "retry in",
        "retry after",
        "try again in",
        "try again after",
        "available in",
        "available after",
    ];
    ANCHORS
        .iter()
        .find_map(|anchor| {
            lower
                .find(anchor)
                .and_then(|at| duration_after(&lower[at + anchor.len()..]))
        })
        .or_else(|| reset_instant_ms(&lower, time::OffsetDateTime::now_utc()))
}

const MONTH_WORDS: [&str; 12] = [
    "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
];

fn reset_instant_ms(text: &str, now: time::OffsetDateTime) -> Option<u64> {
    const DATE_ANCHORS: [&str; 12] = [
        "comes back on",
        "come back on",
        "starts on",
        "starts at",
        "resets on",
        "reset on",
        "resumes on",
        "available on",
        "available from",
        "back on",
        "resets at",
        "reset at",
    ];
    let (at, _) = DATE_ANCHORS
        .iter()
        .filter_map(|anchor| text.find(anchor).map(|at| (at, anchor.len())))
        .max_by_key(|(at, _)| *at)?;
    let rest = &text[at..];

    let mut tokens: Vec<(usize, usize, &str)> = Vec::new();
    let mut word_start: Option<usize> = None;
    for (i, c) in rest.char_indices() {
        if c.is_ascii_alphanumeric() {
            word_start.get_or_insert(i);
        } else if let Some(start) = word_start.take() {
            tokens.push((start, i, &rest[start..i]));
        }
    }
    if let Some(start) = word_start {
        tokens.push((start, rest.len(), &rest[start..]));
    }

    for (i, &(_, _, word)) in tokens.iter().enumerate() {
        let Some(month) = month_of(word) else {
            continue;
        };
        let Some(day) = i
            .checked_sub(1)
            .and_then(|d| tokens[d].2.parse::<u8>().ok())
        else {
            continue;
        };
        let Some(year) = tokens.get(i + 1).and_then(|t| t.2.parse::<i32>().ok()) else {
            continue;
        };
        if !(2020..=2100).contains(&year) {
            continue;
        }
        let (hour, minute) = tokens
            .get(i + 1)
            .and_then(|(_, end, _)| clock_after(&rest[*end..]))
            .unwrap_or((0, 0));
        let Ok(date) = time::Date::from_calendar_date(year, month, day) else {
            continue;
        };
        let Ok(target) = date.with_hms(hour, minute, 0) else {
            continue;
        };
        let millis = (target.assume_utc() - now).whole_milliseconds();
        if millis <= 0 || millis > 90 * 86_400_000 {
            return None;
        }
        return u64::try_from(millis).ok();
    }
    if let Some(rest) = text
        .split("resets at")
        .nth(1)
        .or_else(|| text.split("reset at").nth(1))
    {
        let trimmed = rest.trim_start();
        let digits: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        let parts: Vec<&str> = digits.split('-').filter(|s| !s.is_empty()).collect();
        if parts.len() == 3 && parts[0].len() == 4 && parts[1].len() == 2 && parts[2].len() == 2 {
            if let (Ok(year), Ok(month_num), Ok(day)) = (
                parts[0].parse::<i32>(),
                parts[1].parse::<u8>(),
                parts[2].parse::<u8>(),
            ) {
                if let Some(month) = month_num
                    .checked_sub(1)
                    .and_then(|i| usize::from(i).checked_sub(0))
                    .and_then(|i| MONTH_WORDS.get(i))
                    .and_then(|word| month_of(word))
                {
                    let (hour, minute) =
                        clock_after(rest.trim_start().get(digits.len()..).unwrap_or(""))
                            .unwrap_or((0, 0));
                    if let (Ok(date), true) = (
                        time::Date::from_calendar_date(year, month, day),
                        (2020..=2100).contains(&year),
                    ) {
                        if let Ok(target) = date.with_hms(hour, minute, 0) {
                            let millis = (target.assume_utc() - now).whole_milliseconds();
                            if millis > 0 && millis <= 90 * 86_400_000 {
                                return u64::try_from(millis).ok();
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn month_of(word: &str) -> Option<time::Month> {
    use time::Month;
    Some(match word {
        "jan" | "january" => Month::January,
        "feb" | "february" => Month::February,
        "mar" | "march" => Month::March,
        "apr" | "april" => Month::April,
        "may" => Month::May,
        "jun" | "june" => Month::June,
        "jul" | "july" => Month::July,
        "aug" | "august" => Month::August,
        "sep" | "sept" | "september" => Month::September,
        "oct" | "october" => Month::October,
        "nov" | "november" => Month::November,
        "dec" | "december" => Month::December,
        _ => return None,
    })
}

fn clock_after(rest: &str) -> Option<(u8, u8)> {
    let rest = rest.trim_start();
    let rest = rest.strip_prefix("at ").unwrap_or(rest).trim_start();
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() && i < 8 {
        if bytes[i].is_ascii_digit() {
            let hour_digits = bytes[i..].iter().take_while(|b| b.is_ascii_digit()).count();
            if hour_digits <= 2 && bytes.get(i + hour_digits) == Some(&b':') {
                let minute_at = i + hour_digits + 1;
                let minute_digits = bytes[minute_at..]
                    .iter()
                    .take_while(|b| b.is_ascii_digit())
                    .count();
                if minute_digits == 2 {
                    let hour: u8 = rest[i..i + hour_digits].parse().ok()?;
                    let minute: u8 = rest[minute_at..minute_at + 2].parse().ok()?;
                    return (hour < 24 && minute < 60).then_some((hour, minute));
                }
            }
            i += hour_digits;
            continue;
        }
        if !bytes[i].is_ascii_whitespace() {
            return None;
        }
        i += 1;
    }
    None
}

fn duration_after(rest: &str) -> Option<u64> {
    let mut total: u64 = 0;
    let mut found = false;
    let mut rest = rest.trim_start_matches([' ', '(', ':']);
    loop {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            break;
        }
        let Ok(amount) = rest[..digits].parse::<u64>() else {
            break;
        };
        rest = rest[digits..].trim_start_matches(' ');
        let letters = rest.bytes().take_while(u8::is_ascii_alphabetic).count();
        let unit = &rest[..letters];
        if unit.starts_with("mo") {
            break;
        }
        let per_unit = if unit.starts_with("ms") || unit.starts_with("milli") {
            1
        } else {
            match unit.as_bytes().first() {
                Some(b's') => 1_000,
                Some(b'm') => 60_000,
                Some(b'h') => 3_600_000,
                Some(b'd') => 86_400_000,
                _ => break,
            }
        };
        rest = &rest[letters..];
        total = total.saturating_add(amount.saturating_mul(per_unit));
        found = true;
        if total >= 86_400_000 {
            break;
        }
        let next = rest.trim_start_matches([' ', ',', 'a', 'n', 'd']);
        if !next.starts_with(|c: char| c.is_ascii_digit()) {
            break;
        }
        rest = next;
    }
    found.then(|| total.min(86_400_000)).filter(|ms| *ms > 0)
}

#[derive(Debug, Clone)]
struct AutoStartHold {
    deadline: std::time::Instant,
    next_wait: Duration,
}

const MODAL_NO_SUCH_FUNCTION: &str = "invalid function call";

fn is_modal_no_such_function(body: Option<&[u8]>) -> bool {
    body.is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(MODAL_NO_SUCH_FUNCTION))
}

fn dial_is_down(sent: &Result<crate::upstream::UpstreamResponse, UpstreamError>) -> bool {
    match sent {
        Err(
            UpstreamError::Connect(_)
            | UpstreamError::ConnectTimeout(_)
            | UpstreamError::HeadersTimeout(_)
            | UpstreamError::TtfbTimeout(_),
        ) => true,
        Ok(resp) => {
            resp.status == StatusCode::BAD_GATEWAY
                || resp.status == StatusCode::SERVICE_UNAVAILABLE
                || resp.status == StatusCode::SEE_OTHER
                || (resp.status == StatusCode::NOT_FOUND
                    && is_modal_no_such_function(
                        resp.body.first_frame_bytes().map(|b| b.as_ref()),
                    ))
        }
        _ => false,
    }
}

fn is_rental_endpoint(provider: &mr_core::snapshot::ProviderPlan, dialect: Dialect) -> bool {
    dialect == Dialect::ModalVllm || provider.rental
}

fn classify_status(status: StatusCode, modal_cold_start: bool) -> select::CooldownReason {
    match status.as_u16() {
        401 | 403 => select::CooldownReason::AuthFailed,
        402 => select::CooldownReason::QuotaExhausted,
        429 => select::CooldownReason::RateLimited,
        400 | 404 | 405 | 413 | 415 | 422 | 501 => select::CooldownReason::InvalidRequest,
        503 if modal_cold_start => select::CooldownReason::ColdStart,
        _ => select::CooldownReason::Backoff,
    }
}

pub(crate) fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    Some(secs.min(86_400).saturating_mul(1000))
}

pub(crate) fn stated_reset_delay_secs(raw: u64) -> u64 {
    const DELAY_MS_FLOOR: u64 = 100_000_000;
    let secs = if raw >= DELAY_MS_FLOOR {
        raw / 1000
    } else {
        raw
    };
    secs.min(86_400)
}

pub(crate) fn stated_reset_instant_secs(raw: u64) -> u64 {
    const INSTANT_MS_FLOOR: u64 = 100_000_000_000;
    if raw >= INSTANT_MS_FLOOR {
        raw / 1000
    } else {
        raw
    }
}

pub(crate) fn unit_duration_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let mut total_ms: f64 = 0.0;
    let mut rest = text;
    let mut found = false;
    while !rest.is_empty() {
        let num_len = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        if num_len == 0 {
            return None;
        }
        let amount: f64 = rest[..num_len].parse().ok()?;
        rest = &rest[num_len..];
        let unit_len = rest
            .find(|c: char| !c.is_ascii_alphabetic() && c != '\u{00b5}')
            .unwrap_or(rest.len());
        if unit_len == 0 {
            return None;
        }
        let unit = rest[..unit_len].to_ascii_lowercase();
        rest = &rest[unit_len..];
        let per_unit: f64 = match unit.as_str() {
            "ns" => 1e-6,
            "us" | "\u{00b5}s" => 1e-3,
            "ms" => 1.0,
            "s" => 1_000.0,
            "m" => 60_000.0,
            "h" => 3_600_000.0,
            "d" => 86_400_000.0,
            _ => return None,
        };
        total_ms += amount * per_unit;
        found = true;
        if total_ms >= 86_400_000.0 {
            break;
        }
        rest = rest.trim_start_matches([' ', ',']);
    }
    if !found {
        return None;
    }
    Some(total_ms.round().min(86_400_000.0) as u64)
}

pub(crate) fn reset_instant_secs_from_rfc3339(text: &str) -> Option<u64> {
    let parsed =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    let delta = parsed - time::OffsetDateTime::now_utc();
    if delta.is_negative() {
        return None;
    }
    let millis = u64::try_from(delta.whole_milliseconds()).unwrap_or(u64::MAX);
    Some(millis.div_ceil(1_000).clamp(1, 86_400))
}

pub(crate) fn collect_reset_candidates(value: &serde_json::Value, depth: u8, out: &mut Vec<u64>) {
    const MAX_DEPTH: u8 = 4;
    if depth > MAX_DEPTH {
        return;
    }
    match value {
        serde_json::Value::Object(map) => {
            for (key, inner) in map {
                let lower = key.to_ascii_lowercase();
                let now = || {
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0)
                };
                if let Some(text) = inner.as_str() {
                    if lower.contains("retrydelay")
                        || lower.contains("retry_delay")
                        || lower.contains("resetdelay")
                        || lower.contains("reset_delay")
                    {
                        if let Some(ms) = unit_duration_ms(text) {
                            out.push(ms.div_ceil(1000).max(1));
                            continue;
                        }
                    }
                    if lower.contains("resettimestamp")
                        || lower.contains("reset_timestamp")
                        || lower.contains("resettime")
                        || lower.contains("reset_time")
                    {
                        if let Some(delay) = reset_instant_secs_from_rfc3339(text) {
                            out.push(delay.min(86_400));
                            continue;
                        }
                    }
                }
                match inner.as_u64() {
                    Some(raw)
                        if lower.contains("resets_in_seconds")
                            || lower.contains("reset_after_seconds")
                            || lower.contains("retry_after_seconds") =>
                    {
                        let _ = now();
                        out.push(stated_reset_delay_secs(raw));
                    }
                    Some(raw) if lower.contains("resets_at") => {
                        if let Some(delay) = stated_reset_instant_secs(raw).checked_sub(now()) {
                            out.push(delay.min(86_400));
                        }
                    }
                    _ => collect_reset_candidates(inner, depth + 1, out),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_reset_candidates(item, depth + 1, out);
            }
        }
        _ => {}
    }
}

fn route_override_for<'a>(
    provider: &'a mr_core::snapshot::ProviderPlan,
    route: RouteKind,
    request_path: &str,
) -> Option<&'a String> {
    if provider.route_overrides.is_empty() {
        return None;
    }
    let canonical = route.as_config_key();
    let found = provider.route_overrides.get(canonical);
    if let Some(legacy) = provider
        .route_overrides
        .keys()
        .find(|key| key.starts_with('/'))
    {
        tracing::warn!(
            provider = %provider.id,
            route = canonical,
            key = %legacy,
            request_path,
            "a route_overrides key is a raw request path; the override is keyed by the route's \
             configuration spelling instead"
        );
    }
    found
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpstreamPath<'a> {
    Dialect(&'a str),
    Operator(&'a str),
}

fn upstream_path<'a>(
    dialect: Dialect,
    route: RouteKind,
    dialect_path: Option<&'a str>,
    operator_path: Option<&'a String>,
) -> UpstreamPath<'a> {
    if dialect == Dialect::Copilot {
        return UpstreamPath::Dialect(dialect_path.unwrap_or_else(|| default_path(dialect, route)));
    }
    if let Some(path) = operator_path {
        return UpstreamPath::Operator(path);
    }
    if route != RouteKind::CountTokens {
        if let Some(path) = dialect_path {
            return UpstreamPath::Dialect(path);
        }
    }
    UpstreamPath::Dialect(default_path(dialect, route))
}

fn dialect_version(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::OpenAi | Dialect::MistralVibeApi => Some("v1"),

        Dialect::Anthropic => Some("v1"),
        Dialect::Zcode => Some("v1"),
        Dialect::Freecode => None,
        Dialect::Google => Some("v1beta"),
        Dialect::GoogleAiStudio => Some("v1beta"),
        Dialect::Antigravity => Some("v1internal"),
        Dialect::Codex => None,
        Dialect::Copilot => None,
        Dialect::CommandCodeGo => None,
        Dialect::ModalVllm => None,
        Dialect::Freebuff => None,
        Dialect::Cursor => None,
        Dialect::ClaudeCli => Some("v1"),
    }
}

pub(crate) fn is_version_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some('v')) && chars.next().is_some_and(|c| c.is_ascii_digit())
}

pub(crate) fn is_pure_version_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some('v'))
        && chars.next().is_some_and(|c| c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

pub(crate) fn base_version_segment(base: &str) -> Option<&str> {
    let base = base.split('?').next().unwrap_or(base);
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    let path = after_scheme
        .find('/')
        .map(|index| &after_scheme[index + 1..])?;
    path.split('/').rfind(|segment| is_version_segment(segment))
}

fn build_url(step: &StepPlan, path: UpstreamPath<'_>) -> Option<String> {
    let base = step.base_url.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let (raw, is_operator) = match path {
        UpstreamPath::Dialect(p) => (p, false),
        UpstreamPath::Operator(p) => (p, true),
    };
    let mut segments: Vec<&str> = raw
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let base_version = base_version_segment(base);

    if let Some(version) = base_version {
        let droppable = if is_operator {
            segments.first().is_some_and(|segment| *segment == version)
        } else {
            segments
                .first()
                .is_some_and(|segment| is_pure_version_segment(segment))
        };
        if droppable && segments.len() > 1 {
            segments.remove(0);
        }
    }
    if !is_operator && base_version.is_none() {
        if let Some(version) = dialect_version(step.dialect) {
            let already_versioned = segments.first().is_some_and(|s| is_version_segment(s));
            if !already_versioned {
                segments.insert(0, version);
            }
        }
    }
    if segments.is_empty() {
        return Some(base.to_string());
    }
    Some(format!("{base}/{}", segments.join("/")))
}

fn default_path(dialect: Dialect, route: RouteKind) -> &'static str {
    match dialect {
        Dialect::OpenAi | Dialect::MistralVibeApi => match route {
            RouteKind::ChatCompletions => "/v1/chat/completions",
            RouteKind::Responses => "/v1/responses",
            RouteKind::Embeddings => "/v1/embeddings",
            RouteKind::AudioTranscription => "/v1/audio/transcriptions",
            RouteKind::AudioSpeech => "/v1/audio/speech",
            RouteKind::ImagesGenerations => "/v1/images/generations",
            RouteKind::Models => "/v1/models",
            RouteKind::AudioTranslation => "/v1/audio/translations",
            RouteKind::ImagesEdits => "/v1/images/edits",
            RouteKind::ImagesVariations => "/v1/images/variations",
            RouteKind::Moderations => "/v1/moderations",
            RouteKind::VideoCreate => "/v1/videos",
            RouteKind::VideoRetrieve | RouteKind::VideoContent => "/v1/videos",
            RouteKind::RealtimeClientSecrets => "/v1/realtime/client_secrets",
            RouteKind::RealtimeCalls => "/v1/realtime/calls",
            RouteKind::Search => "/v1/search",
            RouteKind::Ocr => "/v1/ocr",
            RouteKind::VoiceList => "/v1/audio/voices",
            RouteKind::Messages | RouteKind::CountTokens => "/v1/chat/completions",
        },
        Dialect::Anthropic => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            _ => "/v1/messages",
        },
        Dialect::Zcode => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            _ => "/v1/messages",
        },
        Dialect::ClaudeCli => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            _ => "/v1/messages",
        },
        Dialect::Freecode => match route {
            RouteKind::CountTokens => "/messages/count_tokens",
            _ => "/messages",
        },
        Dialect::Google => "/v1beta/models:generateContent",
        Dialect::GoogleAiStudio => "/v1beta/models:generateContent",
        Dialect::Antigravity => "/v1internal:generateContent",
        Dialect::Codex => "/responses",
        Dialect::Copilot => match route {
            RouteKind::Responses => "/responses",
            RouteKind::Embeddings => "/embeddings",
            RouteKind::Models => "/models",
            _ => "/chat/completions",
        },
        Dialect::CommandCodeGo => "/alpha/generate",
        Dialect::ModalVllm => "/v1/chat/completions",
        Dialect::Freebuff => "/chat/completions",
        Dialect::Cursor => "/agent.v1.AgentService/Run",
    }
}

fn zcode_attribution_headers(headers: &mut HeaderMap, session_id: Option<&str>) {
    use mr_dialects::zcode as zc;

    headers
        .entry(zc::ANTHROPIC_VERSION_HEADER)
        .or_insert(HeaderValue::from_static(zc::ANTHROPIC_VERSION));

    let fresh = uuid::Uuid::new_v4().to_string();
    if let Ok(value) = HeaderValue::from_str(&fresh) {
        headers.insert(zc::REQUEST_ID_HEADER, value.clone());
        headers.insert(zc::TRACE_ID_HEADER, value);
    }
    headers.insert(
        zc::SESSION_TYPE_HEADER,
        HeaderValue::from_static(zc::SESSION_TYPE_MAIN),
    );
    let session = session_id.and_then(zcode_session_id).unwrap_or(&fresh);
    if let Ok(value) = HeaderValue::from_str(session) {
        headers.insert(zc::SESSION_ID_HEADER, value);
    }
}

fn zcode_session_id(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let trimmed = trimmed
        .strip_prefix("subagent_agent_")
        .or_else(|| trimmed.strip_prefix("sess_"))
        .unwrap_or(trimmed);
    (!trimmed.is_empty()
        && trimmed.len() <= 128
        && trimmed.bytes().all(|b| (0x20..=0x7e).contains(&b)))
    .then_some(trimmed)
}

#[allow(clippy::too_many_arguments)]
fn upstream_headers(
    provider: &mr_core::snapshot::ProviderPlan,
    step: &StepPlan,
    credential: Option<&str>,
    client_headers: &HeaderMap,
    head: &RequestHead,
    force_stream: bool,
    translated_content_type: Option<&'static str>,
    oauth_headers: &[(HeaderName, HeaderValue)],
) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(provider.headers.len() + 3);
    for (name, value) in &provider.headers {
        let (Ok(n), Ok(v)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) else {
            tracing::warn!(header = %name, "skipping an invalid provider header");
            continue;
        };
        map.insert(n, v);
    }

    if let mr_core::dialect::AuthKind::OAuth { platform } = &step.auth {
        if let Some(oauth) = oauth_platform(platform) {
            for (name, value) in oauth.fingerprint_headers() {
                let (Ok(n), Ok(v)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(value),
                ) else {
                    continue;
                };
                map.entry(n).or_insert(v);
            }
        }
    }

    apply_auth(&mut map, &step.auth, credential);
    for (name, value) in oauth_headers {
        map.insert(name.clone(), value.clone());
    }

    match translated_content_type {
        Some(ct) => {
            map.insert("content-type", HeaderValue::from_static(ct));
        }
        None => {
            if let Some(ct) = client_headers.get("content-type") {
                map.insert("content-type", ct.clone());
            }
        }
    }

    if head.wants_stream() || force_stream {
        map.insert("accept", HeaderValue::from_static("text/event-stream"));
    }

    if step.dialect == Dialect::CommandCodeGo {
        map.insert(
            "x-command-code-version",
            HeaderValue::from_static(mr_dialects::commandcode::COMMAND_CODE_VERSION),
        );
        map.insert(
            "x-cli-environment",
            HeaderValue::from_static(mr_dialects::commandcode::CLI_ENVIRONMENT),
        );
    }

    if step.dialect == Dialect::Zcode {
        zcode_attribution_headers(&mut map, client_session_hint(client_headers));
    }

    if step.dialect == Dialect::Freecode {
        for legacy in mr_core::oauth::freecode::STRIP_LEGACY_PROVIDER_HEADERS {
            map.remove(legacy);
        }
        for (name, value) in
            mr_core::oauth::freecode::inference_headers(&step.model, client_headers)
        {
            map.insert(name, value);
        }
    }

    if step.dialect == Dialect::MistralVibeApi {
        map.insert(
            "user-agent",
            HeaderValue::from_static(mr_core::published::mistral::USER_AGENT),
        );
    }

    if step.dialect == Dialect::ClaudeCli {
        map.entry("anthropic-version")
            .or_insert(HeaderValue::from_static(
                mr_core::published::claude::ANTHROPIC_VERSION,
            ));
        map.entry("anthropic-beta")
            .or_insert(HeaderValue::from_static(
                mr_core::published::claude::ANTHROPIC_BETA,
            ));
        map.entry(mr_core::published::claude::APP_HEADER)
            .or_insert(HeaderValue::from_static(mr_core::published::claude::APP));
        if !map.contains_key("user-agent") {
            match HeaderValue::from_str(&mr_dialects::claudecli::user_agent()) {
                Ok(value) => {
                    map.insert("user-agent", value);
                }
                Err(_) => {
                    tracing::warn!("the Claude Code user agent is not a valid header");
                }
            }
        }
    }

    if step.dialect == Dialect::Antigravity {
        if let Some(rewritten) = map
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            .and_then(mr_core::quota::antigravity::user_agent_with_current_ide_version)
        {
            match HeaderValue::from_str(&rewritten) {
                Ok(value) => {
                    map.insert("user-agent", value);
                }
                Err(_) => {
                    tracing::warn!("the resolved Antigravity user agent is not a valid header");
                }
            }
        }
    }

    map
}

fn route_kind_for(path: &str) -> RouteKind {
    match path {
        "/v1/chat/completions" => return RouteKind::ChatCompletions,
        "/v1/responses" => return RouteKind::Responses,
        "/v1/embeddings" => return RouteKind::Embeddings,
        "/v1/audio/transcriptions" => return RouteKind::AudioTranscription,
        "/v1/audio/translations" => return RouteKind::AudioTranslation,
        "/v1/audio/speech" => return RouteKind::AudioSpeech,
        "/v1/images/generations" => return RouteKind::ImagesGenerations,
        "/v1/images/edits" => return RouteKind::ImagesEdits,
        "/v1/images/variations" => return RouteKind::ImagesVariations,
        "/v1/moderations" => return RouteKind::Moderations,
        "/v1/models" => return RouteKind::Models,
        "/v1/messages" => return RouteKind::Messages,
        "/v1/messages/count_tokens" => return RouteKind::CountTokens,
        "/v1/videos" => return RouteKind::VideoCreate,
        "/v1/realtime/client_secrets" => return RouteKind::RealtimeClientSecrets,
        "/v1/realtime/calls" => return RouteKind::RealtimeCalls,
        "/v1/search" => return RouteKind::Search,
        "/v1/ocr" => return RouteKind::Ocr,
        "/v1/audio/voices" => return RouteKind::VoiceList,
        _ => {}
    }

    if let Some(rest) = path.strip_prefix("/v1/videos/") {
        let rest = rest.trim_end_matches('/');
        if !rest.is_empty() {
            return match rest.strip_suffix("/content") {
                Some(id) if !id.is_empty() && !id.contains('/') => RouteKind::VideoContent,
                _ => RouteKind::VideoRetrieve,
            };
        }
    }

    RouteKind::ChatCompletions
}

pub(crate) fn apply_auth(headers: &mut HeaderMap, auth: &AuthKind, credential: Option<&str>) -> bool {
    let Some(secret) = credential else {
        return false;
    };

    if matches!(auth, AuthKind::Modal) {
        let Some((key, token_secret)) = secret.split_once('.') else {
            tracing::warn!(
                "could not build a Modal auth header; the credential must be TokenId.TokenSecret"
            );
            return false;
        };
        return match (
            HeaderValue::from_str(key),
            HeaderValue::from_str(token_secret),
        ) {
            (Ok(key), Ok(token_secret)) => {
                headers.insert("modal-key", key);
                headers.insert("modal-secret", token_secret);
                true
            }
            _ => {
                tracing::warn!(
                    "could not build a Modal auth header; the credential contains invalid header bytes"
                );
                false
            }
        };
    }

    let (name, value) = match auth {
        AuthKind::Bearer | AuthKind::OAuth { .. } => {
            ("authorization".to_owned(), format!("Bearer {secret}"))
        }
        AuthKind::ApiKeyHeader { header } => (header.to_ascii_lowercase(), secret.to_owned()),
        AuthKind::Header { name, prefix } => {
            let value = if prefix.is_empty() {
                secret.to_owned()
            } else {
                format!("{prefix}{secret}")
            };
            (name.to_ascii_lowercase(), value)
        }
        AuthKind::Modal => unreachable!(),
        AuthKind::QueryParam { .. } => {
            tracing::warn!(
                "query-parameter authentication is not applied; the credential will be missing"
            );
            return false;
        }
    };

    match (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(&value),
    ) {
        (Ok(n), Ok(v)) => {
            headers.insert(n, v);
            true
        }
        _ => {
            tracing::warn!("could not build an auth header; the credential will be missing");
            false
        }
    }
}

fn wrap_usage_taps(
    body: crate::upstream::Body,
    ticket: Option<&Arc<crate::quota::QuotaTicket>>,
    spend: Option<&Arc<crate::account_spend::AccountSpendTicket>>,
) -> http_body_util::combinators::UnsyncBoxBody<Bytes, hyper::Error> {
    use http_body_util::combinators::UnsyncBoxBody;
    if ticket.is_none() && spend.is_none() {
        return UnsyncBoxBody::new(body);
    }
    UnsyncBoxBody::new(crate::usage_tap::ObservedBody::new(
        body,
        (ticket.cloned(), spend.cloned()),
    ))
}

async fn build_client_response(
    ctx: TranslateCtx<'_>,
    translated: bool,
    hide_stream_usage: bool,
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    spend_ticket: Option<std::sync::Arc<crate::account_spend::AccountSpendTicket>>,
) -> Result<Response, String> {
    let normalize_openai = ctx.client_dialect == Dialect::OpenAi
        && matches!(
            ctx.upstream_dialect,
            Dialect::OpenAi | Dialect::MistralVibeApi
        )
        && ctx.route == RouteKind::ChatCompletions;
    let hide_stream_usage = hide_stream_usage && ctx.client_streaming && !translated;
    if !translated && !normalize_openai && !hide_stream_usage {
        return Ok(build_response_with_spend(upstream, ticket, spend_ticket));
    }

    let tapped = wrap_usage_taps(upstream.body, ticket.as_ref(), spend_ticket.as_ref());
    let body = if !ctx.client_streaming {
        let raw = tapped
            .collect()
            .await
            .map_err(|error| {
                tracing::warn!(%error, "the upstream body did not finish");
                format!("the upstream body did not finish: {error}")
            })?
            .to_bytes();
        let output = if translated {
            mr_dialects::translate_response_body(&ctx, &raw).unwrap_or_else(|error| {
                tracing::warn!(%error, "could not translate the upstream response");
                raw
            })
        } else {
            mr_dialects::normalize_openai_content(&raw).unwrap_or(raw)
        };
        AxumBody::from(output)
    } else if translated {
        let mut state = mr_dialects::StreamState::default();
        let model = ctx.upstream_model.to_owned();
        let TranslateCtx {
            route,
            client_dialect,
            upstream_dialect,
            client_streaming,
            ..
        } = ctx;
        map_response_stream(tapped, move |pending, chunk, failed| {
            let ctx = TranslateCtx {
                route,
                client_dialect,
                upstream_dialect,
                upstream_model: &model,
                client_streaming,
                session_id: None,
            };
            match chunk {
                Some(chunk) => translate_stream_chunk(&ctx, &mut state, pending, &chunk),
                None => flush_stream_chunk(&ctx, &mut state, pending, failed),
            }
        })
    } else if hide_stream_usage {
        let mut filter = StreamUsageFilter::default();
        map_response_stream(tapped, move |pending, chunk, failed| {
            let chunks = match chunk {
                Some(chunk) => filter.push(&chunk),
                None if !failed => filter.finish().into_iter().collect(),
                None => Vec::new(),
            };
            if normalize_openai {
                chunks
                    .into_iter()
                    .flat_map(|chunk| normalize_stream_chunk(pending, &chunk))
                    .map(Ok)
                    .collect()
            } else {
                chunks.into_iter().map(Ok).collect()
            }
        })
    } else {
        map_response_stream(tapped, |pending, chunk, _| {
            chunk.map_or_else(Vec::new, |chunk| {
                normalize_stream_chunk(pending, &chunk)
                    .into_iter()
                    .map(Ok)
                    .collect()
            })
        })
    };

    let mut response = Response::new(body);
    *response.status_mut() = upstream.status;
    copy_non_hop_headers(&mut response, &upstream.headers);
    if translated || normalize_openai {
        let content_type = if ctx.client_streaming {
            "text/event-stream; charset=utf-8"
        } else {
            "application/json; charset=utf-8"
        };
        response
            .headers_mut()
            .insert("content-type", HeaderValue::from_static(content_type));
    }
    Ok(response)
}

#[derive(Default)]
struct StreamUsageFilter {
    framer: mr_dialects::sse::Framer,
    oversized: bool,
}

const STREAM_USAGE_FRAME_BYTES: usize = 64 * 1024;

impl StreamUsageFilter {
    fn push(&mut self, chunk: &[u8]) -> Vec<Bytes> {
        let mut output = Vec::new();
        for slice in chunk.chunks(STREAM_USAGE_FRAME_BYTES) {
            self.framer.push(slice);
            while let Some((frame, raw)) = self.framer.next_raw() {
                if std::mem::take(&mut self.oversized) || !is_stream_usage_only(&frame) {
                    output.push(raw);
                }
            }
            if self.framer.pending().len() >= STREAM_USAGE_FRAME_BYTES {
                let pending = self.framer.pending();
                let split = pending.len() - 2;
                output.push(Bytes::copy_from_slice(&pending[..split]));
                let mut next = mr_dialects::sse::Framer::default();
                next.push(&pending[split..]);
                self.framer = next;
                self.oversized = true;
            }
        }
        output
    }

    fn finish(&mut self) -> Option<Bytes> {
        let raw = self.framer.pending();
        if raw.is_empty() {
            return None;
        }
        let frame = mr_dialects::sse::parse_frame(&String::from_utf8_lossy(raw));
        (self.oversized || !is_stream_usage_only(&frame)).then(|| Bytes::copy_from_slice(raw))
    }
}

fn is_stream_usage_only(frame: &mr_dialects::sse::Frame) -> bool {
    if !matches!(frame.event.as_deref(), None | Some("message")) {
        return false;
    }
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&frame.data) else {
        return false;
    };
    payload
        .get("choices")
        .and_then(|v| v.as_array())
        .is_some_and(Vec::is_empty)
        && payload
            .get("usage")
            .is_some_and(serde_json::Value::is_object)
        && payload.get("error").is_none()
}

fn map_response_stream(
    body: http_body_util::combinators::UnsyncBoxBody<Bytes, hyper::Error>,
    mut map: impl FnMut(&mut Vec<u8>, Option<Bytes>, bool) -> Vec<Result<Bytes, hyper::Error>>
        + Send
        + 'static,
) -> AxumBody {
    let chunks = BodyStream::new(body)
        .map(Some)
        .chain(futures_util::stream::once(std::future::ready(None)))
        .scan((Vec::new(), false), move |(pending, failed), frame| {
            let output = match frame {
                Some(Ok(frame)) => frame
                    .into_data()
                    .ok()
                    .map_or_else(Vec::new, |chunk| map(pending, Some(chunk), *failed)),
                Some(Err(error)) => {
                    *failed = true;
                    vec![Err(error)]
                }
                None => map(pending, None, *failed),
            };
            std::future::ready(Some(output))
        })
        .flat_map(|chunks| {
            futures_util::stream::iter(
                chunks
                    .into_iter()
                    .map(|chunk| chunk.map(http_body::Frame::data)),
            )
        });
    AxumBody::new(StreamBody::new(chunks))
}

fn translate_stream_chunk(
    ctx: &TranslateCtx<'_>,
    stream: &mut mr_dialects::StreamState,
    pending: &mut Vec<u8>,
    chunk: &Bytes,
) -> Vec<Result<Bytes, hyper::Error>> {
    pending.extend_from_slice(chunk);

    let pass_through = ctx.upstream_dialect == ctx.client_dialect;

    let mut out = Vec::new();
    let end = memchr::memrchr(b'\n', pending).map_or(0, |index| index + 1);
    for line in pending[..end].split_inclusive(|&byte| byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if pass_through {
                out.push(Ok(Bytes::from_static(b"\n")));
            }
            continue;
        }
        let data = trimmed
            .strip_prefix("data: ")
            .or_else(|| trimmed.strip_prefix("data:"))
            .or_else(|| {
                (ctx.upstream_dialect == Dialect::CommandCodeGo && trimmed.starts_with('{'))
                    .then_some(trimmed)
            });
        match data {
            Some(data) => match mr_dialects::translate_sse_data_for(ctx, data, stream) {
                Ok(lines) => {
                    for line in lines {
                        if !line.is_empty() {
                            out.push(Ok(translated_frame(&line)));
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not translate an event-stream frame");
                }
            },
            None if ctx.upstream_dialect == Dialect::CommandCodeGo => {}
            None if trimmed.starts_with(':') => out.push(Ok(Bytes::from(format!("{trimmed}\n")))),
            None if pass_through => out.push(Ok(Bytes::from(format!("{trimmed}\n")))),
            None => {}
        }
    }
    pending.drain(..end);
    out
}

fn flush_stream_chunk(
    ctx: &TranslateCtx<'_>,
    stream: &mut mr_dialects::StreamState,
    pending: &mut Vec<u8>,
    upstream_failed: bool,
) -> Vec<Result<Bytes, hyper::Error>> {
    let mut out = Vec::new();
    if !pending.is_empty() {
        let mut tail = std::mem::take(pending);
        tail.push(b'\n');
        out.extend(translate_stream_chunk(
            ctx,
            stream,
            pending,
            &Bytes::from(tail),
        ));
    }
    match stream.finish(ctx, upstream_failed) {
        Ok(lines) => {
            for line in lines {
                if !line.is_empty() {
                    out.push(Ok(translated_frame(&line)));
                }
            }
        }
        Err(e) => tracing::warn!(error = %e, "could not close the translated stream"),
    }
    out
}

fn translated_frame(line: &str) -> Bytes {
    if line.ends_with("\n\n") {
        return Bytes::from(line.to_owned());
    }
    let mut frame = String::with_capacity(line.len() + 8);
    if !line.starts_with("data:")
        && !line.starts_with("event:")
        && !line.starts_with(':')
        && !line.starts_with("id:")
    {
        frame.push_str("data: ");
    }
    frame.push_str(line);
    if !frame.ends_with('\n') {
        frame.push('\n');
    }
    frame.push('\n');
    Bytes::from(frame)
}

const HOP_BY_HOP: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
];

fn copy_non_hop_headers(response: &mut Response, headers: &HeaderMap) {
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
}

fn live_now_ms() -> u64 {
    mr_core::ids::now_millis().max(0) as u64
}

fn step_can_serve(app: &AppState, table: &RouteTable, step: &StepPlan, now_ms: u64) -> bool {
    let health = app.health.view();
    let Some(provider) = table.snapshot.providers().get(step.provider_index as usize) else {
        return false;
    };
    select::step_has_usable_account_if(provider, &health, now_ms, step, |account| {
        crate::account_spend::exhaustion_for(&app.store, account, Some(&step.model), now_ms)
            .is_none()
            && crate::account_spend::model_spent_until(
                &app.store,
                provider.id.as_str(),
                account,
                &step.model,
                now_ms,
            )
            .is_none()
    })
}

fn build_response(
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
) -> Response {
    build_response_with_spend(upstream, ticket, None)
}

fn normalize_stream_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<Bytes> {
    pending.extend_from_slice(chunk);
    let end = memchr::memrchr(b'\n', pending).map_or(0, |index| index + 1);
    let mut out = Vec::new();
    for line in pending[..end].split_inclusive(|&byte| byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        let changed = trimmed
            .strip_prefix("data: ")
            .or_else(|| trimmed.strip_prefix("data:"))
            .and_then(|payload| mr_dialects::normalize_openai_content(payload.as_bytes()));
        out.push(match changed {
            Some(normalized) => {
                let mut frame = Vec::with_capacity(normalized.len() + 7);
                frame.extend_from_slice(b"data: ");
                frame.extend_from_slice(&normalized);
                frame.push(b'\n');
                Bytes::from(frame)
            }
            None => Bytes::copy_from_slice(line),
        });
    }
    pending.drain(..end);
    out
}

fn build_response_with_spend(
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    spend_ticket: Option<std::sync::Arc<crate::account_spend::AccountSpendTicket>>,
) -> Response {
    let status = upstream.status;
    let mut response = Response::new(AxumBody::new(wrap_usage_taps(
        upstream.body,
        ticket.as_ref(),
        spend_ticket.as_ref(),
    )));
    *response.status_mut() = status;

    copy_non_hop_headers(&mut response, &upstream.headers);

    response
}

fn clamp_generation_caps(body: Bytes, ceiling: Option<u32>) -> Bytes {
    let Some(ceiling) = ceiling.filter(|ceiling| *ceiling > 0) else {
        return body;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let mut changed = false;
    for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        let Some(current) = value.get(field).and_then(serde_json::Value::as_u64) else {
            continue;
        };
        if current > u64::from(ceiling) {
            value[field] = serde_json::json!(ceiling);
            changed = true;
        }
    }
    for path in [
        ["generationConfig"].as_slice(),
        ["request", "generationConfig"].as_slice(),
    ] {
        let Some(generation) = nested_object_mut(&mut value, path) else {
            continue;
        };
        let current = generation
            .get("maxOutputTokens")
            .and_then(serde_json::Value::as_u64);
        if current.is_some_and(|current| current > u64::from(ceiling)) {
            generation["maxOutputTokens"] = serde_json::json!(ceiling);
            changed = true;
        }
    }
    if let Some(budget) = value
        .get("thinking")
        .and_then(serde_json::Value::as_object)
        .filter(|t| t.get("type").and_then(serde_json::Value::as_str) == Some("enabled"))
        .and_then(|t| t.get("budget_tokens"))
        .and_then(serde_json::Value::as_u64)
    {
        let effective_cap = value
            .get("max_tokens")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(u64::from(ceiling));
        if budget >= effective_cap {
            let headroom =
                u64::from(mr_core::snapshot::THINKING_HEADROOM_TOKENS).min(effective_cap / 2);
            let fitted = effective_cap.saturating_sub(headroom);
            if fitted >= u64::from(mr_core::snapshot::MIN_THINKING_BUDGET)
                && fitted < effective_cap
            {
                if let Some(thinking) = value
                    .get_mut("thinking")
                    .and_then(serde_json::Value::as_object_mut)
                {
                    thinking.insert("budget_tokens".into(), serde_json::json!(fitted));
                }
            } else if let Some(object) = value.as_object_mut() {
                object.remove("thinking");
            }
            changed = true;
        }
    }
    if !changed {
        return body;
    }
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

fn nested_object_mut<'a>(
    value: &'a mut serde_json::Value,
    path: &[&str],
) -> Option<&'a mut serde_json::Value> {
    match path.split_first() {
        None => Some(value),
        Some((head, rest)) => nested_object_mut(value.get_mut(*head)?, rest),
    }
}

pub(crate) fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(AxumBody::from(bytes));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
}

pub(crate) fn error_response(
    status: StatusCode,
    dialect: Dialect,
    code: &str,
    message: &str,
) -> Response {
    let body = match dialect {
        Dialect::Anthropic => serde_json::json!({
            "type": "error",
            "error": { "type": code, "message": message },
        }),
        _ => serde_json::json!({
            "error": { "message": message, "type": code, "code": code },
        }),
    };
    json_response(status, body)
}

fn quota_error(denial: &crate::quota::Denial, dialect: Dialect) -> Response {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        dialect,
        "rate_limit_error",
        &denial.message,
    );
    if let Some(ms) = denial.retry_after_ms {
        let seconds = (ms as f64 / 1000.0).ceil().max(1.0) as u64;
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert("retry-after", value);
        }
    }
    response
}

#[cfg(unix)]
pub(crate) fn tls_acceptor(
    files: &mr_core::config::TlsFiles,
) -> std::io::Result<tokio_rustls::TlsAcceptor> {
    let config = mr_core::tls::server_config(
        std::path::Path::new(&files.cert),
        std::path::Path::new(&files.key),
    )
    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

pub async fn serve(
    state: AppState,
    addr: SocketAddr,
    tls: Option<tokio_rustls::TlsAcceptor>,
) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    match tls {
        Some(acceptor) => {
            tracing::info!(%addr, "relay listening with TLS");
            serve_tls(listener, router(state), acceptor).await
        }
        None => {
            tracing::info!(%addr, "relay listening");
            axum::serve(
                listener,
                router(state).into_make_service_with_connect_info::<std::net::SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown_signal())
            .await
        }
    }
}

async fn serve_tls(
    listener: tokio::net::TcpListener,
    app: axum::Router,
    acceptor: tokio_rustls::TlsAcceptor,
) -> std::io::Result<()> {
    let mut shutdown = std::pin::pin!(shutdown_signal());
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = &mut shutdown => break,
            accepted = listener.accept() => accepted,
            Some(_) = tasks.join_next(), if !tasks.is_empty() => continue,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::debug!(error = %e, "relay accept failed");
                continue;
            }
        };
        let acceptor = acceptor.clone();
        let app = app
            .clone()
            .layer(axum::Extension(axum::extract::ConnectInfo(peer)));
        tasks.spawn(async move {
            match tokio::time::timeout(std::time::Duration::from_secs(10), acceptor.accept(stream))
                .await
            {
                Ok(Ok(tls_stream)) => {
                    let io = hyper_util::rt::TokioIo::new(tls_stream);
                    let service = hyper_util::service::TowerToHyperService::new(app);
                    let service = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, service)
                        .with_upgrades();
                    if let Err(e) = service.await {
                        tracing::debug!(%peer, error = %e, "a TLS connection ended with an error");
                    }
                }
                Ok(Err(e)) => tracing::debug!(%peer, error = %e, "a TLS handshake failed"),
                Err(_) => tracing::debug!(%peer, "a TLS handshake timed out"),
            }
        });
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    Ok(())
}

pub(crate) async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut s) => {
                s.recv().await;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not install the SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("interrupt received; draining"),
        _ = terminate => tracing::info!("termination requested; draining"),
    }
}

#[derive(Clone, Default)]
pub struct ServerBatchExecutor {
    app: Arc<OnceLock<AppState>>,
}

impl ServerBatchExecutor {
    pub fn install(&self, app: AppState) {
        if self.app.set(app).is_err() {
            tracing::error!("the batch executor was installed twice; the first state is kept");
        }
    }

    fn app(&self) -> Option<&AppState> {
        self.app.get()
    }
}

impl crate::batch::ItemExecutor for ServerBatchExecutor {
    fn plan(&self, body: &[u8]) -> Option<crate::batch::ItemPlan> {
        let app = self.app()?;
        let head = scan_request_head(body);
        let model_name = head.model_str(body)?;
        let table = Arc::clone(&*app.relay.table());
        let step = match table.snapshot.resolve(model_name) {
            Resolution::Direct { step, .. } => step,
            _ => return None,
        };
        let provider = table
            .snapshot
            .providers()
            .get(step.provider_index as usize)?;

        let admits = provider.kv_pool_tokens.is_some()
            || provider.max_concurrent.is_some()
            || (step.dialect == Dialect::ModalVllm && provider.price_per_second.is_some());
        if !admits {
            return None;
        }

        Some(crate::batch::ItemPlan {
            provider_id: step.provider_id.as_str().to_owned(),
            model: step.model.clone(),
            tokens: crate::quota::estimate_prompt_tokens(body.len()).tokens,
            limits: crate::kv_budget::KvBudgetLimits {
                pool_tokens: provider.kv_pool_tokens,
                max_context: step.context_length.map(u64::from).or(provider.max_context),
                max_concurrent: provider.max_concurrent,
            },
            price_per_second: provider.price_per_second,
        })
    }

    fn store(&self) -> Option<Arc<mr_core::store::Store>> {
        self.app().map(|app| Arc::clone(&app.store))
    }

    fn execute<'a>(&'a self, request: crate::batch::ItemRequest) -> crate::batch::ItemFuture<'a> {
        Box::pin(async move {
            let Some(app) = self.app().cloned() else {
                return crate::batch::ItemReply {
                    status: StatusCode::INTERNAL_SERVER_ERROR,
                    headers: HeaderMap::new(),
                    body: Bytes::from_static(
                        br#"{"error":{"message":"the batch lane is not wired to a relay","type":"internal_error","code":"internal_error"}}"#,
                    ),
                    cold_starts: 0,
                };
            };

            let health = Arc::clone(&app.health);
            let before = health.snapshot();
            let response =
                dispatch_batch_item(app, request.uri, request.body, request.pre_admitted).await;
            let after = health.snapshot();
            let cold_starts = after
                .iter()
                .filter(|(key, cooldown)| {
                    cooldown.reason == select::CooldownReason::ColdStart
                        && before
                            .get(*key)
                            .is_none_or(|prior| prior.reason != select::CooldownReason::ColdStart)
                })
                .count() as u32;

            let status = response.status();
            let headers = response.headers().clone();
            let body = match axum::body::to_bytes(response.into_body(), MAX_BODY_BYTES).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(error = %error, "a batch item's answer could not be read in full");
                    return crate::batch::ItemReply {
                        status: StatusCode::BAD_GATEWAY,
                        headers,
                        body: Bytes::from(
                            serde_json::json!({
                                "error": {
                                    "message": format!("the answer to a batch item could not be read: {error}"),
                                    "type": "upstream_error",
                                }
                            })
                            .to_string(),
                        ),
                        cold_starts,
                    };
                }
            };
            crate::batch::ItemReply {
                status,
                headers,
                body,
                cold_starts,
            }
        })
    }
}

pub(crate) async fn dispatch_batch_item(
    app: AppState,
    uri: Uri,
    body: Bytes,
    pre_admitted: Option<String>,
) -> Response {
    dispatch_routed(
        DispatchRequest {
            app,
            client_dialect: Dialect::OpenAi,
            method: Method::POST,
            uri,
            headers: HeaderMap::new(),
            body: AxumBody::from(body),
            pre_authorized: true,
            auth: None,
            pre_admitted,
            ticket: None,
            client_ip: None,
        },
        0,
        None,
    )
    .await
}

#[allow(clippy::result_large_err)]
pub(crate) fn authorize_request(
    app: &AppState,
    headers: &HeaderMap,
) -> Result<crate::state::AuthOutcome, Response> {
    let presented = presented_key(headers);
    let outcome = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if outcome.is_allowed() {
        Ok(outcome)
    } else {
        Err(auth_error(&outcome, Dialect::OpenAi))
    }
}

fn contains_modality_unsupported_phrase(text: &str) -> bool {
    text.contains("does not support image")
        || text.contains("does not accept image")
        || text.contains("image input is not supported")
        || text.contains("image_input is not supported")
        || text.contains("images are not supported")
        || text.contains("unsupported content type: image")
        || text.contains("unsupported modality: image")
        || text.contains("no image support")
        || text.contains("vision is not supported")
}

#[cfg(test)]
mod rate_limit_hold_tests {
    use super::{
        rate_limit_hold_ceiling_ms, select, RefusalBody, HOLD_CEILING_WITH_SIBLING_MS,
    };

    #[test]
    fn hold_ceiling_keeps_the_configured_budget_without_a_sibling() {
        assert_eq!(rate_limit_hold_ceiling_ms(120_000, false), 120_000);
        assert_eq!(rate_limit_hold_ceiling_ms(400_000, false), 400_000);
        assert_eq!(rate_limit_hold_ceiling_ms(2_000, true), 2_000);
        assert_eq!(
            rate_limit_hold_ceiling_ms(120_000, true),
            HOLD_CEILING_WITH_SIBLING_MS
        );
    }

    #[test]
    fn freecode_throttle_keeps_its_stated_wait() {
        for code in ["model_device_rate_limited", "model_rate_limited"] {
            let body = format!(
                r#"{{"type":"error","error":{{"type":"api_error","message":"You are sending requests faster than Free Code allows. Try again in 49 seconds."}},"code":"{code}"}}"#
            );
            let refusal = RefusalBody::parse(body.as_bytes()).exhausted().unwrap();
            assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
            assert_eq!(refusal.wait_ms, Some(49_000));
            assert_eq!(refusal.scope, Some(mr_core::model::CooldownScope::Account));
        }
    }

    #[test]
    fn a_spent_gemini_promotion_is_scoped_to_its_model() {
        let body = br#"{
            "type": "error",
            "error": {
                "type": "api_error",
                "message": "You have used your weekly Gemini allowance. Choose another model to keep building."
            },
            "message": "You have used your weekly Gemini allowance. Choose another model to keep building.",
            "code": "model_promo_credit_exhausted"
        }"#;
        let refusal = RefusalBody::parse(body)
            .exhausted()
            .expect("the promo refusal is recognised");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(refusal.scope, Some(mr_core::model::CooldownScope::Model));
        assert!(refusal.wait_ms.is_some());
    }
}

#[cfg(test)]
mod audit_tests {
    use super::{duration_after, forwardable_query, has_dot_segment};

    #[test]
    fn milliseconds_are_not_minutes() {
        assert_eq!(duration_after(" 20ms."), Some(20));
        assert_eq!(duration_after(" 6 milliseconds"), Some(6));
        assert_eq!(duration_after(" 2m 30s"), Some(150_000));
        assert_eq!(duration_after(" 5 minutes"), Some(300_000));
    }

    #[test]
    fn dot_segments_are_found_in_every_spelling() {
        assert!(has_dot_segment("/v1/fine_tuning/jobs/../../files"));
        assert!(has_dot_segment("/v1/videos/%2E%2e/x"));
        assert!(has_dot_segment("/v1/videos/a\\b"));
        assert!(!has_dot_segment("/v1/fine_tuning/jobs/ftjob-1.2/cancel"));
    }

    #[test]
    fn the_provider_selector_is_not_forwarded() {
        assert_eq!(forwardable_query(None), None);
        assert_eq!(forwardable_query(Some("provider=acme")), None);
        assert_eq!(
            forwardable_query(Some("limit=5&provider=acme&after=x")).as_deref(),
            Some("limit=5&after=x")
        );
    }

    #[test]
    fn merge_reasoning_preserves_explicit_disabled_thinking() {
        let mut body = serde_json::json!({
            "model": "gemini-neon",
            "max_tokens": 8192,
            "thinking": {"type": "disabled"}
        });
        let fragment = serde_json::json!({
            "thinking": {"type": "enabled", "budget_tokens": 10240}
        });
        assert!(!super::merge_reasoning(
            body.as_object_mut().unwrap(),
            &fragment
        ));
        assert_eq!(body["thinking"], serde_json::json!({"type": "disabled"}));
    }

    #[test]
    fn direct_model_level_and_translated_default_max_tokens_apply_distinct_budgets() {
        use mr_core::config::Config;
        use mr_core::dialect::{Capability, Dialect, ReasoningLevel, RouteKind};
        use mr_core::model::{ModelEntry, Provider};
        use mr_core::snapshot::{Resolution, RoutingSnapshot};

        let mut config = Config::default();
        let mut provider = Provider::new(
            "freecode",
            Dialect::Freecode,
            "https://api.freecode.sh/api/workspace/inference/v1",
        );
        provider.capabilities = vec![
            Capability::Chat,
            Capability::Messages,
            Capability::Reasoning,
        ];
        let entry: ModelEntry =
            serde_json::from_value(serde_json::json!({"id": "gemini-neon"})).unwrap();
        provider.models.push(entry);
        config.providers.push(provider);
        let snapshot = RoutingSnapshot::compile(&config).unwrap();

        let translated_base =
            br#"{"model":"gemini-neon","max_tokens":8192,"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#;

        for (requested, expected_budget, expected_min_max_tokens) in [
            ("freecode/gemini-neon-low", Some(1024u64), 8192u64),
            ("freecode/gemini-neon-medium", Some(10240), 14336),
            ("freecode/gemini-neon-high", Some(27904), 32000),
            ("freecode/gemini-neon-none", None, 8192),
        ] {
            let Resolution::Direct { step, level, .. } = snapshot.resolve(requested) else {
                panic!("expected direct resolution for {requested}");
            };
            let level_override = ReasoningLevel::from_u8(level);
            let mut body: serde_json::Value = serde_json::from_slice(translated_base).unwrap();
            let changed = super::apply_reasoning_level(
                &mut body,
                step,
                true,
                None,
                level_override,
                RouteKind::ChatCompletions,
            )
            .unwrap();
            match expected_budget {
                Some(budget) => {
                    assert!(changed, "expected reasoning fragment for {requested}");
                    assert_eq!(body["thinking"]["type"], "enabled", "{requested}");
                    assert_eq!(body["thinking"]["budget_tokens"], budget, "{requested}");
                    assert!(
                        body["max_tokens"].as_u64().unwrap() >= expected_min_max_tokens,
                        "{requested}: {:?}",
                        body["max_tokens"]
                    );
                    assert!(
                        body["max_tokens"].as_u64().unwrap() > budget,
                        "{requested}: max_tokens must exceed budget_tokens"
                    );
                }
                None => {
                    assert!(!changed, "{requested} should not inject thinking");
                }
            }
        }
    }

    #[test]
    fn clamp_generation_caps_refits_thinking_budget_under_clamped_max_tokens() {
        let raw = bytes::Bytes::from_static(
            br#"{"model":"claude","max_tokens":32000,"thinking":{"type":"enabled","budget_tokens":24576}}"#,
        );
        let clamped = super::clamp_generation_caps(raw, Some(16384));
        let body: serde_json::Value = serde_json::from_slice(&clamped).unwrap();
        assert_eq!(body["max_tokens"], 16384);
        assert_eq!(body["thinking"]["type"], "enabled");
        let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
        assert_eq!(budget, 12288);
        assert!(budget < 16384);
    }

    #[test]
    fn freecode_upstream_headers_override_stale_provider_headers_and_attach_desktop_surface() {
        use axum::http::{HeaderMap, HeaderValue};
        use mr_core::config::Config;
        use mr_core::dialect::{AuthKind, Capability, Dialect};
        use mr_core::model::{ModelEntry, Provider};
        use mr_core::oauth::freecode;
        use mr_core::snapshot::{Resolution, RoutingSnapshot};

        let mut config = Config::default();
        let mut provider = Provider::new(
            "freecode",
            Dialect::Freecode,
            "https://api.freecode.sh/api/workspace/inference/v1",
        );
        provider.auth = AuthKind::OAuth {
            platform: "freecode".into(),
        };
        provider
            .headers
            .insert("User-Agent".into(), "FreeCode/0.1.0".into());
        provider
            .headers
            .insert("x-freecode-version".into(), "0.1.0".into());
        provider
            .headers
            .insert("x-freecode-platform".into(), "darwin".into());
        provider
            .headers
            .insert("x-freecode-architecture".into(), "x64".into());
        provider.capabilities = vec![Capability::Chat, Capability::Messages];
        for id in ["free", "muse-ember"] {
            let entry: ModelEntry =
                serde_json::from_value(serde_json::json!({"id": id})).unwrap();
            provider.models.push(entry);
        }
        config.providers.push(provider);
        let snapshot = RoutingSnapshot::compile(&config).unwrap();
        let plan = snapshot
            .providers()
            .iter()
            .find(|p| p.id.as_str() == "freecode")
            .unwrap();

        let pkcs8 = ring::signature::EcdsaKeyPair::generate_pkcs8(
            &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &ring::rand::SystemRandom::new(),
        )
        .unwrap();
        let mut tokens = mr_core::oauth::TokenSet::new("tok_test_access");
        tokens.extra.insert(
            "freecode_dpop_key".into(),
            serde_json::Value::String(base64::Engine::encode(
                &base64::engine::general_purpose::URL_SAFE_NO_PAD,
                pkcs8.as_ref(),
            )),
        );
        let per_send = freecode::request_headers(
            &tokens,
            "POST",
            "https://api.freecode.sh/api/workspace/inference/v1/messages",
        )
        .unwrap();

        let head = crate::model_scan::RequestHead {
            model: None,
            model_decoded: None,
            stream: Some(true),
            n: None,
        };
        let mut client_headers = HeaderMap::new();
        client_headers.insert(
            "x-freecode-conversation",
            HeaderValue::from_static("ses_test123"),
        );

        let Resolution::Direct {
            step: free_step, ..
        } = snapshot.resolve("freecode/free")
        else {
            panic!("expected direct resolution for freecode/free");
        };
        let out = super::upstream_headers(
            plan,
            free_step,
            None,
            &client_headers,
            &head,
            false,
            Some("application/json"),
            &per_send,
        );
        assert_eq!(out.get("accept").unwrap(), "application/json");
        assert_eq!(out.get("accept-encoding").unwrap(), "identity");
        assert_eq!(out.get("content-type").unwrap(), "application/json");
        assert_eq!(out.get("authorization").unwrap(), "DPoP tok_test_access");
        assert!(out.get("dpop").is_some());
        assert_eq!(
            out.get(freecode::SURFACE_HEADER).unwrap(),
            freecode::SURFACE_DESKTOP
        );
        assert_eq!(out.get(freecode::DESKTOP_FUNDED_CATALOG_HEADER).unwrap(), "1");
        assert_eq!(out.get(freecode::CONVERSATION_HEADER).unwrap(), "ses_test123");
        let created_at = out
            .get(freecode::CONVERSATION_CREATED_AT_HEADER)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(!created_at.is_empty() && created_at.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(
            out.get("x-freecode-device-label").unwrap(),
            freecode::DEVICE_LABEL_DESKTOP
        );
        assert_eq!(
            out.get("x-freecode-version").unwrap(),
            freecode::DEFAULT_RELEASE_VERSION
        );
        assert_eq!(
            out.get("user-agent").unwrap(),
            freecode::INFERENCE_USER_AGENT
        );
        assert!(out.get("x-freecode-architecture").is_none());
        let expected_platform = if cfg!(target_os = "linux") {
            "linux"
        } else if cfg!(target_os = "macos") {
            "darwin"
        } else if cfg!(target_os = "windows") {
            "win32"
        } else {
            "unknown"
        };
        assert_eq!(out.get("x-freecode-platform").unwrap(), expected_platform);
        assert!(out.get(freecode::EMBER_FALLBACK_HEADER).is_none());

        let Resolution::Direct {
            step: ember_step, ..
        } = snapshot.resolve("freecode/muse-ember")
        else {
            panic!("expected direct resolution for freecode/muse-ember");
        };
        let ember_out = super::upstream_headers(
            plan,
            ember_step,
            None,
            &client_headers,
            &head,
            false,
            Some("application/json"),
            &per_send,
        );
        assert_eq!(ember_out.get(freecode::EMBER_FALLBACK_HEADER).unwrap(), "1");
        assert!(ember_out.get(freecode::EMBER_TURN_HEADER).is_some());
    }
}
