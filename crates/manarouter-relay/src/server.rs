//! The relay's HTTP surface: the route table, the request path, and the accept loop.
//!
//! # The shape of a request
//!
//! ```text
//! accept -> auth -> targeted model scan -> snapshot lookup -> step order -> account select
//!        -> upstream -> stream back
//! ```
//!
//! Every stage after `accept` is bounded work with no lock, no filesystem access, and no allocation
//! that is not needed to hold the bytes. The budget in `docs/16-latency-engineering.md` §6 assigns
//! each stage a cost, and this module is where those costs are paid.
//!
//! # The hedged race
//!
//! A combo whose hedge is enabled races its participants: every participant is dispatched at once,
//! and the highest-priority participant that produced a usable answer inside the eligibility
//! window wins. The policy — who wins, and when — lives in [`crate::select::hedge_decide`]; the
//! runner that dispatches the participants and commits the winner lives here.
//!
//! What the race does with a winner that dies mid-stream lives in [`crate::recovery`]. The commit
//! happens when the upstream response arrives, before the body streams, so the relay wraps the
//! winner's body: a failure after that point is recovered from a participant that already passed
//! the race, under the combo's `midstream_policy`. All four `WinnerFailMode`s are implemented:
//! `pick-highest-passed` (the default) spends no extra upstream work because the participants that
//! passed the race are already in hand, `pick-highest-passed-different-provider` filters those same
//! participants to another provider, and `rerun-excluding` and `stable-fallback` re-dispatch, bounded
//! by `max_rounds` (one round for `stable-fallback`).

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
use crate::state::{AuthOutcome, ProxyLease, RelayState, RouteTable};
use crate::upstream::{UpstreamError, UpstreamRequest};

/// How much of a request body the relay will buffer.
///
/// Audio and image uploads are legitimately large and a chat request is not. 32 MiB is comfortably
/// above the largest realistic transcription and well below anything that would exhaust memory on a
/// machine that is also running inference.
const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

// Both bounds are compile-time facts, so they are asserted at compile time rather than in a test:
// a test that fails tells you after a build, and this tells you during one.
const _: () = assert!(
    MAX_BODY_BYTES >= 16 * 1024 * 1024,
    "the limit must admit a realistic audio transcription"
);
const _: () = assert!(
    MAX_BODY_BYTES <= 64 * 1024 * 1024,
    "the limit must not be unbounded, or one client can exhaust memory"
);

/// Why a request body could not be read.
///
/// A distinct type rather than a `Response`, because the response is more than a hundred bytes and
/// returning one through a `Result` makes every caller's frame that large for a case that does not
/// happen on the happy path.
pub(crate) enum BodyError {
    /// The body exceeded [`MAX_BODY_BYTES`].
    TooLarge,
    /// The body could not be read at all.
    Read(String),
}

impl BodyError {
    /// The client-facing response.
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

/// Everything a handler needs beyond the shared state.
#[derive(Clone)]
pub struct AppState {
    /// The routing table, client keys and upstream client.
    pub relay: Arc<RelayState>,
    /// Permit absent client credentials even when keys are configured.
    pub no_key_required: bool,
    /// Account health, as the relay has observed it.
    pub health: Arc<Health>,
    /// Per-account in-flight request counts, for spreading concurrent requests across a provider's
    /// accounts (least-busy account first).
    pub account_inflight: Arc<crate::state::AccountInflight>,
    /// The credential vault.
    ///
    /// Opened once at startup rather than per request: it decrypts a file, and putting disk I/O and
    /// an AEAD operation between a client and its answer is exactly the cost this architecture
    /// exists to remove.
    pub vault: Arc<Vault>,
    /// Per-platform refreshers over the shared vault.
    pub oauth_refreshers: Arc<std::collections::HashMap<String, Arc<Refresher>>>,
    /// Metadata lookup for OAuth references attached to snapshot accounts.
    pub oauth_store: Arc<mr_core::store::Store>,
    /// Persistent request/usage database for GPU billing records.
    pub quota_store: Arc<mr_core::store::Store>,
    /// Per-key quota admission and settlement.
    ///
    /// The ledger it reads and writes is the same `key_usage` table the panel reads, so a cap that
    /// is being enforced and a cap that is being displayed are the same number.
    pub quota: Arc<crate::quota::QuotaManager>,
    /// Bounded combo-wide successful-step memory; reset when the relay process restarts.
    pub sticky_success: Arc<crate::sticky::StickySuccess>,
    /// The last few combo decisions, for the panel's live view.
    ///
    /// An `Arc` swapped nowhere and locked briefly: it is read by `GET /control/activity` and
    /// written once per combo request, so it costs one uncontended lock on a path that has
    /// already done several orders of magnitude more work.
    pub activity: Arc<crate::activity::ActivityLog>,
    /// Local provider admission plus GPU-second ledger handles.
    pub kv_usage: Arc<crate::kv_budget::AdmissionPool>,
    /// The batch lane: files, batches, the worker pool and the cost report.
    ///
    /// Held here, next to the admission pool it shares, because a batch item is dispatched **through
    /// the request path** — the lane decides *when* an item runs and this process decides *where* it
    /// goes — and the lane's executor needs the state to reach the routing snapshot and the upstream
    /// client.
    pub batch: Arc<crate::batch::BatchLane>,
    /// The GPU-job lane: custom containerized jobs on rental or simulator backends.
    pub jobs: Arc<crate::jobs::JobLane>,
    /// Whether a down `modal-vllm` endpoint triggers its own `modal deploy` instead of
    /// parking it.
    ///
    /// A startup posture, read from the configuration `auto_start_rentals` flag: enabling it
    /// starts spending the operator's money on boots, and that is the kind of behaviour a
    /// hand edit to config.json must not change silently mid-day. Off is the default, and
    /// off leaves the dial path byte-identical to the flag's absence.
    pub auto_start_rentals: bool,
    /// The waker that triggers a staged bundle's deploy when the flag is on.
    ///
    /// Inert while the flag is off: the dial path consults it only after reading
    /// [`auto_start_rentals`], so a waker pointed at a configuration directory with no
    /// staged bundles costs nothing on the normal path.
    pub waker: Arc<crate::modal_wake::ModalWaker>,

    /// The waker that starts a Kaggle serve, which is a kernel rather than a staged bundle.
    ///
    /// Separate from [`Self::waker`] because the two start different things through different
    /// machinery, and neither can start the other's. Both are gated by
    /// [`Self::auto_start_rentals`].
    pub kaggle_waker: Arc<crate::kaggle_wake::KaggleWaker>,
    /// How a dead rental parks its whole platform before anything may try it again.
    ///
    /// A startup posture like `auto_start_rentals`, and for the same reason: it decides how long a
    /// client may be held and how much of the operator's quota a retry loop may spend, and neither
    /// is something a mid-day hand edit should change silently.
    pub rental_cooldown: mr_core::config::RentalCooldownConfig,
    /// Shared token authenticating the conductor to the loopback `/control` endpoints.
    ///
    /// Provisioned by the relay at startup under the configured state directory and loaded by the
    /// conductor at call time. Never logged or placed in a URL.
    pub control_token: Arc<str>,
}

/// Build the route table.
///
/// The paths are OpenAI's and Anthropic's, not ours. A client is configured with a base URL and
/// expects the vendor's routes; inventing our own would mean every client needs an adapter, which
/// defeats the purpose of speaking the vendor's dialect.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        // Claude Code checks this unauthenticated endpoint before sending messages.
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
        // Videos: the create names its model in the body and goes through the ordinary path; the
        // two reads name the render by id in the path, so they are addressed by capability.
        .route("/v1/videos", any(dispatch_openai))
        .route("/v1/videos/{*rest}", any(video_read))
        .route("/v1/realtime/client_secrets", post(realtime_session))
        .route("/v1/realtime/calls", post(realtime_session))
        // Fine-tuning is a job API: the client names no model, so every path in the family is
        // addressed by capability. `/v1/search` is deliberately **not** mounted here — the
        // vector-store module owns it and merges its own router; registering it twice makes
        // `Router::merge` panic at startup.
        .route("/v1/fine_tuning/jobs", any(fine_tuning))
        .route("/v1/fine_tuning/jobs/{*rest}", any(fine_tuning))
        .route("/v1/containers", any(containers))
        .route("/v1/containers/{*rest}", any(containers))
        .route("/v1/messages", any(dispatch_anthropic))
        .route("/v1/messages/count_tokens", any(dispatch_anthropic))
        .route("/v1/models", any(list_models))
        // A model id in the listing is `provider/model`, which contains a `/`, so the wildcard is
        // the only parameter shape that can name every listed model. It does not shadow
        // `/v1/models`, which has no trailing segment.
        .route(
            "/v1/models/{*model}",
            get(retrieve_model).delete(delete_model),
        )
        // The batch lane. OpenAI's file and batch surfaces, mounted on the same listener because a
        // batch is submitted with the same client key that calls a model. Axum 0.8 spells a path
        // parameter `{id}`, not `:id`.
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
        // The families that keep their own state rather than forwarding it. Each module owns its
        // paths and returns a router without state; merging them before `.with_state` is what lets
        // one listener answer both halves. `Router::merge` panics on a path registered twice, so a
        // duplicate is a startup failure with a line number rather than a silently shadowed route —
        // which is why `/v1/search` lives in `vector_stores` alone and is not repeated above.
        .merge(crate::responses::routes())
        .merge(crate::uploads::routes())
        .merge(crate::evals::routes())
        .merge(crate::vector_stores::routes())
        .merge(crate::realtime::routes())
        .merge(crate::workspace::routes())
        .with_state(state)
}

/// Liveness.
///
/// Answers without consulting any provider. A health check that a model provider can fail is a health
/// check that reports the *provider's* health, and when that provider is down the router looks down
/// while it is working perfectly.
pub(crate) async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"status":"ok"}"#,
    )
}

/// What the control plane asks a probe to run.
#[derive(Debug, serde::Deserialize)]
struct ProbeRequest {
    /// The model or combo name, exactly as a client would send it.
    model: String,
    /// The prompt. Kept tiny: a probe answers "did this route work", not "is this model clever".
    #[serde(default)]
    prompt: Option<String>,
}

/// The one completion a probe asks for.
///
/// **No output cap on purpose.** The probe used to send `max_tokens: 32`, which is only safe for a
/// model that answers with its first token: a model that thinks by default spends the whole
/// allowance in its head, finishes `MAX_TOKENS`, and returns nothing a client could read.
/// Antigravity's `gemini-3.8-flash-tiered` did exactly that — 27 of the 32 tokens were thoughts, and
/// one run in four came back with no `parts` at all — so the panel reported a successful test with a
/// blank answer and called a working route broken. The prompt is one short phrase, so an uncapped
/// probe still costs a handful of tokens, and the route now gets the same budget a real client would
/// rather than a ceiling the probe invented.
fn probe_payload(model: &str, prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "stream": false,
    })
}

/// The same one completion, in the Responses shape, for a provider that declares no `chat` surface.
///
/// The capability gate refuses a route no step declares before dialect translation ever runs, so a
/// chat-completions probe against a responses-only provider (Codex) can only ever answer
/// `unsupported_endpoint` — a test that is guaranteed to fail, which reads as a broken provider
/// that never even got dialled. The probe therefore speaks the surface the resolved provider
/// declares: chat completions when it declares them, the Responses surface when it declares those
/// instead. A model that resolves to nothing keeps the chat default, so its own `model_not_found`
/// is what the caller reads.
fn probe_responses_payload(model: &str, prompt: &str) -> serde_json::Value {
    serde_json::json!({
        "model": model,
        "input": [{"role": "user", "content": prompt}],
        "stream": false,
    })
}

/// Which client surface a probe of `model` speaks, chosen from what its steps declare.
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

/// Whether a model id names a route a chat-shaped probe cannot exercise.
///
/// `mistral-embed` answers embeddings, `voxtral-mini-tts-latest` answers speech, and a chat
/// probe against either is a guaranteed 400 the panel then reports as a broken provider. The
/// probe reads the id because the synced catalog records no per-model kind: the suffix is the
/// only spelling the route has.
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

/// Shared body bound for the local control endpoints. Their payloads are tiny.
const MAX_CONTROL_BODY_BYTES: usize = 64 * 1024;

/// Reject a control request that is not both loopback and carrying the relay's internal token.
///
/// Runs before the body is read or parsed, so an unauthenticated caller cannot make the relay
/// parse a payload. The token travels only in a header and is never logged.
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

/// `POST /control/probe` — run one real request for the control plane.
///
/// The panel's "test model" and the combo health check used to speak the OpenAI shape themselves,
/// which meant they could only ever test OpenAI-shaped dialects and refused everything else. That
/// made the checks useless for exactly the routes worth checking (Codex, Antigravity, Command
/// Code). This endpoint runs the request through the same dispatch a client uses — routing table,
/// dialect translation, account selection, cooldowns, fallbacks — and returns the ordinary OpenAI
/// response, so a check means "this route answers right now" rather than "this route is shaped
/// like the tester".
///
/// **Loopback and internal-token only.** The instance binds a LAN or tailnet interface in normal
/// use, and this route deliberately skips the client-key check, so anything that is not a local
/// caller carrying the conductor's shared token is refused before the body is read or parsed.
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
    // The model's own shape decides before the provider's declared surfaces: an embed or tts id
    // on a chat-declaring provider would otherwise be probed as chat and report a broken
    // provider that is perfectly healthy on its own route.
    // Media-bound routes cannot be probed without the media. An OCR model needs a document
    // (uploading one is an operator decision, not a health check) and a transcription model
    // needs audio. Refusing here with the reason beats dialing: a chat-shaped probe against
    // either is a guaranteed upstream refusal the panel would read as a broken provider.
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
    // A tts synthesis names a MANAGED voice: the roster is account state the probe cannot
    // assume (every name it could invent is a guaranteed invalid_voice), and a ref_audio clone
    // is a mutation. The honest probe result says what a real request needs.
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
    let response = dispatch_routed(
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
    .await;
    // A speech probe answers audio bytes, and the control plane reads JSON. Buffer the (tiny)
    // audio and report its size and type instead of handing the panel a binary it cannot parse:
    // the probe's question is 'does this route serve', not 'play this clip'.
    if path == "/v1/audio/speech" && response.status().is_success() {
        let (parts, body) = response.into_parts();
        let bytes = match axum::body::to_bytes(body, 32 * 1024 * 1024).await {
            Ok(bytes) => bytes,
            Err(_) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    [("content-type", "application/json")],
                    r#"{"error":{"code":"probe_read","message":"the audio answer could not be read"}}"#,
                )
                    .into_response();
            }
        };
        let media = parts
            .headers
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_owned();
        return json_response(
            StatusCode::OK,
            serde_json::json!({
                "probe": "audio-speech",
                "ok": true,
                "content_type": media,
                "bytes": bytes.len(),
            }),
        );
    }
    response
}

/// `GET /control/activity` — the relay's own view of what its combos are doing.
///
/// The panel asks this while a request is streaming, so the answer has to come from the process
/// that made the decision: only the relay knows which step it committed to, and only the body it
/// handed to the client knows when it stopped being in flight.
///
/// **Loopback and internal-token only**, for the same reason as the probe: it bypasses the
/// client-key check, and the relay may bind a LAN or tailnet interface. What it returns is bounded
/// and boring on purpose — combo and model names, the step chosen, timestamps, and the account ids
/// currently cooling down. No credential, no label, no URL, no request body.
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
    // The cooldown map is reported as the relay holds it, expired-but-not-yet-cleared entries
    // included: the relay's own selection uses `until_ms` against its clock, and hiding a stale
    // entry here would make this view disagree with the decisions it is meant to explain.
    let cooldowns = crate::select::Health::snapshot(&app.health);
    json_response(
        StatusCode::OK,
        serde_json::json!({ "entries": entries, "cooldowns": cooldowns }),
    )
}

/// The request the control plane sends when a rented machine under it has died.
#[derive(serde::Deserialize)]
struct PlatformDeath {
    /// The rental platform whose machine died, e.g. `kaggle`.
    platform: String,
    /// A human-readable note for the log; carries no credential.
    #[serde(default)]
    detail: Option<String>,
}

/// POST /control/rental-death
///
/// Park a whole rental platform after one of its machines died. The control plane is the only
/// component that watches a rental's real state, so it is the only one that can report a death;
/// the relay owns the park because the relay is what picks an account and holds a request.
///
/// Deliberately loopback-only and token-authenticated, like the rest of `/control`: it spends no
/// credential and reveals none, and it is reachable only from this machine by the conductor.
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
    // Randomised inside the configured range so several parked requests do not resume on the
    // same second and arrive as a burst, which is the shape this whole mechanism exists to avoid.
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

/// Whether a TCP peer address is a trusted local/tailnet reverse proxy (e.g. Tailscale Funnel
/// forwarding to `127.0.0.1` or a tailnet node in `100.64.0.0/10` / `fd7a:115c:a1e0::/48`) whose
/// `X-Forwarded-For` header may supply the real client IP.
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

/// Resolve the client IP for per-IP rate limiting.
///
/// Direct peers always use their TCP peer address; forwarded headers are only consulted when the
/// TCP peer is a trusted local/tailnet proxy, taking the rightmost non-loopback `X-Forwarded-For`
/// entry so clients cannot spoof earlier entries in the list.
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

/// The OpenAI-shaped surface.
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

/// The Anthropic-shaped surface.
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

/// `GET /v1/models`.
///
/// Served **entirely from the compiled snapshot**. No provider is contacted, so this route cannot be
/// slow and cannot fail because a provider is down. The reference router took 5.2–9.2 seconds here
/// with zero upstream work, which is the measurement that motivated this project.
///
/// ## What is listed
///
/// Every name a client can actually put in a `model` field, which is what makes this route useful
/// as a first check:
///
/// * each combo name,
/// * each combo name with the reasoning levels a model can be pinned to,
/// * `provider/model` for every visible model,
/// * `provider/model-<level>` for every **level that model really offers**.
///
/// A model that advertises no reasoning levels is listed exactly once, under its own id — which is
/// what stops a client picking `...-high` and discovering at request time that the suffix was part
/// of the model's name. The reverse is also deliberate: a level the model does *not* offer is not
/// listed, even though requesting it succeeds by rerouting to the model's highest. Advertising it
/// would be advertising a tier that is not this model's.
/// The model listing, with learned modality failures taken into account: the list must not
/// promise a modality the model already refused upstream, and the static snapshot cannot know
/// what failed at runtime.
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

/// The reasoning levels to advertise as `-<level>` suffixes for a step.
///
/// One shared definition, used for both providers and combos, so the two listings cannot disagree
/// about what a level suffix means.
fn listed_levels(step: &StepPlan) -> Vec<ReasoningLevel> {
    if ends_in_level_word(&step.model) {
        // A model whose own id ends in a level word already *is* a tier. Adding suffixes would
        // list names that resolve to nothing, because the exact-model-id rule deliberately wins
        // over the suffix reading.
        return Vec::new();
    }
    step.levels()
}

/// The levels a combo can be pinned to, deduplicated across its steps.
///
/// A combo named `coding` is pinnable to a level when **any** of its steps offers one, because a
/// combo with a tier is asking "run this route at `<level>`" and each step then uses that level or
/// its own highest. The union is what makes `coding-high` a name that resolves, so the union is
/// what gets listed. Duplicates are impossible by construction of the bitmask.
///
/// The suffix attaches to the *combo's* name, so the guard is about that name: a combo whose own
/// name is `fast-low` must not be listed as `fast-low-high`, for exactly the reason a model called
/// `...-low` must not be. The step model's name is irrelevant here — that is a different name.
fn combo_listed_levels(combo: &mr_core::snapshot::ComboPlan) -> Vec<ReasoningLevel> {
    if ends_in_level_word(&combo.name) {
        return Vec::new();
    }
    // The union of every step's levels. Taken straight from `step.levels()` rather than through
    // `listed_levels`, because the suppression that function applies is about a *model's* own id
    // being a tier — irrelevant when the suffix is being attached to the combo's name instead.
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

/// Whether `name` ends in `-<level>` for one of the level words.
fn ends_in_level_word(name: &str) -> bool {
    ReasoningLevel::ALL.into_iter().any(|level| {
        let suffix = level.as_str();
        name.len() > suffix.len()
            && name.ends_with(suffix)
            && name.as_bytes()[name.len() - suffix.len() - 1] == b'-'
    })
}

/// The one listing row for `name`, without enumerating the whole table.
///
/// Answers the same question [`model_listing_with_learning`] answers for every name at once, so
/// `GET /v1/models/{model}` and its delete sibling do not build the full listing — with learning
/// probes — to find a single row. The shapes are byte-identical to the listing's, built from the
/// same helpers (`combo_listed_levels`, `listed_levels`, `listed_modalities`), so a row served
/// here cannot disagree with the same row in `GET /v1/models`.
///
/// A name that appears in the listing under more than one source resolves exactly as the listing
/// order dictates: combos first, then providers — and within a provider, the first step whose id
/// matches, mirroring iteration order. (In practice a collision needs a combo named like a
/// `provider/model`, which the config's own validation discourages; preserving the order is what
/// makes the two surfaces agree anyway.)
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

/// A present match carries a tier only when the name uses an advertised suffix.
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

/// Whether a scoped key may see a row of the model listing.
///
/// A key scoped to combos sees only the combos it names (their plain id and every level variant)
/// plus the models those combos' steps serve. A key with `allow_models` sees only matching ids.
/// Both scopes may be combined; empty scopes mean no restriction.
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

/// `GET /v1/models/{model}`.
///
/// One row of exactly the listing `GET /v1/models` serves, found by id. Building the row from the
/// same function is what keeps the two routes consistent: a name the list shows is a name this
/// route returns, with the same shape, the same `owned_by` and the same `manarouter` metadata, and
/// a name the list does not show is a 404. The listing is compiled from the snapshot, so no provider
/// is contacted and this cannot be slow because a provider is down.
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
    // A wildcard capture may keep the separator that the route pattern consumed; the listing never
    // contains it, so the name is compared without it either way.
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

/// `DELETE /v1/models/{model}`.
///
/// OpenAI's surface allows this for a **fine-tuned** model, where deleting it removes the fine-tune
/// at the provider that owns it. Manarouter can create a fine-tune job, but it keeps no record of
/// which listed model came from one, and a base model cannot be deleted anywhere, so there is
/// nothing this route could honestly delete. Answering locally says so; forwarding the DELETE would
/// ask a provider to remove a model the operator configured by hand, which is not a request a proxy
/// should invent.
///
/// TODO(fine-tuning): to forward this the relay would need (1) a `RouteKind` for the delete — none
/// exists, and inventing one changes the capability table — (2) the model name carried in the path
/// rather than a JSON body, which `requested_model` and the step scan do not read, and (3) a
/// persisted record of which listed model is a fine-tune of which provider model. Until all three
/// exist, the local refusal below is the truthful answer.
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
    // An unknown name is a 404, the same as the read route: saying "this model is not a fine-tune"
    // about a model that does not exist would be a second, less useful error.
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

/// What a [`BodyShaper`] may see about the attempt it is shaping a body for.
///
/// Every field is unread today, because both shapers are the identity. They are not speculative:
/// they are exactly the inputs a staging implementation needs, and they are handed over on every
/// attempt so filling the seam does not change this file's plumbing.
#[allow(dead_code)]
///
/// It is the whole attempt, not just the bytes: a shaper that stages something upstream needs the
/// provider's address, the account's credential and proxy, and the same upstream client every other
/// request uses — otherwise it would have to guess at auth, placeholders or egress, and guess wrong.
struct ShapeTarget<'a> {
    /// The shared state, for the upstream client and the vault.
    app: &'a AppState,
    /// The provider that will run the request.
    provider: &'a ProviderPlan,
    /// The step whose base URL, timeouts and model id describe how to reach it.
    step: &'a StepPlan,
    /// The account the request will be sent as, whose placeholders the URL was built with.
    account: &'a AccountPlan,
    /// The account's API key, when it has one. An OAuth account authenticates through headers that
    /// [`upstream_headers`] has already applied; a shaper that needs to dial the provider itself
    /// must do the same, and `credential` is `None` for it.
    credential: Option<&'a str>,
    /// The proxy this attempt egresses through, when one is configured.
    proxy: Option<&'a ProxyEndpoint>,
}

/// A body shaper's answer: the bytes to send, possibly after an upstream round trip.
type ShapedBody<'a> = Pin<Box<dyn Future<Output = Bytes> + Send + 'a>>;

/// The one place a capability-addressed body is turned into the body the provider receives.
///
/// It is `async` because the honest implementations are: staging a training file means uploading it
/// to the provider and substituting the id that comes back. It is a plain function pointer so the
/// set of behaviours is closed and visible at the call sites, rather than a boxed closure chosen at
/// runtime.
type BodyShaper = for<'a> fn(Bytes, ShapeTarget<'a>) -> ShapedBody<'a>;

/// Send the body exactly as the client sent it.
fn passthrough_body<'a>(body: Bytes, _target: ShapeTarget<'a>) -> ShapedBody<'a> {
    Box::pin(async move { body })
}

/// The fields a fine-tuning request names its training data with.
const FINE_TUNING_FILE_FIELDS: [&str; 2] = ["training_file", "validation_file"];

/// The largest answer `/v1/files` may send back while a file is being staged.
///
/// The answer is an object with an id in it. The cap exists so a provider that answers an upload with
/// a stream of something cannot hold the relay's task open while it is buffered.
const MAX_STAGE_ANSWER_BYTES: usize = 64 * 1024;

/// The fine-tuning seam: the one place a fine-tuning request body becomes the provider's body.
///
/// A fine-tuning job names its data by a **provider** file id. The relay serves `/v1/files` itself, so
/// the id a client gets back is a local one (`file_…`) that no upstream can resolve. Staging closes
/// that gap: each id that names a file this relay holds is uploaded to the resolved step's
/// `/v1/files` as multipart with `purpose=fine-tune`, the id that comes back replaces it in the body,
/// and the job is created against bytes the provider can actually read. The body bytes are otherwise
/// untouched — every other field of the request reaches the provider exactly as the client wrote it.
///
/// What it deliberately does **not** do:
///
/// * An id the relay does not hold is left alone. It may be a file the client uploaded to the
///   provider directly, which is a perfectly good way to use this route, and rewriting it would break
///   a request that works.
/// * A failed upload leaves the local id in place and logs why. The shaper's answer is the body to
///   send and nothing else — it cannot turn the request into a relay error — so the alternative to
///   forwarding is dropping the request, and a provider's own "unknown file" 400 names the id and is
///   at least true about where the problem is.
/// * An account whose credential is not a header (`OAuth`, `QueryParam`) is not staged: the upload
///   needs the same authentication the job would, and a second authentication scheme invented here
///   would be a different credential path from the one the operator configured. The job request is
///   forwarded as it arrived.
///
/// It is called once per attempt, immediately before the request is built.
fn fine_tuning_body<'a>(body: Bytes, target: ShapeTarget<'a>) -> ShapedBody<'a> {
    Box::pin(stage_fine_tuning_files(body, target))
}

/// Rewrite the training-data ids in a fine-tuning body to the ids the provider assigned them.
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
        // Not one of ours: a provider file id the client already has, and the provider is the only
        // party that can resolve it.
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

/// `POST /v1/files` on the resolved step, as multipart, returning the id it assigned.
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
    // The name came from the client's own upload; a quote or line break would end the quoted
    // `filename` parameter and let it write further headers into the part.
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
        // An upload spends its time in the request body, not in the provider's thinking: the answer
        // starts only after the last byte arrives, so the first-byte deadline must not be the
        // generation timeout applied to a request that is still being written.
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

/// Whether a request path has a `.` or `..` segment, spelled literally or percent-encoded, or a
/// backslash (which URL parsers read as a separator for http and https).
fn has_dot_segment(path: &str) -> bool {
    path.contains('\\')
        || path.split('/').any(|segment| {
            matches!(
                segment.to_ascii_lowercase().as_str(),
                "." | ".." | "%2e" | "%2e%2e" | ".%2e" | "%2e."
            )
        })
}

/// The client's query string without the relay's own `provider` selector, or `None` when nothing
/// else is left to forward.
fn forwardable_query(query: Option<&str>) -> Option<String> {
    let kept: Vec<&str> = query?
        .split('&')
        .filter(|pair| !pair.is_empty() && pair.split('=').next() != Some("provider"))
        .collect();
    (!kept.is_empty()).then(|| kept.join("&"))
}

/// One parameter from a query string.
///
/// Only `provider` is ever read, and only as a provider slug, so a full percent-decoder would be
/// more machinery than the single caller needs.
fn query_provider(query: Option<&str>) -> Option<String> {
    let query = query?;
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == "provider" && !value.is_empty()).then(|| value.to_owned())
    })
}

/// The OpenAI routes whose `model` field is optional, and the capability a provider must declare to
/// serve them when a client leaves it out.
///
/// Each of these has a documented default that the *provider* applies: `omni-moderation-latest` for
/// moderations, `dall-e-2` for image edits and variations. A client that omits the field is asking
/// for that default, so the honest answer is to forward the request to a provider that declares the
/// capability and let it apply its own default — refusing with "no model" would be a 400 on a route
/// this router advertises.
///
/// The list is deliberately exactly three routes, matched on the route kind rather than on a path
/// prefix, and every other route keeps the 400: chat, responses, embeddings, audio and video all
/// require a model, and substituting one there would be a lie about what ran.
fn model_optional_capability(route: RouteKind) -> Option<Capability> {
    match route {
        RouteKind::Moderations => Some(Capability::Moderations),
        RouteKind::ImagesEdits => Some(Capability::ImagesEdits),
        RouteKind::ImagesVariations => Some(Capability::ImagesVariations),
        _ => None,
    }
}

/// The least credit, in US cents, that a fine-tuning account may hold and still be asked to
/// start a job.
///
/// Fifteen dollars is a floor on the **balance**, not a spend limit: a training run can outlive
/// the request that started it, so an account that is about to be refused is worse than no
/// account at all. "Over fifteen" is strict, because the operator said over.
const FINE_TUNING_CREDIT_FLOOR_CENTS: u64 = 1_500;

/// How old a cached USD balance may be before it stops counting as a balance.
///
/// The conductor refreshes quota on its own schedule and writes to the same SQLite file the relay
/// reads, so no second fetcher lives here. A day is the longest a balance can plausibly still be
/// true on an account that has been serving traffic; older than that is **unknown**, never
/// "zero" and never "spent". An operator who declares `credit_usd` does not depend on this at all.
const FINE_TUNING_CREDIT_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

/// Convert a dollar figure to whole cents, refusing anything that is not money.
fn credit_cents_from_usd(usd: f64) -> Option<u64> {
    (usd.is_finite() && usd >= 0.0).then(|| (usd * 100.0).round() as u64)
}

/// What the router knows about one account's remaining credit, in US cents.
///
/// A declared [`AccountPlan::credit_cents`] wins, because it is the operator's assertion about an
/// account the router cannot price. Otherwise the shared quota cache is consulted for a **USD**
/// balance the provider itself reported. A percentage, a token count, an unlimited plan and a row
/// older than [`FINE_TUNING_CREDIT_MAX_AGE_MS`] are all *unknown*: an unknown balance never
/// qualifies an account to start a job the router cannot fund.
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
        .quota_store
        .provider_quota_state(provider.id.as_str())
        .ok()?;
    let row = rows.iter().find(|row| row.account_id == account.id)?;
    let age = now_ms.saturating_sub(row.fetched_at.as_millis());
    // A row stamped in the future is a clock disagreement, not fresh knowledge.
    if !(0..=FINE_TUNING_CREDIT_MAX_AGE_MS).contains(&age) {
        return None;
    }
    cached_usd_credit_cents(&row.payload)
}

/// Read a USD balance out of a cached quota payload.
///
/// The conductor stores the headline quota as `credit` only when it is a reported, limited USD
/// balance; the window fallback exists for rows written before that object did, and takes the
/// largest single USD window rather than summing, because two windows may be the same money
/// described twice.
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

/// Whether this request **starts** a fine-tuning job rather than reading or controlling one.
///
/// Only creation spends money up front, and only creation can be moved to another account before
/// any work exists. A `GET` on the job list must keep its account's view, and a `POST …/cancel`
/// must reach the account that owns the job.
fn starts_a_fine_tuning_job(capability: Capability, method: &Method, path: &str) -> bool {
    capability == Capability::FineTuning
        && *method == Method::POST
        && path == "/v1/fine_tuning/jobs"
}

/// One account the fine-tuning credit floor admitted, paired with the cents it was ranked by.
type FundedAccount<'a> = (
    u64,
    (
        &'a AccountPlan,
        Option<String>,
        Vec<(HeaderName, HeaderValue)>,
    ),
);

/// Forward a request whose provider is chosen by **capability** rather than by a model name.
///
/// Some surfaces name no model in a field the router can read: a fine-tuning job is addressed by
/// the path, a video render by an id in the path, a realtime session by a nested `session.model`
/// the body scanner deliberately does not descend into. `dispatch_routed` cannot serve those — it
/// requires a readable `model` and resolves a step from it — so this is the second, narrower path:
///
/// 1. the provider is the first configured one that declares `capability`, or the one named by
///    `?provider=`;
/// 2. its account is chosen by the same `select::account_candidates` the model-bound path uses, so
///    a key strategy, a cooldown and a per-model restriction all behave identically;
/// 3. the URL is built from the step's base URL and the client's own path, so a base that already
///    carries `/v1` does not get a second one;
/// 4. the body is the client's bytes, optionally shaped by `shape` (see [`fine_tuning_body`]), and
///    is **never** translated: these are OpenAI-shaped management routes, and a provider that
///    declares the capability is expected to speak them;
/// 5. the upstream's status and body are returned as they are, streamed, with hop-by-hop headers
///    dropped by [`build_response`]. A provider's own error about a job is the client's answer.
///
/// No provider declaring the capability is a `404 unsupported_endpoint` naming it, never a 500 and
/// never a chat fallback: the same rule the capability gate applies to model-bound routes.
///
/// A failure to connect is reported, not used to cool an account down. A management route runs once
/// per job rather than once per token, so a cooldown bought here would take an account out of
/// rotation for chat traffic on the strength of one administrative request.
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
    // Scanned, not parsed: the only thing wanted from it is whether the client asked for a stream,
    // which decides the `accept` header the upstream sees.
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

/// The part of [`forward_to_capability`] that runs once the body is in hand.
///
/// Split out because one caller already has the bytes: a route whose `model` is optional reaches
/// this path from `dispatch_routed`, after authentication, body reading, the head scan and quota
/// admission have all happened. Reading the body a second time is not possible, and doing the first
/// three again would be wrong — the request is already admitted and must be billed as one request.
///
/// `ticket` is that admission. It is passed on to [`build_response`] so the response's bytes and
/// usage are accounted to it exactly as they would be on the model-bound path; when this function
/// refuses or fails, dropping it settles the admission with no usage.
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
    // The client's own path is appended to the provider's base URL and sent with the account's
    // credential. A dot segment would let a key that may only manage fine-tuning jobs or read a
    // video walk out of that family (`/v1/fine_tuning/jobs/../../files/…`) once the URL is
    // normalized, so it is refused rather than forwarded.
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
        // A provider's first step is its canonical address: base URL, dialect, auth and timeouts.
        // Which *model* the step carries is irrelevant here, because the route names none — it is
        // only the vehicle the snapshot uses to describe "how to reach this provider".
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
            &app.quota_store,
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
                    // A vault that cannot be decrypted fails every account the same way, so it is
                    // reported as the relay's problem rather than as this account's.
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

        // Starting a fine-tuning job spends money before the client sees anything, and the run
        // then outlives the request on the account that created it. So creation goes to the
        // richest funded account, and an account that cannot clear the floor is not asked at all.
        // Everything else keeps the strategy's order: a chat request is retried somewhere else,
        // but a created training job cannot be moved.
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
            // Same spend accounting as the model-bound path: the dial is recorded before it goes
            // out, and the answer settles the token counts.
            let spend_ticket = crate::account_spend::AccountSpendTicket::open(
                std::sync::Arc::clone(&app.quota_store),
                std::sync::Arc::clone(&app.health),
                provider.id.as_str(),
                account,
                Some(&step.model),
                now_ms,
            );
            // The client's own path, treated as a dialect path so `build_url` performs the same
            // version reconciliation it performs for every other route: a base URL ending in
            // `/v1` does not produce `/v1/v1/...`, and a base without one gets it added.
            //
            // A provider whose address or placeholders cannot produce a URL is one broken
            // target among possibly many: the failure is recorded and the *next* provider is
            // tried, exactly as a refused account is. Returning here would let one
            // misconfigured provider take the whole capability route offline while its
            // siblings could have served the request.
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
            // The client's own query belongs to the upstream too (`limit`/`after` on a job list,
            // `variant` on a video read); only the relay's `provider` selector is its own.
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
            // Shaped before the request is built, because a shaper may itself dial the provider
            // (staging a file) and the body it returns is what this attempt sends.
            let shaped = shape(
                bytes.clone(),
                ShapeTarget {
                    app: &app,
                    provider,
                    step,
                    account,
                    credential: credential.as_deref(),
                    proxy: proxy.as_ref().map(|choice| &choice.endpoint),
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
                proxy: proxy.map(|choice| choice.endpoint),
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
                    // The account was refused rather than the job: a sibling account of the same
                    // provider may serve it, exactly as it would for a chat request. A refusal
                    // that names money is the same story with a different status: a spent
                    // account answers 402, or a 400 whose body says credits ran out, and the
                    // client must never see that while another account can still pay. The dead
                    // account is cooled so the next request does not pay for the same refusal.
                    let refusal = response
                        .body
                        .first_frame_bytes()
                        .and_then(|bytes| exhausted_by_body(bytes));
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

/// `POST|GET /v1/fine_tuning/jobs` and every job sub-resource.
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

/// `GET /v1/videos/{id}` and `GET /v1/videos/{id}/content`.
///
/// The create is model-bound and goes through `dispatch_openai`; these two name the render by id in
/// the path, so they are capability-addressed. The content read is binary and is forwarded as bytes
/// with the provider's own content type — [`build_response`] drops `content-length` and streams.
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

/// `POST /v1/realtime/client_secrets` and `POST /v1/realtime/calls`.
///
/// The model these sessions name lives inside `session`, which the scanner does not descend into,
/// so the provider is chosen by capability. The response is an SDP answer or a secret bundle: both
/// are forwarded byte for byte.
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

/// `/v1/containers` and its sub-resources.
///
/// Refused with `501 unsupported_endpoint` unless a provider declares `Containers`: this router does
/// not run containers itself, so the only honest answer without such a provider is that the endpoint
/// is not supported here. With one, the request is forwarded like any other capability-addressed
/// route.
/// `ANY /v1/audio/voices` - the speech provider's voice roster, by capability.
///
/// The roster names no model in a body field (it is a GET), so it is routed by the
/// capability-addressed path like the management surfaces: the first configured provider that
/// declares `audio-speech` owns it, `?provider=` overrides, and the bytes are proxied as they
/// arrived. The panel's tts probe reads this route to prove the speech route serves without
/// rendering a clip nobody asked for.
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

/// Apply a step's reasoning level to an outgoing body, and retarget the model id.
///
/// Returns `Ok(None)` when nothing had to change, which is the common case for a request that
/// already named the model it wants at the level it wants, and for any request to a model that
/// advertises no reasoning levels at all.
///
/// ## Why this is a merge and not a re-encode
///
/// The relay's whole latency argument is that a same-dialect request is forwarded byte-for-byte, so
/// the router never parses a body it does not have to and never silently deletes a provider field
/// it does not understand. That property only survives here because the rewrite is surgical: parse,
/// merge one fragment, re-serialise — and only when there is a fragment to merge, or a model field
/// that has to be retargeted. A request to `provider/model-high` on an OpenAI-shaped provider is
/// the case that needs both, because `model-high` is not a model the upstream has.
///
/// ## Who wins when the client already said something
///
/// The client's own explicit reasoning field is never overwritten. A client that sends
/// `reasoning_effort` is being more specific than a level suffix can be, and quietly replacing it
/// would make the same request mean different things depending on whether it arrived through a
/// model alias.
/// Whether the bytes about to go upstream may be read as JSON.
///
/// Every rewrite the relay performs on a body — the reasoning merge, the modality model retarget,
/// asking an OpenAI upstream for stream usage — has to parse it, and a parse is only legitimate if
/// the body is JSON. Multipart audio and image uploads and raw binary bodies are forwarded byte for
/// byte; parsing one would either fail the request or corrupt it.
///
/// The client's `Content-Type` decides, because it is the only statement about the body the relay
/// has before reading it:
///
/// * A translated body is JSON by construction, whatever the client sent. Dialect translation
///   already refused anything it could not parse.
/// * A JSON media type (`application/json`, `text/json`, anything ending in `+json`) commits the
///   sender to JSON. A malformed body under this label is a client error the relay reports, not a
///   binary body it silently forwards.
/// * A media type that is not JSON is a statement that the body is not JSON, and it is never
///   parsed.
/// * No content type is no statement at all, so the body is probed: a body that parses as JSON is
///   treated as JSON, preserving the behaviour clients that omit the header have always had, and
///   anything else is left alone.
fn outgoing_is_json(headers: &HeaderMap, translated: bool, body: &[u8]) -> bool {
    if translated {
        return true;
    }
    let Some(value) = headers.get("content-type").and_then(|v| v.to_str().ok()) else {
        return serde_json::from_slice::<serde_json::Value>(body).is_ok();
    };
    let media_type = value.split(';').next().unwrap_or_default().trim();
    media_type.eq_ignore_ascii_case("application/json")
        || media_type.eq_ignore_ascii_case("text/json")
        || media_type
            .get(media_type.len().saturating_sub(5)..)
            .is_some_and(|suffix| suffix.eq_ignore_ascii_case("+json"))
}

/// Fallback ceiling when an OpenAI client omitted `max_tokens` on a translated Anthropic-family
/// request and the model entry declares no `max_output_tokens`: 32k fits every current thinking
/// model (Claude Opus 4 is 32k, Sonnet 4+ is 64k, Gemini is 65k) while leaving room for high
/// reasoning budgets instead of crushing them under `anthropic::DEFAULT_MAX_TOKENS` (8192).
const DEFAULT_TRANSLATED_THINKING_CEILING: u32 = 32_000;

fn apply_reasoning_level(
    outgoing: &[u8],
    step: &StepPlan,
    translated: bool,
    client_stated_cap: Option<u32>,
    level_override: Option<mr_core::dialect::ReasoningLevel>,
    route: RouteKind,
) -> Result<Option<Vec<u8>>, String> {
    // A reasoning fragment is a chat-completion parameter (effort, thinking budget,
    // generationConfig). Merged into an embeddings or audio body it is an `extra_forbidden`
    // refusal - Mistral answered a perfectly good `mistral-embed` call with 422 because the
    // body carried `reasoning_effort: high`. Non-chat routes send no fragment: the model rename
    // still applies (the resolved name is the upstream's), nothing else is added.
    let chat_family = matches!(
        route,
        RouteKind::ChatCompletions
            | RouteKind::Responses
            | RouteKind::Messages
            | RouteKind::CountTokens
    );
    let rename_model = !translated;
    // A combo step runs at the tier the combo's name asked for when there is one, and otherwise at
    // the level the step was compiled with. A level the model does not offer falls back to that
    // model's highest available one, never to a fragment the upstream would reject.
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
        return Ok(None);
    }

    let mut body: serde_json::Value = serde_json::from_slice(outgoing).map_err(|_| {
        "the request body is not JSON, so a reasoning level cannot be applied".to_string()
    })?;
    // Read before the body is borrowed mutably: the cap decides how much of it thinking may take.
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
        stated_output_cap(&body)
    };
    let Some(object) = body.as_object_mut() else {
        return Ok(None);
    };

    let mut changed = false;
    if rename_model {
        // Only when the field is present and actually different: a body whose `model` is already
        // the step's model must not be rewritten, because rewriting it would mean re-serialising
        // every field of a body we had no other reason to touch.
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
        // The compiled budget is already fitted to the model's own ceiling. This fits it to the
        // ceiling *this* request states, because Anthropic rejects `budget_tokens` at or above
        // `max_tokens` outright, and a budget that eats the whole allowance is how a Gemini answer
        // arrives with nothing in `content` but thoughts. The dialect's own range is applied here
        // too: a client cannot raise a budget past what the surface accepts by stating a larger
        // `max_tokens`.
        if !mr_core::snapshot::fit_thinking_budget(step.dialect, &mut fragment, output_cap) {
            // No room left to both think and answer: send no level rather than one the upstream
            // will refuse.
            fragment = serde_json::Value::Object(serde_json::Map::new());
        }
        if merge_reasoning(object, &fragment) {
            changed = true;
            // When `max_tokens` was synthesized by OpenAI->Anthropic translation (8192 default),
            // raise it above the merged thinking budget so Anthropic never rejects `max_tokens <= budget_tokens`.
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

    if !changed {
        return Ok(None);
    }
    serde_json::to_vec(&body)
        .map(Some)
        .map_err(|_| "the rewritten request body could not be encoded".to_string())
}

/// Prepend an operator-configured system message to an outgoing request body.
///
/// `docs/00-overview.md` promises that a combo "may prepend a configured `system_message`",
/// and the field has existed on `Combo` since the beginning -- parsed, validated, carried in the
/// authored config -- while nothing ever read it. A request sent through a combo that set it went
/// out unchanged. This is the read.
///
/// The injection happens on the *upstream* body, after dialect translation, because the placement
/// is a property of the wire shape rather than of the request:
///
/// * OpenAI-shaped surfaces carry a `messages` array, and a system turn is the first element.
/// * Anthropic hoists it to a top-level `system`, which may be a string or a list of blocks.
/// * Gemini and its Google siblings have no system turn at all: it is `systemInstruction`.
///
/// The operator's message is *prepended*, never merged: a client that already sent a system
/// instruction keeps it, and the operator's text sits in front of it. Overwriting the client's
/// would make one request mean two different things depending on the router's configuration, which
/// is the same rule `apply_request_overrides` follows for scalars.
///
/// `Ok(None)` when there is nothing to prepend or the body is not a JSON object, so an unaffected
/// request never pays for a parse.
fn apply_system_message(
    outgoing: &[u8],
    dialect: mr_core::dialect::Dialect,
    message: Option<&str>,
) -> Option<Vec<u8>> {
    let message = message.filter(|text| !text.trim().is_empty())?;
    let mut body: serde_json::Value = serde_json::from_slice(outgoing).ok()?;
    let object = body.as_object_mut()?;
    let mut changed = false;

    match dialect {
        // Gemini and its Google siblings have no system turn; the prompt is hoisted.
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
            changed = true;
        }
        // Anthropic and its Messages-wire siblings keep it beside `messages` rather than inside them.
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
                // An unexpected shape is left alone rather than replaced: the client's own
                // instruction is more informative than anything this could put there.
                Some(other) => other,
            };
            object.insert("system".to_owned(), merged);
            changed = true;
        }
        // Everything else speaks a `messages` array.
        _ => {
            if let Some(messages) = object.get_mut("messages").and_then(|v| v.as_array_mut()) {
                messages.insert(0, serde_json::json!({"role": "system", "content": message}));
                changed = true;
            }
        }
    }

    if !changed {
        return None;
    }
    serde_json::to_vec(&body).ok()
}

/// Merge a model's hand-authored request fields into the body about to go upstream.
///
/// This is the operator's escape hatch for a provider-specific knob this build does not model:
/// `background` for the Batch-style OpenAI surface, a service tier, a vendor extension. It runs
/// after translation and after the reasoning fragment, so it is the last word on the body — but it
/// follows the same two rules every other rewrite follows, and for the same reasons:
///
/// * An existing **scalar** under a key the overrides also name is left alone. The client said
///   something explicit; silently replacing it would make one request mean two different things
///   depending on the operator's configuration. Objects merge recursively, so an override that
///   sets `generationConfig.temperature` keeps every other `generationConfig` field the client
///   (or the dialect translator) put there.
/// * Nothing is created that the overrides do not name. A model with no overrides sends nothing
///   extra, which is the state every model is in until an operator writes one.
///
/// `Ok(None)` when there was nothing to merge or nothing changed, so the same-dialect fast path
/// still forwards the original bytes and never pays for a parse it did not need.
fn apply_request_overrides(
    outgoing: &[u8],
    overrides: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let Some(overrides) = overrides else {
        return Ok(None);
    };
    let fragment: serde_json::Value = serde_json::from_str(overrides)
        .map_err(|_| "the compiled request overrides are not valid JSON".to_string())?;
    if !fragment.is_object() {
        return Ok(None);
    }
    let mut body: serde_json::Value = serde_json::from_slice(outgoing).map_err(|_| {
        "the request body is not JSON, so request overrides cannot be applied".to_string()
    })?;
    let Some(object) = body.as_object_mut() else {
        return Ok(None);
    };
    if !merge_reasoning(object, &fragment) {
        return Ok(None);
    }
    serde_json::to_vec(&body)
        .map(Some)
        .map_err(|_| "the rewritten request body could not be encoded".to_string())
}

/// The output cap a request states, in whichever spelling and nesting its dialect uses.
///
/// Only the two placements a real body uses are read: the top level (`max_tokens` for the Anthropic
/// and OpenAI shapes, `max_completion_tokens` and `max_output_tokens` for the newer OpenAI ones) and
/// `generationConfig`, which Gemini spells `maxOutputTokens` and Antigravity nests under `request`.
/// A number anywhere else is not a cap on the answer, so it is deliberately not searched for.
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

/// Recursively merge `fragment` into `object`, returning whether anything was written.
///
/// Two rules make this safe to run on a body the router did not author:
///
/// * An existing **scalar** under a key the fragment also names is left alone. That is what keeps a
///   client's explicit `reasoning_effort` authoritative, and it also means a provider-specific
///   object under `generationConfig` keeps every field the fragment does not mention.
/// * Nothing is ever created that the fragment does not name. A model that takes no reasoning gets
///   no invented field.
fn merge_reasoning(
    object: &mut serde_json::Map<String, serde_json::Value>,
    fragment: &serde_json::Value,
) -> bool {
    let Some(fragment) = fragment.as_object() else {
        return false;
    };
    let mut changed = false;
    for (key, value) in fragment {
        // A `thinking: {type: "adaptive"}` or `thinking: {type: "disabled"}` block already on the
        // body is the client's own statement of how reasoning is steered. Splicing the step's
        // `enabled` budget into either would corrupt the client's intent and hand the request a
        // 400. Left untouched on every dialect.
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

/// Ask an OpenAI-shaped upstream to report token usage on a stream.
///
/// Preserve explicit preferences for requests without a token cap. For a token-budgeted request,
/// ask for usage internally and return whether the client explicitly opted out of seeing it.
fn with_stream_usage(body: Bytes, token_budgeted: bool) -> (Bytes, bool) {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return (body, false);
    };
    if value.get("stream") != Some(&serde_json::Value::Bool(true)) {
        return (body, false);
    }
    let preference = value.pointer("/stream_options/include_usage");
    if preference == Some(&serde_json::Value::Bool(true))
        || (!token_budgeted && preference.is_some())
    {
        return (body, false);
    }
    let hide_usage = preference == Some(&serde_json::Value::Bool(false));
    let Some(object) = value.as_object_mut() else {
        return (body, false);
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
    match serde_json::to_vec(&value) {
        Ok(encoded) => (Bytes::from(encoded), hide_usage),
        Err(_) => (body, false),
    }
}

/// Drop echoed reasoning fields (`reasoning_content`, `reasoning`,
/// `reasoning_details`) from a request value and anything nested inside it.
///
/// Both shapes seen in the wild are covered: flat on the message, and one level deeper
/// under the assistant turn (`messages[N].assistant.reasoning`, the path Mistral's
/// `422: extra_forbidden` names). Returns whether anything was dropped.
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

/// OpenAI's `developer` role, written as `system` for wire-compatible upstreams that predate
///
/// The relay's OpenAI surface accepts the `developer` role — the newer OpenAI name for the same
/// kind of message — and a passthrough body forwards the name verbatim. OpenAI-wire servers
/// that predate the rename (Mistral's platform among them) answer
/// `422: Input tag 'developer' found using 'role' does not match any of the expected tags` and
/// never see the request at all, so the alias is rewritten before the body leaves. The two
/// names name the same kind of message — instructions that are not part of the conversation —
/// so the rewrite is meaning-preserving. A real OpenAI upstream (`api.openai.com`) understands
/// the newer name and is left untouched.
///
/// Returns whether anything changed: `outgoing` is rewritten only when a role actually
/// changed, so a body without the alias is passed through without a re-encode.
fn normalize_developer_role(outgoing: &mut Vec<u8>, keep_metadata: bool) -> bool {
    let Ok(mut body) = serde_json::from_slice::<serde_json::Value>(outgoing) else {
        return false;
    };
    let mut changed = false;
    // OpenAI-only extras: strict OpenAI-wire servers answer `422: extra_forbidden` on them, and
    // no other provider reads them. Dropped before the role pass so both land in one re-encode.
    // Exception: the vibe platform reads a top-level `metadata` block of its own (the CLI sends
    // one; the billing bucket is picked from it), so there the field survives.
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
        // Reasoning echoed on the request: the assistant messages a client round-trips
        // from earlier answers carry `reasoning_content` (which this relay itself adds to
        // responses so thinking stays visible), `reasoning` (a rendered summary of that
        // thinking) and `reasoning_details` (the encrypted reasoning blobs). None of the
        // three is a request field: a strict OpenAI-wire server answers
        // `422: extra_forbidden` for any of them, so all three are dropped wherever a
        // client echoes them back. Two shapes carry them: flat on the message
        // (`messages[N].reasoning`), and — from the clients that keep the assistant turn
        // as its own object — nested one level deeper (`messages[N].assistant.reasoning`,
        // the path Mistral's 422 names). Both are dropped; the surrounding turn is kept.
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
    if !changed {
        return false;
    }
    match serde_json::to_vec(&body) {
        Ok(encoded) => {
            *outgoing = encoded;
            true
        }
        Err(_) => false,
    }
}

/// Drop `tool_choice: "auto"` from an OpenAI-wire request body.
///
/// Some self-hosted OpenAI-compatible endpoints (vLLM without `--enable-auto-tool-choice`
/// and a tool-call parser) reject `"auto"` with `400`, while accepting a request that simply
/// omits the field — letting the model decide by its own token stream. The drop is a
/// same-semantics rewrite: `"auto"` is the default anyway, choice is not forced either way.
/// Returns true when the body changed.
fn strip_auto_tool_choice(outgoing: &mut Vec<u8>) -> bool {
    let Ok(mut body) = serde_json::from_slice::<serde_json::Value>(outgoing) else {
        return false;
    };
    let Some(object) = body.as_object_mut() else {
        return false;
    };
    let Some(choice) = object.get("tool_choice") else {
        return false;
    };
    if choice != &serde_json::Value::String("auto".into()) {
        return false;
    }
    object.remove("tool_choice");
    match serde_json::to_vec(&body) {
        Ok(encoded) => {
            *outgoing = encoded;
            true
        }
        Err(_) => false,
    }
}

/// The `metadata.session_id` every relay-originated vibe request carries: one UUID per relay
/// process, the same lifetime semantics the CLI gives the field (one per CLI session).
static VIBE_SESSION_ID: OnceLock<String> = OnceLock::new();

fn vibe_session_id() -> &'static str {
    VIBE_SESSION_ID.get_or_init(|| uuid::Uuid::new_v4().to_string())
}

/// Add the CLI's billing metadata to a chat-completions body headed for `mistral-vibe-api`.
///
/// Mistral's platform picks the billing bucket for a completions call off the request body's
/// `metadata` block, not off the credential: `call_source: "vibe_code"` draws the subscription's
/// vibe allowance, and a body without it draws the org's pay-per-token API budget. Measured live
/// on 2026-12-08 with one and the same EDU vibe API key: the captured CLI body answered `200` and
/// moved `vibe_budget` while `api_budget` stayed untouched; the same key with no metadata, with
/// `{}`, with `{"client_name": …}` or with `{"call_source": "api"}` answered `402
/// billing_api_budget_exhausted`; `{"call_source": "vibe_code"}` alone was enough for `200`.
/// An OpenAI chat body rides to this dialect untranslated (`is_passthrough_to`), so without this
/// pass the relay forwarded client bodies that carried no metadata and every such request billed
/// — or was refused against — the wrong bucket.
///
/// Fields the client already set are never overwritten (a real Vibe CLI pointed at the relay
/// sends its own complete block, and an explicit `call_source` is a deliberate billing choice);
/// only the keys the block is missing are filled in. `user_plan`, `os_version`,
/// `terminal_emulator` and `host_kind` are omitted: the platform does not require them (the
/// minimal block measured `200` without any of them) and the relay does not know their values.
/// Returns the re-encoded body, or `None` when nothing had to change.
fn inject_vibe_metadata(body: &[u8]) -> Option<Vec<u8>> {
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object_mut()?;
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
        // A `metadata` that is not an object cannot be merged with; replace it wholesale.
        _ => {
            let filled: serde_json::Map<String, serde_json::Value> = defaults
                .into_iter()
                .map(|(key, val)| (key.to_owned(), serde_json::Value::String(val)))
                .collect();
            object.insert("metadata".into(), serde_json::Value::Object(filled));
            return serde_json::to_vec(&value).ok();
        }
    };
    let mut changed = false;
    for (key, val) in defaults {
        if !metadata.contains_key(key) {
            metadata.insert(key.to_owned(), serde_json::Value::String(val));
            changed = true;
        }
    }
    if !changed {
        return None;
    }
    serde_json::to_vec(&value).ok()
}

/// Whether the body already carries a billing choice of its own in `metadata.call_source`.
///
/// The question the vibe→api fallback asks at refusal time: a `call_source` the *client* wrote is
/// a deliberate billing choice — `inject_vibe_metadata` never overwrites one — so a refusal of
/// such a request is the billing answer to keep, not a bucket the relay may second-guess. Only a
/// `call_source` the relay itself added may be flipped. The check runs on the body as it arrived
/// at the injection pass, before the relay filled the block's missing keys.
fn body_names_a_call_source(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .is_some_and(|value| {
            value
                .get("metadata")
                .and_then(|metadata| metadata.get("call_source"))
                .is_some()
        })
}

/// Whether a refusal body is the vibe platform saying the **subscription's** allowance is spent.
///
/// Mistral's billing refusals are typed (`type` on the error object, with the numeric `code`
/// alongside), and the type is what is read here — the message text is not, because the same
/// platform words the api bucket's refusal almost identically ("Vibe budget exhausted." vs
/// "API budget exhausted.") and only the type separates them.
/// `billing_api_budget_exhausted` (2303) and `billing_no_api_budget_configured` (2314) are
/// deliberately absent: those are the api bucket speaking already, and a fallback onto it would
/// only be refused again.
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
    // The numeric code the platform pairs with the type; either spelling is the same refusal.
    error
        .get("code")
        .map(|code| {
            code == &serde_json::Value::String("2304".into()) || code.as_u64() == Some(2304)
        })
        .unwrap_or(false)
}

/// Re-encode a vibe-billed body onto the **api** billing bucket: `metadata.call_source` flips
/// from `"vibe_code"` to `"api"`, every other field rides unchanged.
///
/// The measured contract (cited on `inject_vibe_metadata`) makes `call_source` the only
/// bucket-selecting field: `"vibe_code"` draws the subscription's vibe allowance, any other value
/// — or its absence — draws the org's pay-per-token api budget. Nothing else in the block is
/// rewritten: the platform accepted a block that carried only `call_source`, and the identity
/// fields the relay injected describe the same client session the first dial described. Returns
/// `None` when the body does not name `call_source: "vibe_code"`, in which case there is
/// nothing to flip.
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
    outgoing: &[u8],
    tokens: Option<&mr_core::oauth::TokenSet>,
) -> Result<Vec<u8>, &'static str> {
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
    let mut envelope: serde_json::Value = serde_json::from_slice(outgoing)
        .map_err(|_| "Antigravity request must be a JSON envelope")?;
    let object = envelope
        .as_object_mut()
        .ok_or("Antigravity request envelope must be a JSON object")?;
    object.insert("project".into(), serde_json::Value::String(project.into()));
    serde_json::to_vec(&envelope).map_err(|_| "failed to encode Antigravity request envelope")
}

/// A request as the dispatch path needs it: who it is from, what it asks for, and its bytes.
///
/// Bundled into one value because the dispatch path can be re-entered — for a modality fallback —
/// and eight positional arguments make a re-entry easy to get wrong.
struct DispatchRequest {
    /// The shared state.
    app: AppState,
    /// The dialect the client speaks.
    client_dialect: Dialect,
    /// The request method.
    method: Method,
    /// The request URI.
    uri: Uri,
    /// The request headers.
    headers: HeaderMap,
    /// The request body, still unread.
    body: AxumBody,
    /// Whether this request already proved it may run, so the key check is skipped.
    ///
    /// Only the loopback control-plane probe sets this, and the probe handler refuses anything that
    /// did not arrive over the loopback interface. It is not a bypass of the *routing* rules: the
    /// request goes through the same resolution, dialects, accounts and fallbacks a client would.
    pre_authorized: bool,
    /// An authentication outcome computed by the caller, to be enforced by the dispatch path.
    ///
    /// The handlers of the OpenAI-shaped side surfaces (evals, vector stores, the realtime
    /// socket, the batch lane) authenticate the *client* with `authorize_request` before they do
    /// anything else — including when the work they then perform is one or more model calls
    /// through [`dispatch_internal`]. Those calls are the client's requests in every sense that
    /// matters: the client chose the model, the client's quota pays for it, and a key scoped to
    /// certain models has no business grading an eval against a model outside its scope.
    ///
    /// Passing the outcome here — instead of letting it be discarded at the handler's door —
    /// reuses the dispatch path's own enforcement unchanged: model, route and combo scopes are
    /// checked against the resolved route, and metered keys take quota admission exactly as a
    /// socket request would. `None` keeps the historical behaviour for the relay's own requests,
    /// which have no client behind them.
    auth: Option<crate::state::AuthOutcome>,
    /// The provider whose KV-token budget **already** covers this request, when it is not the request
    /// path that reserved it.
    ///
    /// Set by exactly one caller: the batch lane, which reserves an item's KV tokens before it
    /// dispatches the item, because only the lane knows that the item is one of thousands and that its
    /// tokens must not be counted twice. When this names the step the attempt is about to use, the
    /// attempt skips its own reservation — the lane's lease is the one that is dropped and billed — and
    /// a fallback attempt on a *different* provider reserves normally.
    pre_admitted: Option<String>,
    /// The quota admission ticket inherited across modality-fallback re-entries.
    ticket: Option<Arc<crate::quota::QuotaTicket>>,
    /// The resolved client IP address, used when a key enables per-IP rate limiting.
    client_ip: Option<std::net::IpAddr>,
}

/// Run a request through the ordinary dispatch path from inside this process.
///
/// A few of the router's own features need a model answer they are not themselves: a vector store
/// embeds a query, and an eval asks a model a question. Those calls take the same provider
/// selection, retries and translation as any other call, and — when the caller holds an
/// authenticated client key — they take its scopes and quota too.
///
/// `auth` decides what the request is *billed and scoped as*:
///
/// * `Some(outcome)` — a client key stands behind this call. The side-surface handler that
///   authenticated it (an eval run, a vector-store attach, a search) passes the outcome through,
///   and the dispatch path enforces its model/route/combo scopes and admits it against the key's
///   quota exactly as the equivalent socket request would. The key that is not allowed to call a
///   model cannot make the relay call it on its behalf.
/// * `None` — the relay's own request. Nothing is metered and no scope applies, which is the
///   historical behaviour of this lane: an internal probe or a self-embedding has no client
///   behind it.
///
/// The caller supplies the JSON body; the path decides the dialect pivot exactly as it does for a
/// socket request. Errors come back as the response they would have been, so a caller can pass an
/// upstream failure straight through instead of inventing a second error shape.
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
            // The auth outcome, when there is one, is enforced by `dispatch_routed`; this flag
            // only covers the case where nobody is behind the call at all.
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

/// The proxy one upstream attempt must egress through.
pub(crate) struct ProxyChoice {
    /// The endpoint to dial.
    pub(crate) endpoint: ProxyEndpoint,
    /// The lease that keeps this proxy marked in flight.
    ///
    /// It is held for its `Drop`, not for anything it returns: when the attempt ends — served,
    /// failed, or given up on — the lease is dropped and the proxy stops looking busy. The
    /// `least-used` strategy is a tie-break, not a health check.
    _lease: ProxyLease,
}

/// Resolve an assigned egress before sending any upstream data.
pub(crate) fn resolve_proxy(
    app: &AppState,
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    provider: &mr_core::snapshot::ProviderPlan,
    account: &mr_core::snapshot::AccountPlan,
) -> Result<Option<ProxyChoice>, &'static str> {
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
    let endpoint = ProxyEndpoint::from_plan(plan, password.as_deref())
        .map_err(|_| "the assigned proxy configuration is invalid")?;
    Ok(Some(ProxyChoice {
        endpoint,
        _lease: app.relay.proxy_selection().lease(&plan.id),
    }))
}

/// The request path, with the modality-fallback budget and the snapshot generation it may use.
///
/// `fallback_depth` counts the fallbacks already taken. One is the budget: a fallback target that
/// itself cannot carry the request's modality must fail rather than fall back again, because a
/// cycle of defaults would otherwise loop.
///
/// `table` pins the routing table to the generation the original request resolved against. A
/// fallback must not mix a step from one snapshot with a provider from another, so the pinned
/// table is passed down rather than re-read.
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

    // --- Authentication, before anything reads the body. ---
    //
    // The control-plane probe has already been authenticated by its own handler, which refuses
    // every caller that is not on the loopback interface. Representing that as the `Open` outcome
    // is exact: no client key was presented, nothing is metered, and the request is admitted.
    //
    // A side-surface handler that authenticated its client and passed the outcome along is the
    // other case: the outcome is *enforced*, not re-derived — re-reading the key from the headers
    // would find nothing, because the internal dispatch builds its own header set.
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

    // --- The model field, without parsing the JSON. ---
    //
    // A multipart body has no JSON object to scan: audio transcriptions and image edits carry their
    // parameters as form fields. The `model` part is located in the same bytes that will be
    // forwarded, and nothing about the body is rewritten, so the boundary, the file and every other
    // field reach the upstream exactly as the client sent them.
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

    // --- Quota admission, before anything is sent upstream. ---
    //
    // The check is here rather than after the routing lookup because a cap is a property of the
    // *key*, not of the route: a key that is out of budget must be refused whatever model it
    // asked for, and refusing it before the upstream is contacted is the whole point of
    // admitting rather than accounting after the fact.
    //
    // The fallback re-entry inherits the ticket of the request it is retrying, so a reroute is
    // still one admitted request and not two.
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
                    // Caps are configured but none of them binds, so nothing is reserved. The
                    // request is still recorded: token counts, the cache split and the rate are
                    // facts about what was spent, and reporting them cannot depend on whether the
                    // operator happened to set a budget.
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
            // An authenticated key with no caps at all: nothing to enforce, everything to report.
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

    // The client's route decides the pivot the body is read in, and therefore which translation
    // applies. Derived from the path rather than passed in by each handler so that a new route
    // cannot be registered and silently fall through to Chat Completions.
    let route = route_kind_for(uri.path());

    // The borrowed-or-decoded model name. An escaped one (`"a\/b"`) is decoded by the scanner
    // into an owned `Cow` half; everything downstream — scopes, resolution, activity, logging —
    // reads it through the single `&str` binding so neither half is special-cased.
    let Some(model) = requested_model(&head, &bytes) else {
        // Three routes make `model` optional, and a client that omits it is asking for the
        // provider's documented default rather than making an unanswerable request. Those are
        // forwarded by capability, with the bytes already read and the admission already taken, so
        // the request is billed once and the body is not read twice.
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

    // --- Routing lookup. ---
    //
    // The table is pinned for the whole request, and a modality fallback inherits the pinned
    // generation rather than reading a newer one: a fallback must resolve its target against the
    // same snapshot that produced the original step.
    let table = match table {
        Some(pinned) => pinned,
        None => Arc::clone(&*app.relay.table()),
    };
    let resolution = table.snapshot.resolve(model_name);
    let lookup_done = started.elapsed();

    // The level is part of the resolution, not a side channel: `-high` on a model that offers it
    // selects that tier, and `-max` on a model that tops out at `xhigh` is *rerouted* to `xhigh`
    // rather than failing, with the substitution reported so the logs show what actually ran.
    //
    // `level_override` is set only for a combo named *with* a tier (`coding-high`). Each step then
    // runs at that tier rather than at its own model's default, and a step whose model does not
    // offer it falls back to that model's highest — the same substitution rule as a direct name.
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

    // A combo-scoped key may only address one of its combos. A direct provider/model request is
    // outside every combo scope and is refused; the error names the scopes so the operator sees the
    // key's intent rather than a mysterious 403.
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
        // Model and route scopes are enforced here, at the one gate every routed request passes.
        // `ClientKey::permits` is the same predicate `mr key create` documents; not calling it made
        // `--allow-models`/`--allow-routes` cosmetic against every provider lane.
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
    // The request's clock. Refreshed wherever the request sleeps (the rate-limit hold, the
    // inter-round delay), because a cooldown is a comparison against *now*: a pinned clock makes
    // every post-sleep comparison judge the instant the client connected, inflating stated waits
    // by exactly the time the hold spent and telling the client to wait for a reset that has
    // already happened. `attempt_ctx.now_ms` below is the same clock, refreshed in lockstep.
    let mut now_ms = mr_core::ids::now_millis().max(0) as u64;

    // For a direct provider/model request the combo recording helpers do not run, but the request
    // must still be visible in the panel's Recent Request Activity while it is in flight — and a
    // direct request can wait arbitrarily long inside the silent rate-limit hold, so the entry has
    // to begin now, before the first attempt, not when an answer arrives. This guard is attached
    // to whichever response ends the request (success keeps it open for the body's lifetime;
    // every failure path finishes it as failed).
    let mut direct_guard: Option<crate::activity::ActivityGuard> = direct.as_ref().map(|step| {
        app.activity
            .begin("direct", model_name, &participant_id(step), now_ms)
    });

    // --- Debug request logging (default off). ---
    //
    // `debugLogMessages` writes every admitted request's payload and the resolved route to the
    // relay log with a timestamp. Off by default because request bodies are private; when the
    // operator enables it, the payload is the exact bytes the router is about to send, truncated
    // so a long file upload cannot flood the log.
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
        // The payload is private and may contain newlines: escaping them keeps one request to
        // one log line (a body could otherwise forge journal entries for later readers).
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

    // --- Step order. ---
    let mut sticky_index = None;
    let providers = table.snapshot.providers();
    let mut steps: smallvec::SmallVec<[&StepPlan; 8]> = match (combo, direct) {
        (_, Some(step)) => smallvec::smallvec![step],
        (Some(combo), None) => {
            let counter = table.advance_combo_rr(&combo.id);
            // Many steps can share an account. Take one quota reading per account for this
            // ordering decision. Each actual attempt will check the current quota again.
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
                                &app.quota_store,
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

    // Missing providers reach the attempt so it can report a stale snapshot.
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

    // --- Try each step in order, until one answers successfully. ---
    let mut last_failure: Option<Response> = None;
    let quota = app.relay.quota_config();
    let rate_limit_retry = app.relay.rate_limit_retry_config();
    // The model the request should be retried against when no step can carry its modality.
    let mut fallback_target: Option<String> = None;
    // Why the steps were skipped, so a refusal that tried nothing can name the reason instead of
    // assuming a cooldown. Bounded by the number of distinct causes.
    let mut skip_causes: Vec<SkipCause> = Vec::new();
    // The specific reason behind a skip, when it has one worth quoting (a modality refusal names
    // the model and the config key). The first is kept: every step of a combo that cannot carry
    // the media says the same thing, and the first names the model the client asked for.
    let mut skip_notes: Vec<(SkipCause, String)> = Vec::new();

    // What this request is filed under, when it is combo activity at all: the combo it resolved to
    // and the name the client actually sent. A direct model is `None`, so the recording helpers
    // below are no-ops for it — a plain model request is not a combo decision.
    let activity = combo.map(|combo| (combo.name.as_str(), model_name));
    // The last step the relay actually dispatched. Reported when no step answers, so the entry
    // still names a step rather than an empty string.
    let mut attempted: Option<String> = None;

    // The inputs every attempt needs. The same context serves the ordinary chain below and the
    // hedged race, so the two cannot drift apart.
    let mut attempt_ctx = AttemptContext {
        app: &app,
        table: Arc::clone(&table),
        now_ms,
        combo,
        client_scope: auth.key_id().unwrap_or(""),
        client_dialect,
        method: &method,
        headers: &headers,
        // Cloned rather than moved: `RequestHead` stopped being `Copy` when it gained the
        // decoded-model field, and the context outlives this construction — the attempt loop
        // reads `head.wants_stream()` after the context is built.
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
        // Cloned rather than moved: the modality-fallback re-entry below is the same request and has
        // to carry the same reservation, so the original stays in hand after this context is built.
        pre_admitted: pre_admitted.clone(),
    };

    // --- The hedged race. ---
    //
    // A combo whose hedge is enabled races its participants: every participant is dispatched at
    // once, and the winner is the highest-priority participant that produced a usable answer
    // inside the eligibility window.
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
                        // The participants have been tried. The ordinary chain continues with the
                        // steps that were not in the race, so a failed race does not send the
                        // same request to the same provider twice.
                        raced = participants.clone();
                        if activity.is_some() {
                            attempted = participants.last().map(|step| participant_id(step));
                        }
                    }
                }
            }
        }
    }

    // Set when a step was refused with a rate limit and the silent-retry budget ran out: the
    // combo must stop here. A rate limit is not a reason to spend the next provider on the same
    // throttle, so the request ends with the 429 instead of advancing — **unless** a later combo
    // step can serve it right now. A combo exists to survive a provider that is throttled:
    // parking the request on a 429 while a sibling provider stands ready hides that survival, so
    // when a later step has a usable account the request fails over to it instead. The hold only
    // applies when this step is the request's only option.
    //
    // A **priority** combo is the exception: its order is absolute, so it exhausts the current
    // step's quota before spending the next one. A throttled or exhausted step is held silently
    // for its recovery budget (bounded by the configured ceilings) and only then fails the combo
    // over — otherwise the preferred provider would be skipped the instant a backup can serve,
    // and its remaining windows would rot while the fallback burns the wrong quota.
    let priority_exhausts_step =
        matches!(combo, Some(c) if c.strategy == mr_core::ComboStrategy::Priority);
    let mut stop_advancing = false;

    // max_retries is the operator budget for a whole combo attempt: extra passes over the
    // step list after a pass comes back empty-handed. It was compiled into the plan,
    // validated and shown in the panel, but never read here, so a combo configured to
    // retry four times behaved exactly like one configured to retry never.
    // retry_delay_ms is the pause between passes: the failure a retry is meant to survive
    // is transient, and an immediate second pass hammers an upstream that is already unhappy.
    let max_retries = combo.map_or(0, |c| c.max_retries);
    let retry_delay_ms = combo.map_or(0, |c| c.retry_delay_ms);
    let mut round: u8 = 0;
    'rounds: loop {
        // Set when this pass actually slept on a hold. A retry re-runs the same steps
        // against the same accounts, so a pass that already spent the hold budget would
        // spend it a second time for one recovery window -- doubling the client wait for
        // an answer that never came. A pass that paid the wait must not repeat it.
        let mut waited_this_pass = false;
        for (step_index, step) in steps.iter().enumerate() {
            // A step that was in the race has already been tried.
            if raced.iter().any(|tried| std::ptr::eq(*tried, *step)) {
                continue;
            }
            // Whether any *later* combo step can serve this request right now, judged against the
            // same view the attempts use — cooldowns and the declared-quota ledger. When true, a
            // rate-limited or parked step must not end the request or hold it: the loop continues to
            // the step that can answer.
            //
            // This is recomputed on every visit inside the hold loop below, against the live clock:
            // a sibling step's cooldown can expire *while this step is parked* (a 429 absorbed for
            // eleven seconds is eleven seconds in which a sibling's per-minute window may have turned
            // over), and a `later_available` frozen at arrival would keep the request parked on this
            // provider for the whole hold budget while the sibling that could answer sits unused.
            // The closure is closed over `step_index`, so each step judges only the steps after it.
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
            // One step can hold several accounts, and an account that is throttled or spent is not a
            // failed *step*: the sibling accounts are still there to serve the request. The attempt
            // cools the account it used down before returning, so retrying the same step resolves its
            // candidates again and lands on the next account. Bounded by the number of accounts, so a
            // provider whose every account refuses costs one attempt each and then falls through to
            // the next step as before.
            let mut attempt =
                attempt_step_across_accounts(&attempt_ctx, step, is_sticky, false).await;

            // Silent rate-limit handling. A throttled account is not dead: the request must neither
            // surface the 429 nor advance to another combo step. Try sibling accounts first, then wait
            // and retry this provider indefinitely until one succeeds. Set `enabled: false` to return
            // the upstream 429 immediately. Google/Vertex's RESOURCE_EXHAUSTED wording is ambiguous
            // between exhausted quota and a temporary cooldown, so it is treated as an account-local
            // cooldown: siblings can serve, and if none can, this request remains parked.
            if rate_limit_retry.enabled {
                let mut absorbing = false;
                let mut patience_started = std::time::Instant::now();
                // The hard ceiling on the whole hold: the silent-retry cycles below otherwise wait
                // forever on a provider that is permanently throttled, which looks like a dead
                // request to the client and stalls a combo's failover. Bound the total time this
                // request may spend parked on a 429.
                let total_hold_started = std::time::Instant::now();
                // The wait horizon: the configured budget, extended to honor a stated recovery
                // (`Retry-After`) up to `max_stated_wait_ms`. A provider that says "retry after 35s"
                // is telling the truth; surfacing the 429 the moment that outlives a short default
                // budget would defeat silent handling.
                let mut wait_horizon_ms = rate_limit_retry.max_wait_ms;
                // The unstated-429 poll backoff. A provider that names no reset (antigravity answers a
                // bare `RESOURCE_EXHAUSTED`) is re-probed on a schedule that grows from the poll
                // interval toward the per-attempt horizon, instead of being hit at full rate for the
                // whole ceiling. Zero means "no unstated refusal seen yet".
                let mut unstated_poll_ms: u64 = 0;
                'patience: loop {
                    // Only a refusal the hold could absorb sits here: a success — or any other
                    // state — leaves immediately, so the failover log below never fires for a
                    // request that was answered.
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
                    // A later combo step can serve this request right now: do not park it on this
                    // provider's refusal. Break out so the outer loop fails over to the available
                    // step; this step will be retried by later requests once it recovers. The
                    // reason is named honestly — a rate limit reads differently from a request
                    // the upstream refused to parse. A priority combo skips this escape: it
                    // exhausts the current step's quota first and only advances after its hold
                    // budget is spent (see priority_exhausts_step).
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
                    // The hold ceiling is shorter when a later step can serve the request right now.
                    // Waiting on a throttle is only worth it when there is nowhere better to be: with
                    // a healthy sibling available, a hold that outlasts a few poll intervals has
                    // already spent more of the client's time than failing over would have cost.
                    //
                    // A step with nothing behind it keeps the operator's full `max_total_hold_ms`:
                    // ending that hold early would turn a recoverable rate-limit window into an
                    // error at the client. The operator bounds the wait in settings (120s default).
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
                    // The holdoff the upstream itself stated (`Retry-After` or a body reset), if
                    // any. It also extends the patience horizon so the request sleeps straight to
                    // the window instead of treating that wait as a timeout to surface.
                    let stated_wait = match &attempt {
                        Attempt::Failed { holdoff_ms, .. } => *holdoff_ms,
                        _ => None,
                    };
                    if let Some(stated) = stated_wait {
                        let capped = stated.min(rate_limit_retry.max_stated_wait_ms);
                        wait_horizon_ms = wait_horizon_ms.max(capped);
                    }
                    // Quota exhaustion (402, spent-balance and exhausted-window refusals) is NOT a
                    // throttle: waiting cannot restore a balance or a window, so a request must
                    // fail over to the next step rather than hold silently. Only RateLimited holds.
                    {
                        // A skip's verdict, computed against this step's own accounts (the
                        // scoped test below) and reused by the log classification, so the two
                        // never disagree. A `None` means the attempt was not a skip, and the
                        // classification falls back to the response's own status.
                        let mut skip_quota_exhausted: Option<bool> = None;
                        let quota_exhausted = match &attempt {
                            Attempt::Failed {
                                response: Some(resp),
                                ..
                            } if matches!(resp.status(), StatusCode::PAYMENT_REQUIRED) => true,
                            // Every other shape is first checked against the attempt's own
                            // bookkeeping: a FAILED attempt whose response exists carries the
                            // status the caller already classified when it built the failure.
                            // The `advance_step` flag is false only for a RateLimited throttle
                            // (which must hold), and true for everything else — spent quota, bad
                            // credential, transport error — so it is the direct failover signal.
                            Attempt::Failed { advance_step, .. } => *advance_step,
                            Attempt::Skip {
                                cause: SkipCause::NoUsableAccount,
                                ..
                            } => {
                                // Every account of THIS STEP parked as QuotaExhausted (402 /
                                // spent balance): waiting cannot restore a balance or a window,
                                // so fail over rather than hold. A skip parked by a throttle
                                // still holds. The scan is scoped to this step's provider and
                                // model — a global scan let one unrelated spent account
                                // anywhere in the health map turn every later skip into
                                // "quota exhausted", so a plain antigravity throttle was
                                // reported as spend and surfaced instead of being held.
                                // A cooldown key is the bare account id for an account-wide park,
                                // `account_id\x1fmodel` for a model on one credential, and
                                // `\x1eprovider\x1fmodel` for a model across a provider. Only an
                                // account that belongs to THIS step counts, so the match is by
                                // membership in the step's own account list plus the provider-wide
                                // shape for this model.
                                let provider_sep = '\u{1e}';
                                let scope_sep = '\u{1f}';
                                let provider_model = format!(
                                    "{provider_sep}{}{scope_sep}{}",
                                    step.provider_id, step.model
                                );
                                // "All parked" means every account of this step is parked, not that
                                // *one* of them is. The difference is a whole provider going dark: a
                                // step with three accounts where one is genuinely spent (402) and two
                                // are throttled (429, quota intact) was read as exhausted here, so the
                                // request failed over instead of holding the eleven seconds those
                                // throttled siblings needed. Live on sailresearch (2026-12-04): one
                                // credits_exhausted key silenced two per-minute-limited accounts that
                                // were answering again seconds later.
                                let accounts = table
                                    .snapshot
                                    .providers()
                                    .get(step.provider_index as usize)
                                    .map(|p| p.accounts.as_slice())
                                    .unwrap_or(&[]);
                                let health = app.health.view();
                                // The provider-wide key for this model parks every account at once.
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
                                // A step is exhausted only when it has no unparked account left.
                                // An empty account list can serve nothing, so it counts as parked.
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
                            // A 402, or an account sweep parked by one, is genuine quota
                            // exhaustion: waiting cannot restore a balance or a window. Every
                            // other advance_step failure is a refusal of *this* step — a request
                            // shape the upstream rejects, a credential it refuses, a broken
                            // transport — not a balance matter: the next combo step may accept
                            // exactly what this one refused. Log the two cases honestly; both
                            // fail over.
                            //
                            // The skip case reuses the step-scoped verdict computed above. A
                            // second, global scan of the health map was wrong in exactly the way
                            // the scoped test's comment describes: one unrelated spent account
                            // anywhere in the map turned this log line into "quota exhausted"
                            // for a step whose own accounts were merely throttled, so the
                            // journal named a spend that never happened.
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
                        // RESOURCE_EXHAUSTED is not a throttle to sit on: it is the reset-aware
                        // failover signal, and the account sweep has already tried every sibling.
                        // Break out so the failure advances to the next combo step instead of
                        // parking this request on a provider whose windows are all exhausted. A
                        // priority combo exhausts this step first: Google/Vertex windows recover on
                        // their own schedule, so hold and retry within the budget instead.
                        Attempt::Failed {
                            resource_exhausted: true,
                            response,
                            ..
                        } => {
                            // RESOURCE_EXHAUSTED is ambiguous: Google answers it for a *spent window*
                            // (waiting cannot help) and also for a *short per-minute throttle* (waiting
                            // is exactly right). The status separates them. A 429 is a throttle — the
                            // account is not spent, it is being rate-limited right now — so it is held
                            // and re-probed inside the silent-retry budget, bounded by
                            // `max_total_hold_ms` so a genuinely dead provider still surfaces instead of
                            // hanging. Everything else that carries the code (a 402, a 403) is a real
                            // refusal and fails over.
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
                        // A refusal the attempt itself marked as non-advancing is, by that flag's own
                        // contract, a throttle: `advance_step` is false only for RateLimited. Holding
                        // is the right answer for every one of them, whatever status carried it. A
                        // 429 reaches the arm above for its `retry-after`; a Google
                        // `503 MODEL_CAPACITY_EXHAUSTED` reaches this one, and without it the generic
                        // `_ => break 'patience` ended the hold on the first refusal — the request
                        // failed in 0.7 s while the pool it wanted refilled in about a second.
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
                        // Every account of this step is cooling down — the same condition as above, just
                        // learned from the health map instead of from a fresh refusal. The log is not
                        // cosmetic: a skip produced no upstream trace at all, so an operator watching
                        // the journal would see two minutes of silence between one step's refusal and
                        // the next step's attempt — the exact window the 2026-11-26 good-subagent
                        // compaction diagnosis stalled on. Name the step and the live parks so the
                        // silence reads as a wait, not as a lost request.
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
                        // A priority combo exhausts the step before moving on: keep holding and
                        // retrying past the first narrow budget, all the way to the total-hold
                        // ceiling checked above — the next step is not spent while this one can
                        // still recover. Every other strategy surfaces or fails over here.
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
                    // With a stated recovery, sleep straight to it. An unstated refusal is polled on a
                    // growing schedule: the first retry is prompt (the poll interval), and each later
                    // one doubles toward the per-attempt horizon, so a provider that names no reset is
                    // probed a handful of times rather than hundreds while the request is held.
                    let sleep_ms = if let Some(stated) = stated_wait {
                        // A stated recovery names a real window, and sleeping straight to it is the
                        // whole point: the account is *known* to be free at that instant. But the hold
                        // ceiling is a promise about when the client hears something, so a stated wait
                        // longer than the silent budget does not extend the wait — the request surfaces
                        // at the ceiling as it always did.
                        stated.min(hold_ceiling_ms).min(remaining)
                    } else {
                        if unstated_poll_ms == 0 {
                            unstated_poll_ms = rate_limit_retry.poll_interval_ms.max(1);
                        }
                        let wait = unstated_poll_ms.min(rate_limit_retry.max_wait_ms);
                        unstated_poll_ms = unstated_poll_ms.saturating_mul(2);
                        remaining.min(wait)
                    };
                    // The ceiling is a promise about when the client hears something, so the sleep has
                    // to respect it too. Without this the loop overshoots by one whole poll: the
                    // ceiling is only checked at the top, so a request with 14.9 s spent could still
                    // sleep a further 10 s before noticing. Measured on the scratch harness
                    // (2026-11-29): a 15 s ceiling surfaced at 20.0 s for exactly this reason.
                    let hold_left = hold_ceiling_ms
                        .saturating_sub(total_hold_started.elapsed().as_millis() as u64);
                    if hold_left == 0 {
                        // Nothing left to spend, and the top of the loop is about to say so. Break
                        // here rather than sleeping zero and dialling once more: that dial would be a
                        // real upstream request made purely to be thrown away.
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
                    // The wait just spent real time, so the clock the selection reads has to move with
                    // it. `now_ms` is taken once per request, and a cooldown is a comparison against
                    // it: with a frozen clock a park never elapses, however long the loop sleeps, so
                    // the re-probe kept skipping exactly the account whose reset it was waiting for
                    // and the request burned the whole hold ceiling instead of taking the recovery it
                    // had already paid for. Re-read the clock here, where the waiting happened. The
                    // request-scoped `now_ms` moves with it, so every later comparison — the
                    // terminal wait_secs, the Retry-After header, the last-resort reset test —
                    // judges the same instant instead of the moment the client connected.
                    now_ms = mr_core::ids::now_millis().max(0) as u64;
                    attempt_ctx.now_ms = now_ms;
                    // Re-probe with cooldowns ignored: the whole point of the wait is to *test* the
                    // recovery, and a selection that respects the prediction would skip the cooling
                    // account and learn nothing. The polling budget is the bound on how often.
                    attempt =
                        attempt_step_across_accounts(&attempt_ctx, step, is_sticky, true).await;
                }
            }
            match attempt {
                Attempt::Answer(response) => {
                    // A non-hedge step has no replacement, but the body still needs to be buffered to
                    // event boundaries so that a mid-stream death never hands the client half a frame.
                    // `announceable` names the *client's* streaming intent: when the upstream's SSE
                    // response omits Content-Type, this is the only thing that tells recovery the body
                    // can carry a boundary — without it, blank-line buffering and a `restart` splice
                    // were both disabled for a client that was streaming all along.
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
                        // A rate-limited step does not end the combo when a later step can serve the
                        // request right now: the throttled provider recovers on its own schedule, and
                        // the request should be answered by the sibling that is available instead of
                        // failing or parking. `stop_advancing` only applies when this step is the
                        // request's only option.
                        // Re-judged against the live clock: this arm runs *after* the step may have held for
                        // its whole budget, so a sibling that was parked when the pass started can be usable
                        // now. The pass-start verdict would end the request on a 429 while the step that
                        // could answer it stood idle.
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
                // Terminal for the request, not merely for this pass: set when no later step
                // could serve and the hold budget is spent, so re-running the list would ask the
                // same question of the same accounts and add a whole hold per retry.
                break 'rounds;
            }
        }

        // The pass ended without serving the request. Retry the whole list when the
        // operator asked for it and budget remains; the accounts that failed have cooled
        // down by then, so the next pass sees a different, smaller candidate set.
        if round >= max_retries || waited_this_pass {
            break 'rounds;
        }
        round += 1;
        if retry_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(retry_delay_ms)).await;
        }
        // The clock moved again; the next pass must judge cooldowns against now. The
        // request-scoped `now_ms` moves with it for the same reason as the hold loop's refresh.
        now_ms = mr_core::ids::now_millis().max(0) as u64;
        attempt_ctx.now_ms = now_ms;
    }

    // A rate limit held past the silent-retry budget: end the request with the refusal (the
    // upstream's own 429, or the relay's with the earliest known recovery) instead of trying
    // further combo steps or rerouting on modality.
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

    // No step could carry the request's modality. The configured default names a model that can,
    // so the request is retried against it — as a **complete** reroute: the target is resolved
    // against the same snapshot, with its own provider, account, credential, URL, dialect and
    // headers. Rewriting only the model string and sending it to the original provider would be
    // a silent misroute, which is why the retry goes back through the whole request path.
    if let Some(target) = fallback_target {
        if fallback_depth == 0 {
            // A default that names no known model cannot be routed. Saying so is more useful than
            // letting the retry fail with a 404 for a model the client never asked for.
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
                // The retry goes through a boxed call: an async function that calls itself has an
                // infinitely recursive future type, so the one re-entry point is made through a
                // `BoxFuture`. The allocation happens only on the rare fallback path.
                drop(steps);
                return dispatch_routed_boxed(
                    DispatchRequest {
                        app,
                        client_dialect,
                        method,
                        uri,
                        headers,
                        body: AxumBody::from(retry_body),
                        // The re-entry is the same request, so it keeps whatever authorization
                        // the original carried: the control-plane probe's, and — more
                        // importantly — a side-surface client key, whose scopes and quota
                        // must survive the reroute exactly as they would on the direct path.
                        pre_authorized,
                        auth: Some(auth.clone()),
                        // And the same KV-token reservation, which the batch lane made for this item
                        // before dispatching it in the first place. Cloned because the request that
                        // is still in hand owns the original value.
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

    // Every step was skipped because its accounts are cooling down. A cooldown is a prediction
    // about the near future, not a fact about now, and refusing the request without trying
    // anything is the worst of the available answers: the operator sees a combo that died
    // instantly while the provider was fine. The step that recovers soonest is tried anyway, and
    // its answer — or its real error — is what the client gets.
    //
    // The retry runs *across the step's cooling accounts*, not just on the first of them. A
    // cooldown says nothing about the present — an operator tops an account up, a window resets
    // out of band — and trying only the config-first account meant that account absorbed every
    // last-resort request while a fixed sibling sat untried until its own park expired. Each
    // failure names the account it used, and the next attempt excludes it, so one request sweeps
    // the cooling accounts in recovery order and stops at the first that answers. Bounded by the
    // number of accounts, like the main loop's account retry.
    let recovery = last_failure
        .is_none()
        .then(|| last_resort_step(&app, &table, &steps, &raced, now_ms))
        .flatten();
    // Bound a last-resort dial by that route's reset. An unrelated provider's
    // short throttle cannot make a spent account in this combo worth retrying.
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
                    // Moved out below by re-matching; the borrow here ends before the move.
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

    // Every step was tried. Where a provider gave a specific error, that is more informative than
    // anything synthesized here, so it is returned. Where the accounts were the problem, the answer
    // is our own 429 with the earliest known recovery.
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
            // Every step was skipped for the same non-recoverable reason: no step can carry the
            // media this request contains and no `routing.defaults` entry rescues it. That is a
            // request problem, not a wait, so it answers 400 with the exact text naming the
            // offending model and the setting that fixes it — the same message a single-step
            // request has always received, now produced only after the whole combo declined.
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
            // The wait is named in the message, not only in `Retry-After`. A header is invisible to
            // whoever reads the error body, and "cooling down" without a duration reads as broken:
            // the operator cannot tell a four-second backoff from a four-day one.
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

/// A duration in the units a person reads, for a message that has to stay short.
///
/// One unit of detail below the largest: an hour and four minutes is `1h 4m`, not `3844s`, because
/// the reader's question is "should I wait, or should I go and fix something".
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

/// A boxed call to [`dispatch_routed`], for the one place that re-enters it.
///
/// An async function that calls itself has an infinitely recursive future type, which the compiler
/// cannot lay out. Routing the recursive call through a `BoxFuture` gives it a concrete type at
/// that point, so the recursion terminates in the type system.
fn dispatch_routed_boxed(
    request: DispatchRequest,
    fallback_depth: u8,
    table: Option<Arc<RouteTable>>,
) -> futures_util::future::BoxFuture<'static, Response> {
    Box::pin(dispatch_routed(request, fallback_depth, table))
}

/// Why one step was skipped, so the terminal refusal can name the real cause.
///
/// Before this existed every skipped step was attributed to a cooldown, which is only true for one
/// of the four reasons a step can be skipped. A request whose provider had disappeared from the
/// loaded snapshot was told to wait for accounts to recover; a request whose route could not carry
/// its modality was told the same. Both send an operator to the wrong state, and the second one
/// hides a route that will never serve that modality no matter how long it waits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SkipCause {
    /// The step's provider index does not resolve in the loaded snapshot.
    ProviderMissing,
    /// No account of the step can serve the model right now.
    NoUsableAccount,
    /// The step's selected accounts exclude this model through configured access rules.
    ModelNotAllowed,
    /// The step's provider declares it cannot carry the request's input modality.
    UnsupportedModality,
    /// The step's provider does not declare the capability this route requires.
    UnsupportedCapability,
    /// The step's base URL and route path do not form an absolute URL.
    UnbuildableUrl,
    /// The step's rental deployment has spent its declared monthly cap: every account of the
    /// provider is out until the calendar month turns over.
    SpendCapExceeded,
}

impl SkipCause {
    /// The clause this cause contributes to the terminal refusal, in the operator's terms.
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

/// The sentence a request gets when every step was skipped, naming each distinct cause once.
///
/// `wait_secs` is the earliest known recovery, and is only apposite when an account is actually
/// cooling down: a missing provider or an unbuildable URL does not recover with time, so appending a
/// wait to it would promise something the relay cannot know. `parks` is the live cooldown census,
/// rendered as a per-reason account count so the operator can see *what kind* of wall this is (a
/// 34-minute stated provider window reads differently from eleven 15-minute auth parks) instead of
/// one opaque number.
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

/// Summarize cooldowns for accounts eligible for the requested steps, counting each account once.
/// Only self-healing cooldowns contribute a retry delay.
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

/// A stable per-step key for the account round-robin counter.
///
/// The counter is per step rather than per provider so that two steps on one provider do not advance
/// each other's position — otherwise adding a second step would silently change which key the first
/// one uses.
/// What one attempt at a step produced.
enum Attempt {
    /// The step was not usable; the caller should try the next one.
    Skip {
        /// Whether the sticky preference was cleared by this attempt.
        sticky_cleared: bool,
        /// The configured default to retry against, when the step could not carry the modality.
        fallback_target: Option<String>,
        /// Why the step was skipped, so the terminal refusal can say it.
        cause: SkipCause,
        /// A specific, already-formatted reason when the cause has one worth quoting.
        ///
        /// A modality refusal is the case that needs it: "the request contains an image but
        /// model `x` does not accept images" names both the offending model and the config key
        /// that fixes it, and a combo in which *every* step refused the media must report that
        /// rather than a generic cooldown. `None` for the causes whose `clause()` already says
        /// everything useful.
        note: Option<String>,
    },
    /// The step answered with a success; the response is ready for the client.
    Answer(Response),
    /// The step failed, but the request is still viable: the caller should try the next step.
    Failed {
        /// The failure response, when there is one to show the client.
        response: Option<Response>,
        /// Whether the refusal is Google/Vertex-style RESOURCE_EXHAUSTED, the reset-aware
        /// failover signal. Carried on the attempt so the silent-429 patience can tell a
        /// throttle to sit out from an exhaustion to fail over past: both are status 429, and
        /// only the body distinguishes them.
        resource_exhausted: bool,
        /// The account this attempt used, when it got that far.
        ///
        /// The last-resort retry loop carries these so it never dials the same cooling account
        /// twice in one request: without the id, "try the next cooling account" has nothing to
        /// exclude, and the loop would hammer the config-first account it already failed on.
        account: Option<mr_core::ids::AccountId>,
        /// How long the upstream explicitly asked the caller to wait before retrying, from
        /// `Retry-After` or a recovery instant in the refusal body. `None` when the refusal stated
        /// no holdoff; the hold loop then polls on its own backoff.
        holdoff_ms: Option<u64>,
        /// Whether the sticky preference was cleared by this attempt.
        sticky_cleared: bool,
        /// Whether trying this same step on **another of its accounts** could plausibly succeed.
        ///
        /// `true` for the failures that are a property of one credential or one moment — a spent
        /// window, a throttled key, an unreachable host — because the sibling accounts are still
        /// there and a provider holding several must not fail a request the second one can serve.
        ///
        /// `false` for the failures that are a property of the *request*: a malformed body, a path
        /// the upstream does not have, a refusal of the endpoint itself. Re-sending the same bytes
        /// to the same step under a different credential cannot change that answer, so retrying
        /// only burns an attempt and delays the step the combo configured for exactly this case.
        retry_accounts: bool,
        /// Whether the caller should continue to the next combo step after this failure.
        ///
        /// `false` for a rate limit: the provider is throttled, not dead, and advancing would
        /// spend the next step on a limit the whole provider shares. The caller absorbs the 429
        /// (waiting and retrying, when configured) and only surfaces it if the limit persists —
        /// it never advances the combo for a throttle. Every other failure — spent quota, bad
        /// credential, transport error — advances, so a combo still survives what it exists to
        /// survive.
        advance_step: bool,
    },
    /// The step failed in a way that ends the request rather than the attempt.
    Fatal {
        /// The response to send the client.
        response: Response,
    },
}

/// The inputs one attempt at a step needs.
///
/// Grouped into a struct because an attempt runs in more than one place — the ordinary sequential
/// fallback and the hedged race — and a function with twenty parameters is not reviewable.
struct AttemptContext<'a> {
    /// The relay's shared state.
    app: &'a AppState,
    /// The routing table the request is pinned to.
    table: Arc<RouteTable>,
    /// The wall clock the account selection uses.
    now_ms: u64,
    /// The combo the request resolved to, when it resolved to one.
    combo: Option<&'a mr_core::snapshot::ComboPlan>,
    /// Authenticated client key ID; open instances share an anonymous scope.
    client_scope: &'a str,
    /// The dialect the client speaks.
    client_dialect: Dialect,
    /// The client's method.
    method: &'a Method,
    /// The client's headers.
    headers: &'a HeaderMap,
    /// What the body scan found.
    head: RequestHead,
    /// The request body, as received.
    bytes: &'a Bytes,
    /// The model the client asked for.
    model_name: &'a str,
    /// The route the client asked for.
    route: RouteKind,
    /// The request URI.
    uri: &'a Uri,
    /// The reasoning level the client asked for, if any.
    level_override: Option<ReasoningLevel>,
    /// The quota settings the cooldown calculation uses.
    quota: &'a mr_core::config::QuotaConfig,
    /// The admission ticket for this request, when the key is metered.
    ticket: Option<Arc<crate::quota::QuotaTicket>>,
    /// When the request started.
    started: std::time::Instant,
    /// How long authentication took.
    auth_done: std::time::Duration,
    /// How long the body scan took.
    scan_done: std::time::Duration,
    /// How long the route lookup took.
    lookup_done: std::time::Duration,
    /// The combo step the sticky preference points at, when there is one.
    sticky_index: Option<usize>,
    /// The provider whose KV budget the caller already reserved, when it did. See
    /// [`DispatchRequest::pre_admitted`].
    pre_admitted: Option<String>,
}

/// What one candidate account can contribute to an attempt.
///
/// The distinction is the whole point of this type: a credential that cannot be resolved is a
/// statement about *one account*, so it moves the step to its next candidate, while a vault that
/// cannot be read is a statement about the relay and ends the request.
pub(crate) enum AccountCredential {
    /// The account can serve. `credential` is what goes on the wire, if anything.
    Usable {
        credential: Option<String>,
        /// Platform-specific headers an OAuth credential contributes, beyond its bearer token.
        oauth_headers: Vec<(HeaderName, HeaderValue)>,
        /// The full token set, for the steps that need more than the access token itself.
        oauth_tokens: Option<mr_core::oauth::TokenSet>,
    },
    /// This account's credential cannot be used; the step should try its next candidate.
    Unusable(CredentialMiss),
    /// The vault could not be read at all, so no account's credential can be judged.
    VaultUnreadable(mr_core::error::Error),
}

/// Why one account's credential could not be used.
pub(crate) enum CredentialMiss {
    /// Nothing is stored under the account's vault reference — the normal state between adding an
    /// account and attaching its key, and not something waiting can fix.
    Missing,
    /// Something is referenced but cannot be turned into a usable credential: the OAuth metadata is
    /// missing or mismatched, the platform is not in this build, or the refresh was rejected.
    Unusable,
}

/// The result of looking an account's static credential up in the vault.
enum StoredCredential {
    /// A value is stored under the reference.
    Found(String),
    /// Nothing is stored under it, or the account names no reference at all.
    Miss,
}

/// Look up one account's static credential, giving a miss a second look at the file.
///
/// The relay's vault is a snapshot taken when the process started, while the panel and `mr` write
/// credentials into that same vault at any moment — so "nothing under this reference" can simply
/// mean "nothing there when we started". Re-reading once turns a permanent-looking failure into a
/// credential that works as soon as it is added, without waiting for a restart nobody knows to
/// perform. A vault that cannot be read at all is reported as such rather than as a missing secret:
/// that is a statement about the relay, not about this account.
///
/// A compiled static account always names a vault slot — `account_plan` resolves the conventional
/// id for it — so an account with no reference at all has nothing to attach, which is the same
/// problem as a reference with nothing stored under it.
fn stored_credential(
    app: &AppState,
    account: &mr_core::snapshot::AccountPlan,
) -> Result<StoredCredential, mr_core::error::Error> {
    let Some(id) = account.secret_ref.as_deref() else {
        return Ok(StoredCredential::Miss);
    };
    match app.vault.get(id) {
        Ok(Some(value)) => Ok(StoredCredential::Found(value)),
        Ok(None) => match app.vault.refreshed() {
            Ok(fresh) => match fresh.get(id) {
                Ok(Some(value)) => {
                    tracing::info!(
                        account = %account.id,
                        "credential was stored after the relay started; using it"
                    );
                    Ok(StoredCredential::Found(value))
                }
                Ok(None) => Ok(StoredCredential::Miss),
                // The file could not be re-read at all: that is a vault problem, not a missing
                // secret, and it is reported as such.
                Err(e) => Err(e),
            },
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

/// Whether a step's auth kind can be attached to a request that carries **no** credential.
///
/// Only [`AuthKind::Bearer`] can, and it is the same exemption `Provider::validate` makes when it
/// allows an account with nothing attached: a local llama.cpp or Ollama server accepts requests with
/// no credential at all, and a provider pointed at one is configured with an account that has no
/// secret. Every other auth kind names a header, a query parameter or a platform that exists to
/// *carry* a value, so a request without one would be rejected upstream as a malformed request; for
/// those, an account with nothing attached stays the refusal it is today. This is deliberately a
/// property of the auth kind alone — no provider id, host or base URL is consulted, so it holds for
/// any provider configured this way.
fn auth_tolerates_no_credential(auth: &AuthKind) -> bool {
    matches!(auth, AuthKind::Bearer)
}

/// Whether this account was configured with no credential of its own at all.
///
/// `Provider::validate` treats "an account with no credential" as a choice an operator is allowed to
/// make for a bearer-token provider, and on that side of the line the test is easy: the account has
/// neither a `secret_ref` nor an `oauth_ref` in the configuration. The relay only ever sees the
/// compiled plan, where the compiler has already resolved a missing `secret_ref` to the
/// conventional [`mr_core::secret::account_secret_id`] slot — the same path `mr account add` writes
/// to. So the configuration's `None` has to be recognised indirectly: an account whose reference is
/// *nothing but* that conventional fallback was never given a credential of its own, while one that
/// names a slot of its own was.
///
/// This is why the distinction matters rather than being pedantic. An account that names its own
/// slot and has nothing stored under it is an account someone is still going to fill in — the step
/// must step over it and go on to a sibling that does have a credential, which is what the
/// `provider/{id}/account/{label}-credential` tests pin. An account that was never given a
/// reference at all is the local-server case, and it is the only one of the two that may run with no
/// credential.
///
/// No provider id, host, base URL or model is consulted — only whether the reference is the
/// compiler's own fallback for this account, so nothing here is specific to any upstream.
fn account_names_no_own_slot(provider_id: &str, account: &mr_core::snapshot::AccountPlan) -> bool {
    let conventional = mr_core::secret::account_secret_id(provider_id, account.id.as_str());
    account.secret_ref.as_deref() == Some(conventional.as_str())
}

/// Resolve one account's credential, without treating a missing one as an error.
///
/// Separate from [`attempt_step`] so each per-account case — a missing secret, an OAuth reference
/// with no metadata, a refresh the provider rejected — can be exercised without a live upstream.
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

/// Resolve one account's credential for a request that has no model step, such as the Freecode
/// workspace and monetization routes. `provider_id` and `model` are used only for cooldown keys and
/// logs.
pub(crate) async fn account_credential_for(
    app: &AppState,
    provider_id: &str,
    model: &str,
    auth: &AuthKind,
    account: &mr_core::snapshot::AccountPlan,
) -> AccountCredential {
    let Some(oauth_ref) = account.oauth_ref.as_deref() else {
        // Both halves are required: the step's auth kind has to be one that a credential-less
        // request is valid for, *and* the account has to be one that was configured with no
        // credential. Either alone would take the `Authorization` header away from requests that
        // are supposed to keep it.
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
            // A provider whose account needs no credential serves this account with no credential
            // at all, and the request goes upstream with no `Authorization` header — `apply_auth`
            // attaches nothing for a `None` credential rather than sending an empty header, which
            // the upstream would reject as malformed. Nothing is logged as a warning either, because
            // for such a provider this is the configured, intended state and not a fault to fix.
            StoredCredential::Miss if usable_without_credential => AccountCredential::Usable {
                credential: None,
                oauth_headers: Vec::new(),
                oauth_tokens: None,
            },
            // Nothing stored, and an account that has a vault slot of its own to be filled: the
            // operator has an account that cannot serve yet. Naming it is what sends them to the
            // account that needs a key.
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
    let record = match app.oauth_store.get_oauth_credential(&oauth_id) {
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
            // A refresh the provider rejected is this account's problem. A sibling account may
            // hold a credential that works, so the step moves on rather than failing outright.
            // The dead credential is also parked under AuthFailed: it will not recover by
            // retrying, and without the park every subsequent request pays an external refresh
            // dial for an account that cannot serve until repaired.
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

/// The client-facing reason a step had candidate accounts but no usable credential among them.
///
/// Both causes are reported rather than only the first, because one step can mix them and naming a
/// single one would describe a different problem from the one that exists. Shared with the
/// realtime socket's credential loop — the two surfaces must give the operator the same
/// instruction, because it is the same problem.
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

/// Run one attempt at one step.
///
/// This is the body of the step loop, extracted so that the same code can run in the ordinary
/// sequential fallback and in the hedged race, where several attempts run at once. The two paths
/// must not differ in any way that matters: a race that dispatched requests slightly differently
/// from the sequential path would be a race nobody could reason about.
///
/// The `is_sticky_step` flag says whether this step is the one the combo's sticky preference
/// points at. A step that turns out to be unusable clears that preference, which is why the
/// outcome carries a `sticky_cleared` flag rather than the caller deciding it.
/// The client's own conversation marker, when it sent one as a header.
///
/// Codex keys its prompt cache on `prompt_cache_key`, and the official CLI sends its conversation
/// id as `session-id` on every request; a generic client tends to use `x-session-id`. Passing the
/// client's own marker through is the whole of the affinity the upstream needs — inventing one here
/// would either fold two unrelated conversations into one cache bucket or hand the provider a
/// session the client cannot keep stable across its own turns.
fn client_session_hint(headers: &HeaderMap) -> Option<&str> {
    /// The headers a client is known to use for this. Order is preference, not priority.
    const NAMES: [&str; 2] = ["session-id", "x-session-id"];
    /// Past this a header is not an id a provider can key anything on, and forwarding it would
    /// only put an arbitrary-length string in front of the upstream's validation.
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

/// Run one attempt at one step, retrying across the step's sibling accounts while a failure says
/// another credential could plausibly answer.
///
/// This is the account-retry loop of the ordinary sequential path, extracted so the silent
/// rate-limit patience can re-run the same loop after waiting for a recovery.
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
    // Preserve a throttle seen while sweeping siblings. A later account's hard refusal (a spent
    // plan or rejected request) must not hide that an account of this step can recover after its
    // holdoff and serve the request.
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
        if !ignore_cooldowns && !step_has_a_live_account(app, table, step, actx.now_ms) {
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

/// Whether an attempt is a throttle the silent-hold loop can wait out and retry.
///
/// Deliberately narrower than "any failed attempt": a 402 spent-plan refusal or a malformed
/// request is not recoverable by waiting, and naming it as the step's result must still fail over.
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
    // The cooldown view is taken per attempt rather than once for the whole request, so that a
    // race sees the accounts that the other participants just cooled down.
    let health = app.health.view();
    let now_ms = actx.now_ms;
    let combo = actx.combo;
    let client_dialect = actx.client_dialect;
    let method = actx.method;
    let headers = actx.headers;
    // Cloned, not moved: the context is used again after this attempt (reroute/fallback paths
    // re-enter with the same head), and it stopped being `Copy` with the decoded-model field.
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
    // Modalities this request carries, captured before the rewrite pass; the refusal handler below
    // learns them as failed for the model when an upstream rejects the request itself.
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
    // The gate before the loop dropped every incapable step it could see, but a hedged participant
    // or a rerun can still arrive here. Skipping rather than dialling keeps the request honest and
    // degrades to the next step instead of failing it: the provider would answer in a shape this
    // route is not.
    if !provider.capabilities.contains(&route.capability()) {
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause: SkipCause::UnsupportedCapability,
            note: None,
        };
    }

    // --- The token-counting route, when this step's upstream cannot count. ---
    //
    // `POST /v1/messages/count_tokens` asks a provider how many tokens a request would cost. Only
    // an Anthropic upstream can answer that: the endpoint exists in Anthropic's API and nowhere
    // else, so asking any other provider would mean asking for a *generation* instead — a billed
    // answer, in the wrong shape, to a question that was not a question.
    //
    // So a step whose dialect is not Anthropic is not called at all. The relay answers locally with
    // an estimate and marks it with a header, so a client can tell the difference between a number
    // the provider counted and a number the relay guessed.
    //
    // ZCode is the dialect that makes this rule visible: its upstream *is* an Anthropic Messages
    // endpoint, so a count could plausibly be proxied to `…/v1/messages/count_tokens` — but the app
    // never counts that way, and a count sent down the generation path would be billed as a
    // generation. It stays local.
    //
    // The answer is produced before an account is chosen: there is no upstream to authenticate to,
    // no credential to read, and no request to bill. It is an ordinary local answer — the same
    // shape an upstream failure takes — so a step that fails further down still falls through to
    // the next one in the ordinary way.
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
    // A step that names an account selection may be served by those accounts only. The filter is
    // applied to the selected list rather than inside the selectors so ordering, cooldown and
    // model checks keep their single implementation, and so a narrowed step still fails over
    // among the accounts it was given. The accounts a caller already tried in this request are
    // out for the same reason: when cooldowns are being ignored the health filter cannot exclude
    // them, and without the exclusion the retry would dial the same dead account again.
    let candidates: Vec<&mr_core::snapshot::AccountPlan> = candidates
        .into_iter()
        .filter(|account| select::step_allows_account(step, account))
        .filter(|account| !exclude_accounts.contains(&account.id))
        .collect();
    // An account whose declared quota windows are full is skipped like a cooling one: failover to
    // a sibling is the whole point of holding several accounts, and a spent account that answered
    // 429 would only cost the request a round trip to learn what the ledger already knows.
    let candidates = crate::account_spend::filter_spent_candidates(
        candidates,
        &app.quota_store,
        &step.model,
        now_ms,
    );
    // The provider's own quota report can also have the answer: a per-model window it says is
    // empty with a future reset parks the (account, model) route without paying the upstream
    // round trip. Swapping to the model-keyed cooldown shape keeps every reader in agreement —
    // order_steps, step_can_serve and this filter all consult the same map.
    let candidates = candidates
        .into_iter()
        .filter(|account| {
            match crate::account_spend::model_spent_until(
                &app.quota_store,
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

    // A conversation stays on its successful account while that account remains eligible.
    // Failed attempts are excluded by the retry loop, so a sibling can take over immediately.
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

    // --- The rental deployment's monthly spend cap. ---
    //
    // A rental provider that declares `monthly_cap_usd` is out of candidates for this request
    // once its month-to-date attributed GPU spend has reached the cap: a rental is a metered
    // machine, not a plan allowance, so waiting cannot help inside the month and no account of
    // this provider may dial. The check sits with the other pre-dial admissions (the KV budget
    // is the sibling below) because it decides whether *this provider* may be dialled at all.
    // The reason is carried in the Attempt::Skip note so a terminal refusal names it instead of
    // reporting a cooldown the request never hit.
    if let Some(cap) = provider.monthly_cap_usd {
        let spent = crate::account_spend::rental_month_spend_usd(
            &app.quota_store,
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

    // --- The credential, for each candidate until one can serve. ---
    //
    // The credential comes from the vault, never from the configuration, and is never logged.
    // OAuth references resolve to a full token set and platform-specific request headers.
    //
    // A credential is a property of the *account*, so an account without one is skipped and the
    // next candidate is tried. Failing the step here would refuse a request a sibling account can
    // serve perfectly well, which is the whole point of a provider holding several keys. Cooling
    // the account down would be wrong as well: a missing credential will not reappear with time,
    // and the cooldown would keep excluding an account that is fine from every later request.
    let mut without_credential = 0usize;
    let mut unusable_credential = 0usize;
    // Every candidate with a usable credential, in selection order. The loop below takes them one
    // at a time: an account that is throttled, spent, or unreachable is cooled down and the *next
    // one on the same step* is tried, because a provider holding five accounts is exactly the
    // situation where one exhausted account must not fail the request. Stopping at the first
    // failure is what made a Codex account with a spent window hide four siblings with quota.
    let mut usable_candidates = Vec::new();
    for candidate in candidates {
        match account_credential(app, step, candidate).await {
            AccountCredential::Usable {
                credential,
                oauth_headers,
                oauth_tokens,
            } => usable_candidates.push((candidate, credential, oauth_headers, oauth_tokens)),
            AccountCredential::Unusable(CredentialMiss::Missing) => without_credential += 1,
            AccountCredential::Unusable(CredentialMiss::Unusable) => unusable_credential += 1,
            AccountCredential::VaultUnreadable(e) => {
                // A vault that cannot be decrypted is not an account problem: every account would
                // fail the same way, and reporting it as one account's failure would hide the real
                // cause behind a symptom.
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
    // The first candidate in selection order, not the last: round-robin and priority both encode
    // the operator's intent in this order.
    let Some((account, credential, oauth_headers, oauth_tokens)) =
        usable_candidates.into_iter().next()
    else {
        // Every candidate was unusable for the same kind of reason, and it is not a cooldown: no
        // amount of waiting produces a credential. Saying so sends the operator to the account that
        // needs one; blaming a cooldown would send them to look at the wrong state.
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
            // No account was usable, so there is no account to exclude from a retry.
            account: None,
            holdoff_ms: None,
            sticky_cleared,
            resource_exhausted: false,
            retry_accounts: true,
            advance_step: true,
        };
    };

    // --- Dialect translation, per step, because the upstream dialect belongs to the provider
    // and a combo may mix dialects across its steps. ---
    //
    // `translate_request` returns `None` when the client and the upstream speak the same shape,
    // and that is the fast path: the original bytes go upstream with no parse and no re-encode,
    // which preserves provider-specific fields this router does not understand — a re-encode
    // would silently delete them. A body is built only when the dialects actually differ.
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
    // Destructured in one move rather than read field-by-field: taking `path_override` by
    // reference and then moving `body` out of the same value is a borrow conflict, and cloning
    // the body to sidestep it would copy the whole request for every translated call.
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
    // Does any rewrite below have the right to parse this body at all? A multipart upload or a
    // binary response body is forwarded verbatim, and every pass that assumes JSON is skipped.
    let inspect_json = outgoing_is_json(headers, translated_body, &outgoing);
    // Keep the existing usage request for omitted stream options. On Chat Completions wire
    // requests with a token cap, override an explicit opt-out for upstream accounting as well.
    // A provider that rejects the option follows ordinary failure handling. Retrying without it
    // would knowingly give up the accounting, and providers that ignore it still may omit usage.
    let openai_stream_options = inspect_json
        && matches!(
            step.dialect,
            Dialect::OpenAi | Dialect::Copilot | Dialect::MistralVibeApi | Dialect::ModalVllm
        );
    let token_budgeted = openai_stream_options
        && matches!(route, RouteKind::ChatCompletions | RouteKind::Messages)
        && ticket
            .as_ref()
            .is_some_and(|ticket| ticket.is_token_budgeted());
    let hide_stream_usage = if openai_stream_options {
        let (body, hide_usage) = with_stream_usage(outgoing, token_budgeted);
        outgoing = body;
        hide_usage
    } else {
        false
    };
    // OpenAI's `developer` role, written as `system` for wire-compatible upstreams that predate
    // the rename (Mistral's platform answers `422: Input tag 'developer' … does not match any of
    // the expected tags` and never sees the request at all). Only a passthrough body is touched —
    // a translated body's dialect already mapped the role on the way in — and only a real OpenAI
    // upstream is spared, because there the role is meaningful and accepted as sent. The rewrite
    // happens only when a role actually changes, so a body without the alias is passed through
    // without a re-encode.
    // Self-hosted OpenAI-compatible endpoints cannot always take `tool_choice: "auto"`
    // (vLLM without `--enable-auto-tool-choice`/parse answers 400). Dropping the field is the
    // same semantics — `auto` IS the default — so it is removed for any passthrough
    // OpenAI-wire upstream other than OpenAI itself, which accepts and needs the explicit
    // spelling.
    if inspect_json && !translated_body && !provider.base_url.as_str().contains("api.openai.com") {
        // Both rewrites below are passthrough-only and share one guard, so they also share one
        // buffer copy: a body that needs neither pays a single to_vec here, not two back-to-back.
        let mut normalized = (*outgoing).to_vec();
        let mut changed = false;
        // Self-hosted OpenAI-compatible endpoints cannot always take `tool_choice: "auto"`
        // (vLLM without `--enable-auto-tool-choice`/parse answers 400). Dropping the field is the
        // same semantics - auto IS the default - so it is removed for any passthrough
        // OpenAI-wire upstream other than OpenAI itself, which accepts and needs the explicit
        // spelling.
        if strip_auto_tool_choice(&mut normalized) {
            changed = true;
            tracing::debug!(provider = %provider.id, "dropped tool_choice=auto for endpoint");
        }
        // OpenAI's `developer` role, written as `system` for wire-compatible upstreams that
        // predate the rename (Mistral's platform answers `422: Input tag 'developer' - does`
        // not match any of the expected tags` and never sees the request at all). Only a
        // passthrough body is touched - a translated body's dialect already mapped the role
        // on the way in - and only a real OpenAI upstream is spared, because there the role
        // is meaningful and accepted as sent. The rewrite happens only when a role actually
        // changes, so a body without the alias is passed through without a re-encode.
        // The vibe platform's own `metadata` block is a required field there, not an OpenAI
        // extra: the billing pass below needs the field to survive the strictness strip.
        let keep_metadata = step.dialect == Dialect::MistralVibeApi;
        if normalize_developer_role(&mut normalized, keep_metadata) {
            changed = true;
            tracing::debug!(
                provider = %step.provider_id,
                model = %step.model,
                "the developer role was normalized to system for this upstream"
            );
        }
        if changed {
            outgoing = normalized.into();
        }
    }
    if step.dialect == Dialect::Antigravity && inspect_json {
        match inject_antigravity_project(&outgoing, oauth_tokens.as_ref()) {
            Ok(body) => outgoing = body.into(),
            Err(message) => {
                return Attempt::Fatal {
                    response: error_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        client_dialect,
                        "server_error",
                        message,
                    ),
                };
            }
        }
    }
    // Mistral's vibe platform bills off the body's `metadata` block (see `inject_vibe_metadata`):
    // without it the org's pay-per-token API budget is drawn, which is both the wrong allowance
    // for a subscription credential and a hard 402 once that budget is spent. Chat completions
    // only — the dialect's other surfaces have no measured metadata contract to satisfy.
    //
    // Whether the billing choice below is the relay's own is remembered for the refusal path: the
    // vibe→api fallback (see `flip_vibe_call_source_to_api`) may only flip a `call_source` the
    // relay itself set, never one the client wrote — a client that sent its own block made a
    // deliberate billing choice, and a refusal of it is the billing answer to keep.
    let mut relay_chose_vibe_billing = false;
    if step.dialect == Dialect::MistralVibeApi
        && inspect_json
        && route == RouteKind::ChatCompletions
    {
        // The pre-injection body is what answers "was `call_source` the client's?": after the
        // pass the field is present either way, and the pass itself reports only what it added.
        let client_named_a_call_source = body_names_a_call_source(&outgoing);
        if let Some(body) = inject_vibe_metadata(&outgoing) {
            relay_chose_vibe_billing = !client_named_a_call_source;
            outgoing = body.into();
        }
    }

    // --- The model field, when the JSON merge below will not reach it. ---
    //
    // A multipart body is forwarded as it was uploaded, so the resolved model cannot be written
    // into it by the JSON merge. The `model` part was located during the route scan, and only that
    // value is replaced: the boundary, the audio, the file name and every other field are copied
    // through unchanged, so a request for a model the provider serves under another name reaches
    // the provider with that name rather than with the relay's composite one.
    if !inspect_json {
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

    // --- The reasoning level, applied to the bytes that actually go upstream. ---
    //
    // This runs *after* translation so it lands on the upstream's own shape: an OpenAI client
    // routed to Gemini gets `generationConfig.thinkingConfig`, not a field Gemini never reads.
    // It also runs on the passthrough path, where `outgoing` is still the client's own bytes —
    // which is exactly why the rewrite is a merge rather than a re-encode, and why it retargets
    // the `model` field in the same pass.
    if inspect_json {
        let client_stated_cap = if translated_body {
            serde_json::from_slice::<serde_json::Value>(bytes)
                .ok()
                .and_then(|v| stated_output_cap(&v))
        } else {
            None
        };
        match apply_reasoning_level(
            &outgoing,
            step,
            translated_body,
            client_stated_cap,
            level_override,
            route,
        ) {
            Ok(Some(body)) => outgoing = body.into(),
            Ok(None) => {}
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
        // The operator's own fields, with upstream usage still required for token caps.
        // A model with no overrides returns immediately without a parse.
        match apply_request_overrides(&outgoing, step.request_overrides.as_deref()) {
            Ok(Some(body)) if token_budgeted => outgoing = with_stream_usage(body.into(), true).0,
            Ok(Some(body)) => outgoing = body.into(),
            Ok(None) => {}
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
        // The combo system message is prepended last, so it sits in front of anything the
        // client or a translation put there. It is skipped entirely when the combo sets none,
        // which is every combo until an operator writes one.
        if let Some(message) = combo.and_then(|c| c.system_message.as_deref()) {
            if let Some(body) = apply_system_message(&outgoing, step.dialect, Some(message)) {
                outgoing = body.into();
            }
        }
        // Claude Code's adaptive-only models (the v5.5 family) refuse the manual budget the
        // compiled fragment carries and steer through `output_config.effort` instead. The pass
        // runs on the final body — after translation and fragment merge — so it also covers the
        // verbatim same-dialect fast path, where no translation (and no sanity) ran at all. The
        // resolved tier, not the raw suffix, is what lands on the wire.
        if step.dialect == Dialect::ClaudeCli {
            // The claude.ai-origin body extensions are taken back off on every attempt: a
            // translated body was already sanitized (the pass is idempotent), but the verbatim
            // same-dialect fast path never ran a translation, so this is the only place a real
            // CLI body — per-message `output_config`, an adaptive block with a stale budget —
            // gets made schema-clean for the public API.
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

    // A body that is not JSON has no top-level `model` to rewrite and no content array to inspect.
    // It is on its way upstream exactly as the client wrote it, so the pass is skipped rather than
    // turned into the 400 a parse failure would produce for a multipart or binary upload.
    if inspect_json {
        // Modality detection runs on the translated upstream shape, so the same helper can inspect
        // both passthrough and cross-dialect requests. Only a differing configured default changes
        // the model field; the request content is never dropped or rewritten.
        // The modalities this request carries, remembered so an upstream refusal of it can fail
        // the modality for this model (see the `InvalidRequest` branch below).
        let mut modality_body: serde_json::Value = match serde_json::from_slice(&outgoing) {
            Ok(body) => body,
            Err(_) => {
                return Attempt::Fatal {
                    response: error_response(
                        StatusCode::BAD_REQUEST,
                        client_dialect,
                        "invalid_request_error",
                        "the request body must be valid JSON to inspect its modalities",
                    ),
                };
            }
        };
        // Modalities carried by the body actually sent, for the learned-failure bookkeeping.
        if let Ok(carried) = crate::upstream::detect_input_modalities(&modality_body) {
            carried_modalities = carried;
        }
        match crate::upstream::rewrite_model_for_modalities(
            &mut modality_body,
            |modality| {
                step.accepts_modality(modality)
                    && !app
                        .relay
                        .modality_failed(step.provider_id.as_str(), &step.model, modality)
            },
            table.snapshot.routing_defaults(),
        ) {
            Ok(Some(target)) => {
                // This route cannot carry the request's modality. The next step of the combo may
                // be able to, so the step is skipped rather than failed. The configured default
                // is remembered and used after the loop, where a *complete* reroute is possible:
                // the target is resolved against the same snapshot, with its own provider,
                // account, credential, URL, dialect and headers.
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
                // The chosen step cannot carry this request's media and no configured default
                // rescues it *on this step*. That is a statement about the step, not about the
                // request: a later combo step may be a vision model that carries it happily. So
                // the step is skipped exactly like `Ok(Some(_))` above, and the request only
                // fails once no step is left — a combo exists precisely to survive one step
                // being wrong for a request.
                //
                // `UnsupportedType` is the exception and stays fatal. An unknown content-part
                // type is a statement about the *body*: no sibling step can classify a spelling
                // this build does not know, so re-sending it would only reproduce the refusal
                // while spending a provider round trip that cannot change the answer.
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
    }

    // The Copilot base host comes from the OAuth token, and replaces the configured base URL
    // entirely: the token names the host the request must go to.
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
    // The override table is read for its own sake even when the translator produced a path, so
    // that a provider still keyed by the raw request path is reported rather than silently
    // ignored. Copilot is the exception: it has no upstream path of its own for an override to
    // replace.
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

    // --- Named placeholders in the base URL. ---
    //
    // A catalogue entry cannot spell some endpoints without a value that belongs to the *account*:
    // Cloudflare Workers AI addresses `…/accounts/{account_id}/…` and Snowflake addresses
    // `{account}.snowflakecomputing.com`. The name is in the catalogue; the value is on the
    // account, which is why this happens here, once the account is chosen, and not when the
    // snapshot is compiled.
    //
    // A name the account does not supply is reported rather than sent. Literal braces reach the
    // upstream as `%7Baccount_id%7D` and come back as a 404 that blames the provider for a local
    // configuration mistake — the exact failure this exists to prevent.
    //
    // The attempt may still be served by a *sibling account* of the same provider, because the
    // value is per account: `retry_accounts` stays true, and the response below is what the client
    // sees if no account of no step can fill it.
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

    let proxy = match resolve_proxy(app, &table.snapshot, provider, account) {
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
    let proxy_endpoint = proxy.as_ref().map(|choice| choice.endpoint.clone());
    // Does this attempt's provider already hold a reservation made on its behalf?
    //
    // The batch lane reserves an item's KV tokens *before* dispatching the item, for two reasons that
    // the request path cannot satisfy: it must not start an item it cannot run (the lane would rather
    // wait than fail 4 000 items as the pool fills), and one item must produce exactly one ledger row,
    // which is only possible if the lease outlives the dispatch. So when the lane's reservation names
    // this provider, the reservation is the lane's and taking a second one here would double-count the
    // item — the pool would report half the capacity the operator configured.
    //
    // The comparison is by provider id because that is the pool's key: the budget belongs to the
    // endpoint, not to the route. A *fallback* to a different provider does not match, so it reserves
    // normally, which is correct and deliberately over-reserves by one item — the alternative is a
    // fallback that runs unbilled, and a cost report that quietly omits what the fallback cost.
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
                store: Arc::clone(&app.quota_store),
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

    // --- Cursor: a bidirectional stream, not a request/response pair. ---
    //
    // Every other dialect can be expressed as "send these bytes, read that response", which is what
    // the pooled client below does. Cursor's agent endpoint keeps the request side *open* so the
    // server can ask this client questions while the answer is written — what tools it has, what a
    // blob it wrote in an earlier turn held — and a client that half-closes the stream never gets an
    // answer at all. So `cursor_transport` owns the exchange, and this branch only decides whether
    // the turn can be attempted at all.
    //
    // The request is shaped here, before a socket is opened, so a body that cannot be expressed
    // fails as a client error instead of as a provider one: the difference decides whether the
    // operator's account gets cooled down for a request this router was never able to send.
    let mut cursor_prepared = if step.dialect == Dialect::Cursor {
        if proxy_endpoint.is_some() {
            // Not a limitation of the request but of the transport underneath it, and silence would
            // be worse than refusal: going direct here would quietly defeat an egress policy the
            // operator configured on purpose.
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
        // Reuse the one place that decides how a credential becomes a header, so a Cursor provider
        // configured with any other auth kind is refused here instead of being sent a header the
        // agent endpoint will not read.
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
                        // A body this router cannot turn into a run is the client's problem (400);
                        // a transport that cannot be built is ours (503).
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
    // A provider can cap how many tokens a completion may emit (agnes: 65536). If the client asked
    // for more, the upstream refuses the whole request; clamping the request down to the model's
    // own ceiling is the only honest fix — it lowers a number, never raises one — and it keeps a
    // combo step from failing on every request with a constant body.
    current_body = clamp_generation_caps(current_body, step.max_output_tokens);
    let mut reconciled_once = false;
    // Whether the vibe→api bucket fallback has already run on this dial. It fires at most once:
    // a second flip would re-send a request the api bucket already refused, and the refusal
    // handling below is then exactly what the first refusal of the api bucket should get.
    let mut vibe_fallback_used = false;
    // The hold of a down auto-started rental endpoint, when the flag is on and this step's last
    // dial met a down signal. `None` (the whole time, when the flag is off) means the loop runs
    // exactly as before: one dial, one decision, no waits.
    let mut auto_start_hold: Option<AutoStartHold> = None;

    // The dial is recorded before the request goes out, so a refused request still counts against
    // a request budget. The ticket settles the upstream's reported token counts when the answer
    // ends, and parks the account until a full declared window frees.
    let _inflight = app.account_inflight.begin(account.id.as_str());
    let spend_ticket = crate::account_spend::AccountSpendTicket::open(
        std::sync::Arc::clone(&app.quota_store),
        std::sync::Arc::clone(&app.health),
        provider.id.as_str(),
        account,
        Some(&step.model),
        now_ms,
    );

    let response = loop {
        let sent = match cursor_prepared.take() {
            // The ordinary path: one request, one response, through the pooled client.
            None if step.dialect != Dialect::Freebuff => {
                // DPoP proofs bind the method and URL and have a one-use identifier. Rebuild
                // this credential on every send, including retries, after URL substitution.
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
            // The Freebuff path: the transport owns the turn's CLI-shaped chain — the optional
            // ad prelude (honest: withheld/empty shows nothing and no UI means no impression),
            // the one-hour session admission/heartbeat, the agent-run START — and envelops the
            // body itself. The
            // returned response is ordinary OpenAI SSE, so everything downstream (rendering, the
            // usage tap, the quota lease, health and sticky bookkeeping) is the ordinary code, the
            // same promise the Cursor arm makes.
            //
            // A failure is a connect-class error so the existing arms treat it as a provider
            // failure: cool the account down, try the next step, clear the sticky preference.
            None => {
                let credential = credential.as_deref().unwrap_or("");
                // The operator's privacy choice rides the provider row's `x-freebuff-data-collection`
                // header (the catalogue ships `deny`); anything else is `deny` too — refusing to
                // guess is the point of a default.
                let data_collection = "deny";
                // The account's Freebuff user id (the OAuth `me` id) rides the transport's
                // acting-user header and metadata, exactly as the CLI sends its own.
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
            // The Cursor path: the transport owns the exchange and returns a response whose body
            // streams the rendered answer. Everything downstream — rendering, the usage tap, the
            // quota lease, health and sticky bookkeeping — is the ordinary code.
            //
            // A failure is reported as a connect failure so the existing arms treat it as a
            // provider failure: cool the account down, try the next step, keep the sticky
            // preference cleared. Inventing a special case here would mean a Cursor outage no
            // longer fails over the way every other provider's does.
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
            // The vibe→api bucket fallback. The relay billed this dial to the subscription's
            // vibe allowance itself (`relay_chose_vibe_billing`: the injection pass added
            // `call_source`), and the platform answered that the vibe budget is spent. The same
            // credential still holds the org's pay-per-token `api_budget`, so the identical
            // request is re-dialled once with the billing flipped to that bucket — no wait, no
            // park, no sibling: one round trip buys the answer the first dial's bucket could not
            // give. The account returns to its subscription credits automatically the moment the
            // vibe bucket resets or is topped up, because every fresh request still tries the
            // vibe bucket first: the fallback is stateless by design, and the price is one extra
            // 402 round trip per request while the bucket stays spent.
            //
            // Only the relay's own billing choice is flipped. A client that sent its own
            // `call_source` made a deliberate billing choice (the `inject_vibe_metadata` doc
            // says exactly this), and a refusal of that request is the billing answer to keep.
            // The api bucket's own refusals (`billing_api_budget_exhausted` 2303 and
            // `billing_no_api_budget_configured` 2314) never enter here — they do not name the
            // vibe budget — so a fallback that is itself refused flows to the ordinary refusal
            // handling below and parks the model exactly as before (`exhausted_by_body` reads
            // both codes as `QuotaExhausted` scoped to the model). Any other upstream error
            // also keeps its ordinary handling; this arm is the one narrow refusal it is named
            // for.
            Ok(resp)
                if !vibe_fallback_used
                    && relay_chose_vibe_billing
                    && step.dialect == Dialect::MistralVibeApi
                    // A `-vibe-free` model is excluded: the dispatch path has no measured
                    // contract saying what bucket (if any) such a model draws — the only
                    // distinction the codebase makes for them is the quota-window naming in
                    // `account_spend`, which suggests they ride a separate bucket entirely.
                    // If they never draw the vibe budget this guard never matters; if a 2304
                    // ever did arrive for one, the safe reading is that a fallback onto the
                    // org's paid api budget is not a decision to make by guesswork.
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
                    // The refusal names the vibe budget but the body this dial sent no longer
                    // carries a vibe `call_source` to flip (an upstream echo rewrite would be
                    // the only way). Take the refusal as it stands rather than re-dial something
                    // that cannot bill differently.
                    None => break Ok(resp),
                }
            }
            Ok(resp)
                if !reconciled_once
                    // The reconcile retry rewrites the upstream body as a *JSON* request, which a
                    // Cursor turn is not: continuing here would send that JSON to the agent
                    // endpoint as a second run. A refused Cursor turn is simply refused.
                    && step.dialect != Dialect::Cursor
                    && resp.status.is_client_error()
                    && resp.status != StatusCode::UNAUTHORIZED
                    && resp.status != StatusCode::FORBIDDEN
                    // An undeployed Modal app answers 404 with the proxy's own line. That is
                    // not a request this reconcile can repair, and letting it in here was what
                    // made the auto-start hold unreachable: this arm is earlier in the match,
                    // so it took the 404, found nothing to reconcile, and broke out before the
                    // hold below could read it as a down signal. Skipping it here is what
                    // routes an undeployed app to the wake instead of to failover.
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
                // The auto-start hold: a down *rental* endpoint (a refused connection or a
                // 502/503 while the machine boots) is held while something wakes it. Two
                // separate questions, deliberately kept separate: whether to hold, and whether
                // this process can start the thing it is holding for.
                //
                // Holding is the general case and applies to every rental, because a boot is a
                // boot whether the container is a Modal app or a Kaggle kernel; the wake is the
                // narrow case, because only Modal has a CLI here to deploy with. A rental we
                // cannot start still holds: the kernel may be starting on its own, and answering
                // 502 for the two minutes it takes is exactly the behaviour this feature exists
                // to remove.
                //
                // The gate is `is_rental_endpoint`, not "any provider": a hosted API answering
                // 503 must keep failing fast, or every upstream outage becomes a client request
                // parked for the whole cold-start budget.
                //
                // Everything else falls to the `break` below, which is the whole of the
                // flag-off behaviour: with the flag off the `if` never runs and the loop breaks
                // on the first down signal, byte for byte what it did before this feature.
                if app.auto_start_rentals
                    && is_rental_endpoint(provider, step.dialect)
                    && dial_is_down(&other)
                {
                    // A platform that is still inside its post-death quiet period must not be
                    // retried, held or otherwise: the whole point of the park is that a dead
                    // machine is evidence about the platform, so a second submission would spend
                    // the operator's quota to rediscover it. The door out is the configured
                    // action - `reject` answers at once, `hold` keeps the client waiting in case
                    // the platform returns inside its own budget - and either way nothing about
                    // this attempt is retried on this platform.
                    if let Some(platform) = provider.rental_platform.as_deref() {
                        if let Some(until_ms) = app.health.platform_parked_until(platform) {
                            match app.rental_cooldown.while_cooling {
                                // Fail fast: the operator has said the platform will not be back
                                // inside a client's patience, so holding would only turn a prompt
                                // 503 into a late one. Breaking with the down signal is the ordinary
                                // park-and-failover, which is the wanted outcome here.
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
                                // Hold: the platform is expected back, so keep the client waiting
                                // the way an ordinary boot is waited out.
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
                    // Conductor stages bundles under `gpu-deploys/{provider}/{rental_slug}`, and
                    // stores the CLI's `ak-…` API pair at `rental:{slug}:api` beside the proxy
                    // pair at `rental:{slug}`. Resolve both when the account names a rental slot,
                    // and fall back to the provider-local id and credential otherwise.
                    let wake_account = account
                        .secret_ref
                        .as_deref()
                        .and_then(|r| r.strip_prefix("rental:"))
                        .unwrap_or_else(|| account.id.as_str());
                    let api_credential = account
                        .secret_ref
                        .as_deref()
                        .filter(|r| r.starts_with("rental:"))
                        .and_then(|r| {
                            let api_id = format!("{r}:api");
                            match app.vault.get(&api_id) {
                                Ok(Some(v)) => Some(v),
                                Ok(None) => app
                                    .vault
                                    .refreshed()
                                    .ok()
                                    .and_then(|fresh| fresh.get(&api_id).ok().flatten()),
                                Err(_) => None,
                            }
                        });
                    // Only a provider this process can actually start may spend a deploy. For
                    // anything else the hold continues on its own terms: the request keeps
                    // re-dialling while the rental boots, and nothing is deployed. Reporting
                    // this as `NoBundle` rather than a new outcome keeps the waker's contract
                    // intact - the deploy is impossible, which is exactly what that means.
                    // Two wakers, one per kind of machine. A Modal provider has a staged
                    // bundle and a CLI to deploy it with; a Kaggle provider has neither, and is
                    // started by asking the conductor to submit a serve. Neither waker can start
                    // the other's machine, so the dialect picks - and a rental that matches
                    // neither is not woken at all, which keeps this from becoming a guess.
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
                        let kaggle_token =
                            crate::kaggle_wake::serve_account(serve).and_then(|acct| {
                                let vault_id = format!("rental:{acct}");
                                match app.vault.get(&vault_id) {
                                    Ok(Some(v)) => Some(v),
                                    Ok(None) => app
                                        .vault
                                        .refreshed()
                                        .ok()
                                        .and_then(|fresh| fresh.get(&vault_id).ok().flatten()),
                                    Err(_) => None,
                                }
                            });
                        app.kaggle_waker
                            .wake(
                                step.provider_id.as_str(),
                                provider.rental_platform.as_deref(),
                                serve,
                                kaggle_token.as_deref(),
                            )
                            .await
                    };
                    // A hold starts for Waking and RecentDeploy (the waker started or joined a
                    // boot), and for a rental nobody here can start, because re-dialling is the
                    // only thing that turns a booting kernel into a served request. NoCredential
                    // and NoBundle on a *Modal* provider stay today's park-and-failover: there
                    // the boot depends on a deploy that provably will not happen.
                    // A rental this process cannot start still holds, because re-dialling is
                    // the only thing that turns a booting kernel into a served request. That
                    // used to be gated on the account having a credential, which silently
                    // excluded every Kaggle serve: a serve kernel publishes an open quick
                    // tunnel, so its provider is configured with a bearer auth and *no stored
                    // secret*. The gate therefore never fired for the one lane whose whole
                    // startup is a kernel queue that re-dialling is designed to sit out.
                    // A hold starts for Waking and RecentDeploy (a waker started or joined a
                    // boot), and for a rental nobody here can start, because re-dialling is the
                    // only thing that turns a booting kernel into a served request. NoCredential
                    // and NoBundle on a *Modal* provider stay today's park-and-failover: there
                    // the boot depends on a deploy that provably will not happen.
                    //
                    // Kaggle keeps the unconditional hold it had before it could be woken: a
                    // kernel whose wake was refused (no conductor, no serve record) may still be
                    // queued at Kaggle from an earlier submit, and re-dialling is what notices.
                    // Waking only adds a start; it removes nothing.
                    let holds = outcome.holds() || step.dialect != Dialect::ModalVllm;
                    if holds {
                        let now = std::time::Instant::now();
                        let hold = auto_start_hold.get_or_insert_with(|| {
                            // The budget is the provider's cold-start ceiling: the dial that just
                            // met the down signal was already allowed that long to answer while
                            // Modal held it through the boot, so the re-dials spend that time
                            // rather than a fresh one.
                            let budget = Duration::from_millis(
                                provider.cold_start_ttfb_timeout_ms.unwrap_or(300_000),
                            );
                            let deadline = now + budget;
                            // A client with its own total timeout is the ceiling: holding past
                            // it would answer the client late or not at all, and a deadline that
                            // already passed must not start a new hold of its own.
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
                            // The wait grows 5 s -> 10 s -> 15 s and holds there: past the
                            // ceiling the probe is slower than the boot it is waiting for, and
                            // capping the sleep at the deadline means the client's total
                            // timeout is never overslept.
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
                        // The budget ran out: stop holding, and the last down signal takes the
                        // ordinary park and failover below, exactly as one without this feature.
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
            // A Cursor turn is always an event stream on the wire, whatever the client asked for,
            // so the response half is always a translation — including for an OpenAI client, whose
            // request needed none. Reporting `false` here would hand a non-streaming client raw
            // `data:` frames instead of the one document it asked for.
            // Freecode responses also run through the response translator so `[freecode:neon-summary]`
            // markers are pruned from thought blocks for Anthropic clients as well as OpenAI clients.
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
                    // The configured first step served: there is nothing to be sticky about, and a
                    // leftover fallback pin would make a healthy primary ping-pong with the fallback.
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
            // A stored response is recorded on its way out, not after: the body is a stream, and the
            // relay only sees its bytes once. Skipped for a translated answer, whose bytes are this
            // relay's dialect rather than the provider's object.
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
            // This refusal describes the calling client, so switching credentials
            // cannot recover the step and should not mark the account as invalid.
            if response.status == StatusCode::FORBIDDEN
                && response
                    .body
                    .first_frame_bytes()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
                    .is_some_and(|body| {
                        [body.get("code"), body.pointer("/error/code")]
                            .into_iter()
                            .flatten()
                            .any(|code| code.as_str() == Some("desktop_client_required"))
                    })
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
            // A refusal body can carry the account's own recovery instant, and that is worth more
            // than a status-code guess: it is the difference between parking a spent account for
            // the minute it takes to be refused again and parking it until it can actually serve.
            // Read this before the body is handed to the client — after that it is the client's.
            let mut reason = classify_status(response.status, step.dialect == Dialect::ModalVllm);
            let modal_cold_start = reason == select::CooldownReason::ColdStart;
            let mut named_wait = retry_after_ms(&response.headers);
            // Only a refusal is read, and only a refusal small enough to be a refusal: a provider
            // that answers a 429 or a 402 with a stream is not describing a quota window, and
            // buffering it would trade this bug for a memory one. A 400 is read because some
            // providers deliver a spent credit balance under a generic bad-request code; a 409 is
            // read because Freecode reports a spent per-model promotion allowance under it.
            let refusal_wait = if matches!(
                response.status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::PAYMENT_REQUIRED
                    | StatusCode::FORBIDDEN
                    | StatusCode::BAD_REQUEST
                    | StatusCode::CONFLICT
            ) {
                response
                    .body
                    .first_frame_bytes()
                    .and_then(|bytes| exhausted_by_body(bytes))
            } else {
                None
            };
            // A 429 is a throttle by status, and no body may overrule that. sailresearch
            // answers 429 with "Your organization has only promotional sign-up credits, which
            // allow a limited number of requests per minute" — the phrase "sign-up credits"
            // matched the spent-balance vocabulary and parked the account as QuotaExhausted,
            // which is terminal for the step, when the provider had said the opposite: a
            // per-minute window. Only 402 and 400 bodies are read as balance statements; a 403
            // keeps its own reading because plans state themselves under it.
            // A 429 whose body says the *quota* is spent is not a throttle, and swallowing that
            // reading is what turned a spent plan into a client-visible failure. The body used to
            // be discarded wholesale because sailresearch words its per-minute limit as "only
            // promotional sign-up credits, which allow a limited number of requests per minute",
            // and a spent-balance phrase matched it. That case is handled where it belongs now:
            // `exhausted_by_body` reads the sentence as `RateLimited` on its own, so the blanket
            // filter no longer protects anything and only costs the readings that matter -- a
            // monthly Pro token allowance that is used up, a prepaid point balance that is gone.
            // Those arrive as 429 with the only statement of the truth in the body.
            //
            // A 429 whose body reads as `RateLimited` keeps the status as its reason, but any
            // recovery instant the body names is still the best holdoff it offered: dropping the
            // whole body reading threw that wait away and reverted to a two-second guess.
            if let Some(refusal) = refusal_wait {
                if response.status != StatusCode::TOO_MANY_REQUESTS
                    || refusal.reason != select::CooldownReason::RateLimited
                {
                    reason = refusal.reason;
                }
                named_wait = refusal.wait_ms.or(named_wait);
            }
            // Remember what the upstream itself stated before the fallbacks below fill in a
            // guess: the silent hold sleeps to a stated holdoff, and only polls blindly when the
            // provider named none.
            let stated_holdoff = named_wait;
            // A 429 that names no recovery instant is still a failover signal: the account is
            // unusable *right now*, so the request must move to a sibling immediately, and the
            // account is parked only long enough to avoid being re-probed on the very next request.
            // Without this fallback the config default (60s) would park an unstated 429 exactly
            // like a spent balance, which makes a throttle look like a dead account.
            if reason == select::CooldownReason::RateLimited && named_wait.is_none() {
                named_wait = Some(UNSTATED_RATE_LIMIT_COOLDOWN_MS);
                tracing::debug!(
                    model = model_name,
                    provider = %step.provider_id,
                    "429 without a stated recovery; failing over and cooling briefly"
                );
            }
            // A model the *plan* does not include is not a spent account, and the difference is
            // worth two lines: the account keeps serving every other model, so parking it whole
            // would take request capacity away from the models that do work in order to punish
            // one that never will. Cursor reports this under `resource_exhausted`, the same code it
            // uses for a rate limit, and the only field that separates them is the model-switch
            // button on the error — see `cursor::Refusal::model_unavailable`. The transport reads
            // that structure and, once, writes the answer here.
            //
            // The consequence is a cooldown keyed on this model alone (`CooldownScope::Model`), and
            // a request that fails over to the account or step that does have it, which is what an
            // operator asking for a model means by "my account is on the Free plan".
            let model_unavailable = response
                .body
                .first_frame_bytes()
                .is_some_and(|bytes| names_an_unavailable_model(bytes));
            if model_unavailable {
                reason = select::CooldownReason::QuotaExhausted;
            }
            // Google's Cloud Code answers a model it cannot route with 404 NOT_FOUND.
            // The account's own catalog listed the model, the URL is the one the login
            // onboarded, and the credential is alive - the model simply has no serving path
            // in this project (preview and suite-only models, like gemini-4-hydrogen).
            // As a bare InvalidRequest that refusal carries no cooldown, so every request
            // re-paid the round trip and the combo failover grew one noisy step. It is a
            // statement about the model on this route: park the model for a day, fail over
            // now, and let the first catalog refresh that actually serves it end the park.
            let unroutable_model = response.status == StatusCode::NOT_FOUND
                && response
                    .body
                    .first_frame_bytes()
                    .is_some_and(|bytes| is_google_not_found(bytes));
            if unroutable_model {
                reason = select::CooldownReason::QuotaExhausted;
                named_wait = Some(UNROUTABLE_MODEL_PARK_MS);
            }
            // A Modal/vLLM rental whose workspace was disabled (404, `modal-http: workspace …
            // is disabled`) is an account-local death: the instance is gone, but sibling accounts
            // on the same provider may still serve. Park this account and fail over — the hot
            // swap — instead of treating it as a malformed request.
            let workspace_disabled = response.status == StatusCode::NOT_FOUND
                && response
                    .body
                    .first_frame_bytes()
                    .is_some_and(modal_workspace_disabled);
            if workspace_disabled {
                reason = select::CooldownReason::QuotaExhausted;
                named_wait = Some(MODAL_WORKSPACE_DISABLED_PARK_MS);
            }
            // Google's `503 MODEL_CAPACITY_EXHAUSTED` is a throttle on ONE model, not a
            // refusal of the step and not a spent window. The pool that serves the model is empty
            // at this instant and refills within seconds — measured interleaved with successes on
            // the same accounts. Classifying it as Backoff made `advance_step` true, so the
            // request failed over and then surfaced instead of using the hold budget that exists
            // for exactly this. RateLimited makes it hold and re-probe, and `resource_exhausted`
            // stays false so the hold is not cut short as a failover signal.
            let capacity_exhausted = response.status == StatusCode::SERVICE_UNAVAILABLE
                && response
                    .body
                    .first_frame_bytes()
                    .is_some_and(|b| names_model_capacity_exhausted(b));
            if capacity_exhausted {
                reason = select::CooldownReason::RateLimited;
                named_wait = Some(UNSTATED_RATE_LIMIT_COOLDOWN_MS);
            }
            // Google/Vertex-style RESOURCE_EXHAUSTED: fail over to the next account, and when
            // every account of the provider is exhausted, advance to the next combo step. It is
            // not a throttle that a request should sit on — each account's window resets on its
            // own schedule, which is exactly what reset-aware priority means.
            let resource_exhausted = response
                .body
                .first_frame_bytes()
                .is_some_and(|b| refusal_is_resource_exhausted(b));
            // A refusal used to leave no trace at all, which made the most expensive failure in
            // a combo — the one that silently sends every request to the next step — invisible.
            // The excerpt is what names the cause: `prefill_cap_refused` reads as a rate limit in
            // the status line and is nothing of the sort.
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
            let rebuilt = response;
            // A 4xx client error (400, 404, 422…) is normally a statement about the *request*, not
            // about the account: the credential is fine, so the account is not cooled down, and
            // another account of the same step would receive the same bytes and give the same
            // answer. The exception is the one `mentions_a_spent_account` recognises — a 400 that
            // says the balance is empty is about the account, and it never reaches this branch
            // because its reason has already been rewritten to `QuotaExhausted`.
            //
            // It is not a statement about the *combo*, though. An upstream can reject a dialect
            // it does not actually implement, or refuse one model of the several a step's
            // provider hosts, while every other step of the combo is perfectly willing to serve.
            // Treating the 4xx as fatal therefore ended the whole request at the first step that
            // said no, which is precisely the case a combo exists to survive: the request never
            // reached the step configured as its fallback, and the operator saw the refusal of an
            // upstream they had not even chosen.
            //
            // So the failure advances to the next step like any other, carrying the provider's own
            // answer so that a request every step refuses still reports a real cause rather than a
            // synthesized one.
            if matches!(reason, select::CooldownReason::InvalidRequest) {
                // The upstream refused the *request*, and the request carried media: the modality
                // is failed for this model, so later requests skip or fall back instead of being
                // refused twice for the same input. Quotas and throttles never reach this branch
                // (they are classified elsewhere) — only a rejection of the request itself lands
                // here. Detection runs on the body actually sent, so translated requests count too.
                {
                    // A bounded media count is not evidence that the modality itself is absent:
                    // a model that accepts eight images still accepts the ninth malformed shape
                    // as an image, and a single oversized screenshot must not mark its whole
                    // image surface unsupported. Fail this attempt and advance; the refusal
                    // below then carries the provider's count explanation instead of an
                    // invented modality one. Other image-capable requests will re-enter the
                    // learned-failure byte if the upstream really denies the modality.
                    let response_body = rebuilt
                        .body
                        .first_frame_bytes()
                        .map(|bytes| bytes.to_vec())
                        .unwrap_or_default();
                    let is_count_limit = carried_modalities.len() == 1
                        && matches!(carried_modalities.first(), Some(InputModality::Image))
                        && refusal_is_media_count_limit(&response_body);
                    // A 400 is not, by itself, evidence about the modality. Only a body that
                    // names the modality as unsupported clears it; anything else advances the
                    // step and leaves the model's declared capabilities alone.
                    let names_modality_unsupported =
                        refusal_is_modality_unsupported(&response_body);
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
                }
                return Attempt::Failed {
                    response: Some(build_response(rebuilt, None)),
                    account: Some(account.id.clone()),
                    holdoff_ms: None,
                    sticky_cleared,
                    resource_exhausted: false,
                    retry_accounts: false,
                    advance_step: true,
                };
            }
            let effective_scope = if modal_cold_start || model_unavailable || unroutable_model {
                // A model with no serving path on this account must not park the ACCOUNT: the
                // account keeps serving every other model, and parking it whole would take
                // working capacity away to punish one model that never will. Scope the park to
                // the model, exactly like a plan that does not include it.
                mr_core::model::CooldownScope::Model
            } else if reason == select::CooldownReason::RateLimited {
                // A 429/cooldown is per credential: park this account so sibling accounts of the
                // same provider can take over. Applying a provider-wide configured scope here would
                // cool every sibling at once and make the relay either leak the 429 or sit idle.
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
                // A disabled Modal workspace is not account-local: every account of the rental
                // points at the SAME workspace URL, because the workspace is the deployment and
                // the credential only names it. Retrying the siblings therefore spends a round
                // trip each to learn the same fact. Surface it on the first refusal instead; the
                // `MODAL_WORKSPACE_DISABLED_PARK_MS` cooldown above already keeps every account
                // of the rental out of rotation until an operator re-enables the workspace.
                retry_accounts: !workspace_disabled,
                // A rate limit says the provider is throttled, not dead: the request must not
                // advance to another combo step, and the caller absorbs it (waiting and retrying)
                // instead of surfacing it. RESOURCE_EXHAUSTED is the exception: it is the
                // reset-aware failover signal, so it advances once the sibling accounts have all
                // refused.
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
            // A proxy failure ends the attempt, and the request, here.
            //
            // The fallback loop exists to survive a *provider* failure by trying a different
            // route. A proxy failure is not that: the egress the operator configured is broken,
            // and the next step might egress directly, which is exactly the silent downgrade a
            // proxy is supposed to prevent. So the request fails, loudly, with the proxy's own
            // error.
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
            // A transport failure belongs to this account and its credential/egress, not to the
            // provider as a whole: scoping it to the provider's configured default would park every
            // sibling account on one account's broken egress. Same rule as RateLimited.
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

/// One pending attempt in a race, boxed so that several of them can be polled at once.
type PendingAttempt<'a> = Pin<Box<dyn Future<Output = (usize, Attempt)> + Send + 'a>>;

/// The outcome of a hedged race.
enum HedgeOutcome {
    /// A participant won; the response is ready for the client.
    Won {
        /// The winner's client-facing response.
        response: Response,
        /// The winner, as `provider/model`, so the decision can be recorded.
        winner: String,
    },
    /// No participant produced an answer; the caller continues with the ordinary chain.
    NoWinner {
        /// The last failure seen, to report if the ordinary chain also fails.
        last_failure: Option<Response>,
        /// The configured default to retry against, when a participant could not carry the
        /// modality.
        fallback_target: Option<String>,
        /// Whether the sticky preference was cleared by one of the participants.
        sticky_cleared: bool,
    },
    /// A participant failed in a way that ends the request rather than the race.
    Fatal {
        /// The response the client receives.
        response: Response,
        /// The participant whose failure ended the race, as `provider/model`.
        attempted: String,
    },
}

/// How a race participant is named in the recovery boundary.
///
/// `provider/model`, which is what the client asked for and what the operator wrote in the combo.
fn participant_id(step: &StepPlan) -> String {
    format!("{}/{}", step.provider_id, step.model)
}

/// File a served combo answer and keep its record open for as long as the client's body.
///
/// `activity` is `None` for a direct model, so this is a no-op there: a name that did not resolve
/// to a combo is not a combo decision, and pretending otherwise would fill the panel with requests
/// the operator never created a route for.
///
/// The guard is attached to the body rather than dropped here because "in flight" means "the client
/// is still receiving it". Dropping it at the return would mark the decision finished before the
/// first byte went out.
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

/// File a combo decision that ended without an answer.
///
/// `attempted` is `None` when no step was ever dispatched — every step was skipped for a modality
/// the route cannot carry. There is no decision to report then: the request was rerouted rather
/// than committed to a step, and an entry naming an untried step would be a fabrication.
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

/// The participants that passed the race, in priority order, ready to answer in the winner's place.
///
/// "Passed" is the eligibility gate, not "answered eventually": a participant that replied after
/// the window keeps no priority protection, and the operator's rule is about the ones that fit the
/// latency requirement. The winner itself is not in the list — it is the one that died.
///
/// When `exclude_provider` is `Some` (for `pick-highest-passed-different-provider`), replacements
/// backed by that provider are dropped: a whole-provider outage must not be answered by a sibling
/// model on the same provider.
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
        // `pick-highest-passed-different-provider`: skip a sibling on the same provider as the
        // one that died, since it would fail in exactly the same way.
        if let Some(ref excluded) = exclude_provider {
            if participants[index].provider_id == *excluded {
                continue;
            }
        }
        // The answer is already in the race's result set; only its body has not been read.
        if let Some(Attempt::Answer(response)) = outcome.take() {
            passed.push(crate::recovery::Replacement {
                id: participant_id(participants[index]),
                body: response.into_body(),
            });
        }
    }
    passed
}

/// Commit a hedge's winner: build its fallback chain and wrap its body for recovery.
///
/// This is the one place a hedge winner is turned into a response, used by every path that can
/// commit — the settled loop, the window-expired decision, and the waiting-fallback decision.
/// Before it existed, the two timeout paths returned the winner's raw response, so a body that
/// died mid-stream reached the client with no fallback, no boundary and no rerun: the operator's
/// `on_winner_fail` configuration silently did not apply to a race whose window expired, which
/// is the one race a hedge most often runs.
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
        // `stable-fallback` nominates exactly one step, so a single round is all it can
        // ever need.
        mr_core::dialect::WinnerFailMode::StableFallback { .. } => 1,
        _ => 0,
    };
    // The step `stable-fallback` names, if the operator chose that mode. Ignoring it would
    // silently turn the mode into a one-round `rerun-excluding`, i.e. a different promise
    // than the documented "the same deterministic fallback every time".
    let stable_step = match mode {
        mr_core::dialect::WinnerFailMode::StableFallback { step } => Some(step),
        _ => None,
    };
    // The participant ids whose bodies have died during recovery — the winner, and any
    // replacement that failed in its turn. The rerun factory consults it on every round, so a
    // replacement that died mid-stream is never re-dialled on the next round. Before this was
    // shared, the factory's candidate list was fixed at commit time: round two re-dispatched the
    // exact replacement that had just failed, because an answer that already returned HTTP 200
    // had cooled its account down as a success and nothing told the factory it had since died.
    let failed_sources: std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashSet::new()));
    let rerun_factory = if rerun_max_rounds > 0 {
        // `rerun-excluding` and `stable-fallback` need new upstream dispatches. Build the
        // factory now so the recovery body can spawn it when the winner fails. The exclusion is
        // the documented one for `rerun-excluding`: every model that has already failed is
        // excluded ("excluding every model that has already failed", docs/07 §`rerun-excluding`),
        // checked below against this round's outcomes. A provider-wide exclusion belongs only
        // to `pick-highest-passed-different-provider`, whose replacements are pre-built above
        // — wiring its provider filter into this factory was dead code, because that mode never
        // re-dispatches.
        let owned = owned_from_actx(actx);
        let failed_in_factory = std::sync::Arc::clone(&failed_sources);
        let remaining: Vec<StepPlan> = participants
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != winner)
            .filter(|(i, _step)| {
                // Exclude models that definitively failed in this round; pending ones were
                // dropped when the winner committed and are re-dispatched here.
                !matches!(outcomes[*i], Some(Attempt::Failed { .. }))
            })
            // `stable-fallback` names one step, and only that step is the fallback. Without
            // this it silently degrades into a one-round `rerun-excluding`, which promises
            // "something that passed", not "the same deterministic fallback every time".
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
                // A replacement that died mid-stream in an earlier round is not a candidate
                // again: its 200 was recorded as a success, so nothing else would cool it down,
                // and re-dialling it spends a round of the budget on a known-dead source. The
                // lock is taken and released inside this block, before any await: a guard held
                // across an await is not `Send`, and this future must be.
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
                        break; // highest-priority one wins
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
    // The winner's body is wrapped so that the relay owns the stream: a failure after the
    // response arrived can then be recovered instead of ending the client's answer.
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

/// An owned snapshot of everything `attempt_step` needs, so that a fallback task spawned for
/// `rerun-excluding` or `stable-fallback` can run without borrowing the live request's context.
///
/// All fields are `'static` (the relay state is `Arc`-backed and the per-request scalars are
/// copied), so the whole struct can be moved into a `tokio::spawn`'d task.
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

/// Build an `OwnedAttempt` from the borrowed `AttemptContext`, copying out the per-request values
/// that a spawned fallback task needs to own.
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

/// Run one attempt from owned data, rebuilding the borrowed `AttemptContext` for the duration of
/// the call. Used by the fallback tasks for `rerun-excluding` and `stable-fallback`.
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
        // The context borrows from `owned`, which `attempt_from_owned` uses again after the
        // attempt (the fallback loop), so the head is cloned out rather than moved.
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

/// Run a hedged race over a combo's participants.
///
/// Every participant is dispatched at once. The winner is the **highest-priority** participant that
/// produced a usable answer inside the eligibility window — not the fastest one, because a race
/// that rewarded raw speed would make the operator's ordering decorative. `select::hedge_decide`
/// owns that rule; this function owns the machinery around it.
///
/// The window is an **eligibility gate, not a timeout**: it never fails a request, and a
/// participant that answers after it is still an answer.
///
/// The commit below happens when the upstream response arrives, which is before the body streams.
/// The winner's body is therefore wrapped by [`crate::recovery`], so that a winner which dies
/// while its body streams can be replaced by a participant that passed the race — the
/// highest-priority one, which is the operator's rule.
async fn run_hedge(
    actx: &AttemptContext<'_>,
    participants: &[&StepPlan],
    hedge: &mr_core::snapshot::HedgePlan,
) -> HedgeOutcome {
    let started = std::time::Instant::now();
    let window_ms = u64::from(hedge.window_ms);

    // Every participant is dispatched at once. The window is not a delay before the second
    // request goes out: it is the deadline by which a reply keeps its priority protection, and a
    // hedged request that waited for the window before sending the second request would be
    // strictly worse than an unhedged one.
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
        // The first participant to settle is the one the decision is taken on. `select_all` polls
        // every pending attempt, so a participant that is already ready wins the poll immediately
        // and the others keep their place in the queue.
        //
        // This clock reading is *only* for the timeout budget below, which is spent across the
        // `.await`. Everything recorded after the await — the participant's arrival time and the
        // decision's elapsed clock — must be re-read: a participant that took 49 ms to answer was
        // being recorded with the previous iteration's timestamp (potentially 0), which moved the
        // eligibility verdicts off by however long the previous settle took.
        let loop_now_ms = started.elapsed().as_millis() as u64;
        // Wait for a participant to settle *or* for the window to expire, whichever comes first.
        // Awaiting settlement alone made the window inert: with a 50 ms window and a 400 ms
        // preferred participant, nothing wakes the loop between them, so the decision is only
        // ever taken once the slow participant has already replied. The race then pays for two
        // upstream calls and still waits for the slower one, which is strictly worse than not
        // hedging.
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
            // The window has gone. A reply that already arrived is still a reply, and the
            // decision below can take it; the participants that have not answered are dropped,
            // which is the documented cost of a hedge and the reason the window is a bound on
            // what the race may cost rather than only on what it may prefer.
            Err(_) => {
                pending = Vec::new();
                None
            }
        };
        let (participant, attempt) = match settled {
            Some(((participant, attempt), _index)) => (participant, attempt),
            None => {
                // Nothing new to record, but the window has gone and the policy can decide on
                // what already arrived. The clock is re-read: a timeout can fire a hair early,
                // and a decision taken on the stale elapsed would refuse an answer it holds.
                let elapsed_now = started.elapsed().as_millis() as u64;
                match select::hedge_decide(&states, window_ms, elapsed_now) {
                    select::HedgeDecision::Resolved(winner) => {
                        match outcomes[winner].take() {
                            Some(Attempt::Answer(response)) => {
                                // The window expired, but an answer is an answer, and it is
                                // committed through the same helper as the in-window winner: the
                                // fallback chain, the rerun factory and the recovery wrap are what
                                // make `on_winner_fail` mean anything, and a window that ran out is
                                // precisely the race most likely to need them.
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
                                // The decision named a participant with no answer to give. Put
                                // it back and stop rather than serve the wrong body.
                                outcomes[winner] = other;
                                break;
                            }
                        }
                    }
                    select::HedgeDecision::NoWinner => break,
                    // The window has not elapsed after all: sleep the remainder and ask again,
                    // since there is no future left to drive the loop.
                    select::HedgeDecision::Waiting => {
                        // The timeout cleared `pending`, so the loop cannot drive anything any
                        // more, and `continue` would exit through the empty-queue condition with
                        // every arrived answer still parked in `outcomes` -- discarded. A Waiting
                        // verdict here can only mean a higher-priority participant is still
                        // unresolved, so it can never win: fall back to the best answer the race
                        // actually holds.
                        if let Some(index) = outcomes
                            .iter()
                            .position(|o| matches!(o, Some(Attempt::Answer(_))))
                        {
                            if let Some(Attempt::Answer(response)) = outcomes[index].take() {
                                // Same helper, same reason as the Resolved arm above: whatever
                                // answer the race holds when the driving stops is committed with
                                // its fallback chain intact, not handed over raw.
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

        // A participant that answered is "arrived"; one that failed is settled and can never win.
        // The clock is re-read here, after the await: this is when the participant actually
        // settled, and recording it against the loop's pre-await reading stamped it with the
        // previous iteration's time.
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

        // A fatal failure — a broken proxy — ends the request rather than the race. The other
        // participants are dropped with it.
        if let Attempt::Fatal { response } = attempt {
            return HedgeOutcome::Fatal {
                response,
                attempted: participant_id(participants[participant]),
            };
        }

        outcomes[participant] = Some(attempt);

        // The decision belongs to one place: `hedge_decide` knows the priority order, the
        // eligibility window and the rule that a lower-priority participant cannot win while a
        // higher-priority one might still reply in time.
        if let select::HedgeDecision::Resolved(winner) =
            select::hedge_decide(&states, window_ms, now_ms)
        {
            let response = match outcomes[winner].take() {
                Some(Attempt::Answer(response)) => response,
                _ => {
                    // The decision named a participant that did not answer, which the rule does
                    // not allow. Rather than serve the wrong answer, keep waiting.
                    outcomes[winner] = None;
                    continue;
                }
            };

            // The participants that passed the race are kept (inside the commit helper): their
            // answers are the fallback for a winner that dies while its body streams, the rerun
            // factory is built for the modes that re-dispatch, and the winner's body is wrapped
            // for recovery. Every path that commits a winner goes through the same helper, so the
            // operator's `on_winner_fail` configuration applies to the race however it ended.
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

    // Every participant failed. The failure to report is the one the ordinary chain would have
    // reported: the last participant that failed *with a response*, unless a later participant
    // failed in a way that produced no response at all, which clears it — the same rule the
    // sequential chain uses.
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

/// Whether this combo keeps a sticky-success preference at all.
///
/// Stickiness is about cache locality, not about racing. A combo that starts at the same step on
/// every request keeps the provider's prompt cache warm, and that is worth having whether or not
/// the combo hedges, so hedging is not a precondition. Round-robin is excluded because spreading
/// load across steps is its whole purpose, and a window of zero is the operator switching it off.
fn sticky_applies(combo: &mr_core::snapshot::ComboPlan) -> bool {
    matches!(
        combo.strategy,
        mr_core::ComboStrategy::Priority | mr_core::ComboStrategy::ResetAwarePriority
    ) && combo.sticky_success_window_secs > 0
}

/// How long an unstated 429 cools the account before it may be tried again.
///
/// A provider that returns 429 without `Retry-After` or a body recovery instant is not naming a
/// window; it is saying "not right now". The account is cooled just long enough that the next
/// request does not immediately re-probe it, while siblings carry the load. This is deliberately
/// far below the configured default (60s), which is for *spent* accounts and balances.
const UNSTATED_RATE_LIMIT_COOLDOWN_MS: u64 = 2_000;

/// The farthest known reset a combo will still dial in its last resort.
///
/// When every step is cooling and the soonest stated recovery lies beyond this horizon, dialling
/// the account would only re-collect the same refusal: the provider has said when it recovers,
/// and the request can answer at once instead of paying a dead round trip. An *unknown* recovery
/// is still dialled — it may be imminent, and a cooldown is only a guess.
const LAST_RESORT_MAX_WAIT_MS: u64 = 5 * 60_000;

/// How long a throttled step is held when a later combo step can serve the request now.
///
/// A hold is only worth its cost when there is nowhere better to be. With a healthy sibling
/// available, the request could be answered in one round trip instead of waiting on a provider
/// that is refusing; the hold therefore gets long enough to ride out a per-minute throttle that
/// is already near its end, and no longer. Measured on antigravity (2026-11-28): of the absorbed
/// 429s that did not clear within the first few polls, none recovered later — every one went on to
/// spend the full two-minute ceiling and fail, so that tail bought nothing but latency.
///
/// A step with no later step keeps the full `max_total_hold_ms`: failing it would fail the
/// request, so waiting out a stated holdoff window is the answer the operator asked for.
const HOLD_CEILING_WITH_SIBLING_MS: u64 = 15_000;

/// The longest a request may sit silently on a throttle before the refusal is surfaced.
///
/// With a healthy sibling step available the wait is bounded to a few poll intervals so the
/// sibling can answer instead of parking the client behind a throttled provider. When no sibling
/// is available, the operator's configured `max_total_hold_ms` is honored in full — silently
/// cutting that budget to fifteen seconds surfaced recoverable windows as errors.
fn rate_limit_hold_ceiling_ms(configured_total_hold_ms: u64, sibling_available: bool) -> u64 {
    if sibling_available {
        configured_total_hold_ms.min(HOLD_CEILING_WITH_SIBLING_MS)
    } else {
        configured_total_hold_ms
    }
}

/// The step to try when every step of a combo is cooling down.
///
/// The one whose accounts recover soonest, because that is the closest thing to a live step the
/// combo has. Steps that were already raced are excluded: they have been tried in this request.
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
            // The ledger counts too: an account whose declared windows are full has no reset the
            // cooldown map knows about, and waking it as a last resort would make the sweep the
            // request that is refused again. Its own declared windows say when it frees.
            let soonest = provider
                .accounts
                .iter()
                .filter(|account| select::account_allows_model(account, &step.model))
                .filter(|account| {
                    select::step_allows_account(step, account)
                        && crate::account_spend::exhaustion_for(
                            &app.quota_store,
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

/// Whether a step is the one the combo's sticky preference points at.
///
/// The same comparison the sequential chain uses, in one place, so the race and the chain agree
/// about which step the preference is about.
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

/// The client's request body with its `model` field replaced.
///
/// Used by the modality fallback, which retries the request against a different model. The
/// replacement is the *client-facing* model id — the same one the client would have sent — because
/// the retry goes back through the whole request path and must be resolved by the snapshot, not
/// carried over from the previous route.
///
/// Returns `None` when the body is not a JSON object, or has no `model` field to replace. Guessing
/// would be worse than refusing: a request retried against the wrong model is a misroute the
/// operator would never see.
fn request_with_model(body: &Bytes, model: &str) -> Option<Bytes> {
    let mut value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let object = value.as_object_mut()?;
    if !object.contains_key("model") {
        return None;
    }
    object.insert("model".into(), serde_json::Value::String(model.to_owned()));
    serde_json::to_vec(&value).ok().map(Bytes::from)
}

/// Read the whole body, refusing anything over the limit.
///
/// `max` is checked before the body is buffered in full, so an oversized upload is refused while it
/// arrives rather than after it has already been held in memory.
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

/// The model name from a scanned head.
/// The model name from a scanned head, with escapes decoded when the model string carried them.
///
/// The scanner's raw range only covers an unescaped string; an escaped one (`"a\/b"`) lands in
/// the head's decoded field instead. Both are the client's model name as far as every consumer
/// here is concerned — key scopes, routing lookup, logging — so the borrowed fast path and the
/// owned fallback meet in one `Cow`.
fn requested_model<'a>(head: &RequestHead, body: &'a [u8]) -> Option<std::borrow::Cow<'a, str>> {
    head.model_str_decoded(body)
}

/// A client key from either header form.
///
/// Both are accepted on every route. Anthropic-shaped clients send `x-api-key`, OpenAI-shaped ones
/// send `Authorization`, and refusing the "wrong" one for a given path would break working clients
/// for no benefit.
pub(crate) fn presented_key(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let v = v.trim();
        if !v.is_empty() {
            return Some(v.to_owned());
        }
    }
    let raw = headers.get("authorization")?.to_str().ok()?.trim();

    // Strip the scheme case-insensitively, and accept it whether or not a space follows. Written as
    // a manual boundary test rather than two `strip_prefix` calls because `HeaderValue` normalises
    // trailing whitespace: `Authorization: Bearer ` arrives as `Bearer`, so a version that only
    // looked for `"Bearer "` would return the literal word "Bearer" as somebody's API key and report
    // it as invalid rather than as missing.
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

/// Authenticate through the relay, allowing only genuinely absent credentials through open mode.
/// Any presented credential — including an invalid one — is always checked and rejected normally.
pub(crate) fn authenticate_request(
    relay: &RelayState,
    no_key_required: bool,
    presented: Option<&str>,
) -> AuthOutcome {
    if presented.is_none() && no_key_required {
        return AuthOutcome::Open;
    }
    match relay.authenticate(presented) {
        // In the bootstrap/no-key configuration the relay's legacy state treats every credential as
        // open. A presented key cannot be validated when no keys exist, so reject it rather than
        // silently treating it as an accepted credential.
        AuthOutcome::Open if presented.is_some() => AuthOutcome::Rejected,
        outcome => outcome,
    }
}

/// Map an authentication outcome onto a response.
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

/// What a 429 body says about *when* the account recovers.
///
/// A bare 429 is a throttle: the provider wants a moment. A 429 that carries a spent window is a
/// different thing — the budget is gone until the instant the provider names. Codex says so with
/// `{"error":{"type":"usage_limit_reached","resets_in_seconds":1233929}}`, and OpenAI's own
/// `rate_limit_reached` details carry the same shape. Treating those as an ordinary throttle parks
/// the account for the configured minute, it comes back, is refused again, and the request fails
/// while a sibling account with quota sits unused.
///
/// Returns the reason plus the millisecond wait the body states. The wait is clamped to a day, the
/// same cap `retry_after_ms` applies, so a bogus value cannot park an account indefinitely.
/// A refusal that is about *this request* rather than the account's standing.
///
/// OpenCode's gateway answers an oversized prefill with a 429 whose body carries a
/// self-describing marker and its own recovery hint:
///
/// `[prefill_cap_refused] the cell is at capacity; retry shortly (after 30 s)`
///
/// That is not a rate limit on the credential. The credential is fine; one request was too big
/// for the cell to admit. Giving it the flat rate-limit cooldown parks a perfectly healthy
/// account for longer than the upstream asked, and letting it grow with the failure count would
/// park it for longer still, on every request that happens to be large. The hint is parsed
/// instead, so the account comes back exactly when the upstream said it would.
fn capacity_refusal(body: &[u8]) -> Option<u64> {
    /// The marker OpenCode uses, and the wait to assume if its hint cannot be read.
    const MARKER: &str = "prefill_cap_refused";
    const FALLBACK_MS: u64 = 30_000;
    let text = std::str::from_utf8(body).ok()?;
    let at = text.find(MARKER)?;
    // The hint reads `after 30 s`. A body that names the marker but not the delay still gets
    // the fallback: retrying a refused prefill at full rate is worse than waiting.
    // The hint reads `(after 30 s)` — the word is parenthesised and the count can be too, so
    // both are trimmed of punctuation before they are compared or parsed. Splitting on
    // whitespace alone would miss `(after` and silently fall back on every real body.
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

/// Whether a 503 refusal says the provider has *no serving capacity for this model right now*.
///
/// Google answers a model it simply cannot place at the moment with
/// `503 UNAVAILABLE`, `reason: MODEL_CAPACITY_EXHAUSTED` and
/// `"No capacity available for model <name> on the server"`. The word "exhausted" in the reason
/// string is the trap: it is not a spent window (that is `RESOURCE_EXHAUSTED` with a reset
/// instant) and not a statement about the credential. It is a cold pool for one model, and it
/// clears on its own within seconds.
///
/// Measured on antigravity, 2026-12-03: 20 sequential single-turn requests to
/// `gemini-4-hydrogen-high` returned 14 answers and 6 of these 503s, interleaved — the same two
/// accounts answered fine a second before and a second after. Before this predicate the 503 landed
/// as `CooldownReason::Backoff`, which `advance_step` treats as a hard refusal, so a single-model
/// request failed in 0.7 s while the capacity it wanted was available and the relay's own 15 s hold
/// budget went unused.
fn names_model_capacity_exhausted(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    lower.contains("model_capacity_exhausted") || lower.contains("no capacity available for model")
}

/// Whether a refusal body says the *plan* does not include the requested model.
///
/// Only transports that can tell the two apart write this member, because the upstream status alone
/// cannot: Cursor answers both a rate limit and a model its Free tier lacks with
/// `resource_exhausted`, and a relay reading the code would park a healthy account for a model it was
/// never going to be allowed to use. The marker is owned by the relay — its transport puts it there,
/// having read the upstream's structured switch-model button — so this is not prose matching.
/// Whether a 404 refusal body is Google's structured 'NOT_FOUND': Cloud Code's way of
/// saying this model has no serving path here.
fn is_google_not_found(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .and_then(|value| {
            // Google/Vertex nest `status` under `error.status`; some upstreams place it at the
            // document root. Read both, matching how the refusal classifier normalizes the same
            // envelope.
            let error = value.get("error");
            let status = error
                .and_then(|e| e.get("status"))
                .or_else(|| value.get("status"))
                .and_then(serde_json::Value::as_str)?;
            (status == "NOT_FOUND").then_some(())
        })
        .is_some()
}

fn names_an_unavailable_model(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(body) else {
        return false;
    };
    value
        .get("error")
        .and_then(|error| error.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("model_unavailable")
}

/// The bound itself may be healthy. Three independent Mistral lines proved `#`, so
/// the model accepts images and this request simply named too many of them. A relay that turns
/// this into evidence of no vision creates the authority to mark a supported modality unsupported
/// on one oversized request and then masks every future modality check behind a misleading
/// local message. A current physical bound can differ by deployment and model, so syntactically
/// accept any current bound.
fn refusal_is_media_count_limit(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    // Mistral and compliant gateways use a structured error object.
    let message = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .as_ref()
        .map(refusal_text)
        .unwrap_or_default()
        .to_ascii_lowercase();
    contains_media_count_limit_phrase(&message) || contains_media_count_limit_phrase(&lower)
}

fn contains_media_count_limit_phrase(text: &str) -> bool {
    matches!(
        text,
        _ if text.contains("total number of images exceeds the maximum allowed")
            || text.contains("image count exceeds")
            || text.contains("too many images")
            || text.contains("maximum number of images")
            || text.contains("image limit")
            || text.contains("number of images exceeds")
            || text.contains("images exceed the maximum")
    )
}

/// Whether a refusal body is Google/Vertex-style `RESOURCE_EXHAUSTED`.
///
/// This is the reset-aware failover signal: the account has exhausted its *current* window, which
/// resets on its own schedule while the sibling accounts keep their own windows. The request must
/// fail over to the next account immediately — and when every account of the provider is exhausted,
/// advance to the next combo step rather than parking the request on a throttle that no amount of
/// waiting on *this* provider will resolve.
fn refusal_is_resource_exhausted(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    lower.contains("resource_exhausted") || lower.contains("resource has been exhausted")
}

/// What a refusal body says about the account, beyond the status code.
///
/// `scope` is the narrow reading the body itself asks for: a refusal that names the plan's limit for
/// one model leaves the account's other models usable, so the cooldown belongs on that model rather
/// than on the credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BodyRefusal {
    reason: select::CooldownReason,
    wait_ms: Option<u64>,
    scope: Option<mr_core::model::CooldownScope>,
}

/// How long a refusal that says the account cannot pay is parked when the body states no reset.
///
/// The configured default is a minute, which is the right guess for a throttle: the window turns
/// over on its own. A balance does not. "Exhausted balance, top up" is a person's job, and probing it
/// sixty times an hour spends a request on every call to learn the same fact. An hour is long enough
/// that a locked account stops poisoning requests and short enough that a top-up is noticed the same
/// afternoon.
const SPENT_BALANCE_PARK_MS: u64 = 3_600_000;

/// How long a model its own provider 404s is parked. A day, not an hour: a model that vanished
/// from the serving path does not come back on a quota schedule, and re-probing costs every
/// request a round trip. A catalog refresh that shows it served again ends the hold early.
const UNROUTABLE_MODEL_PARK_MS: u64 = 86_400_000;
/// How long a Modal/vLLM rental whose workspace was disabled is parked. The workspace can be
/// re-enabled by an operator at any time, so this is a backoff, not a retirement: the account
/// returns to rotation after the park, and a healthy sibling serves in the meantime.
const MODAL_WORKSPACE_DISABLED_PARK_MS: u64 = 600_000;

/// A concurrency refusal clears the moment one in-flight request finishes: the account's
/// slot count, not a clock. The sibling accounts share the provider's limit only when the
/// provider counts them together, and the load-aware picker already prefers the least-busy
/// account, so the right move is fail over now and re-try this account within a second or two -
/// never the stated (or configured) minute a time-based throttle would earn.
const CONCURRENCY_RETRY_MS: u64 = 1_500;

/// The sentence a refusal carries, whichever envelope it arrived in.
///
/// OpenAI and Anthropic nest it under `error.message`; FastAPI-shaped upstreams put it at `detail`;
/// a few send `error` as the string itself. Reading only the first shape is not a cosmetic gap: a
/// locked, unpaid account answered `{"detail":"User is locked. Reason: Exhausted balance. …"}` and
/// because that sentence was invisible the 403 was classified as a failed credential — the wrong
/// reason, a fifteen-minute park, and a retry that could never succeed.
/// A Modal/vLLM rental responses a disabled workspace with 404 and a body naming the
/// workspace (`modal-http: workspace … is disabled`). That is a statement about the rental
/// instance, not about the request, so it must hot-swap to a sibling account rather than
/// behave like a malformed request.
fn modal_workspace_disabled(body: &impl AsRef<[u8]>) -> bool {
    let text = String::from_utf8_lossy(body.as_ref());
    let text = text.to_ascii_lowercase();
    text.contains("workspace") && text.contains("is disabled")
}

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

fn exhausted_by_body(body: &[u8]) -> Option<BodyRefusal> {
    if let Some(wait) = capacity_refusal(body) {
        return Some(BodyRefusal {
            reason: select::CooldownReason::RateLimited,
            wait_ms: Some(wait),
            scope: None,
        });
    }
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let error = value.get("error").unwrap_or(&value);
    let kind = error
        .get("type")
        .or_else(|| error.get("code"))
        .and_then(|kind| kind.as_str())
        .unwrap_or_default();
    // Some providers spell the quota refusal in a `status` field rather than `code`/`type`
    // (Google's RESOURCE_EXHAUSTED), so both are normalized and compared.
    // Google/Vertex nest the `status` field under `error.status` (Antigravity does), while
    // some other upstreams place it at the document root. Reading only the root misreads the
    // familiar RESOURCE_EXHAUSTED body — `code` is numeric there, so the kind stays empty and
    // the refusal lands as `QuotaExhausted` with a long park and a hard failover instead of the
    // short per-account throttle it actually is.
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
        // A codex-shaped `usage_limit_reached` refusal reports its buckets nested
        // (`rate_limits.primary.resets_in_seconds` / `secondary`), and the top-level fields —
        // when present at all — name the *longest* window. Parking the account on the long one
        // while the short bucket clears in minutes is what made every codex account vanish from
        // its combo for a day. The soonest stated recovery is the reset-aware reading.
        let mut candidates: Vec<u64> = Vec::new();
        collect_reset_candidates(error, 0, &mut candidates);
        candidates.iter().copied().min()
    };
    // A structured reset is the strongest statement, but it is not the only one. A body that says
    // when the account recovers, in words, is exactly as actionable, and stopping at the field
    // shape parks a spent account for the configured minute so it can be refused again on the next
    // request. The prose read is only a *signal* when it carries an anchor word ("resets in", "try
    // again in"), so an error message that happens to contain a number is not read as a wait.
    let message = refusal_text(&value);
    let spoken = seconds.is_none().then(|| stated_wait_ms(message)).flatten();
    let announced = seconds
        .map(|s| s.min(86_400).saturating_mul(1000))
        .or(spoken);
    // Google/Vertex-style resource exhaustion (status RESOURCE_EXHAUSTED) usually recovers in
    // seconds to a couple of minutes, not on a billing cycle. A stated reset still wins; without
    // one, cool briefly so a combo can retry the step soon instead of holding it for the sixty
    // second spent-account default.
    let google_short_wait = resource_exhausted.then_some(10_000);

    // Free Code names short request throttles with model-specific codes. Its wording does not
    // contain "rate limit", so classify the structured code before the spent-quota fallback.
    let freecode_throttle =
        |code: &str| matches!(code, "model_device_rate_limited" | "model_rate_limited");
    if freecode_throttle(&kind_lower)
        || value
            .get("code")
            .and_then(serde_json::Value::as_str)
            .is_some_and(freecode_throttle)
        || error
            .get("code")
            .and_then(serde_json::Value::as_str)
            .is_some_and(freecode_throttle)
    {
        return Some(BodyRefusal {
            reason: select::CooldownReason::RateLimited,
            wait_ms: announced,
            scope: Some(mr_core::model::CooldownScope::Account),
        });
    }

    // Freecode scopes a spent weekly Gemini promotion to that model: the response is HTTP 409 with
    // `code: "model_promo_credit_exhausted"` and "You have used your weekly Gemini allowance.
    // Choose another model to keep building." The account's daily allowance is untouched, so
    // parking the credential would take every other model out of rotation while the promotion
    // refills on its own schedule. Scope the park to the model rather than the account.
    let message_lower = message.to_ascii_lowercase();
    if kind_lower == "model_promo_credit_exhausted"
        || message_lower.contains("weekly gemini allowance")
        || (message_lower.contains("choose another model") && message_lower.contains("allowance"))
    {
        return Some(BodyRefusal {
            reason: select::CooldownReason::QuotaExhausted,
            wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
            scope: Some(mr_core::model::CooldownScope::Model),
        });
    }
    // A plan that does not include the model is a refusal about *that model*, not about the
    // credential: the same account can still serve everything else its plan covers. It is read
    // before the money phrases because "Upgrade for unlimited Pro model use" is a plan statement
    // that also names money, and the wider reading would park the whole account for a limit the
    // plan imposes on one model.
    if names_a_plan_limit(message) {
        return Some(BodyRefusal {
            reason: select::CooldownReason::QuotaExhausted,
            wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
            scope: Some(mr_core::model::CooldownScope::Model),
        });
    }
    // A refusal that names a spent *bucket* rather than the credential is also a statement about
    // part of the account, not the whole of it. Mistral's vibe platform bills its paid chat models
    // against an api_budget bucket that is separate from the -vibe-free allowance the same
    // credential serves, and it says exactly that: "API budget exhausted." (2303,
    // billing_api_budget_exhausted) and "You need a subscription to access this API." (2314,
    // billing_no_api_budget_configured). Neither sentence says the credential is dead - the
    // account's -vibe-free models keep answering, and the sandbox probe proved the hour-long
    // account-wide park took them out of rotation along with the spent bucket. Park the model
    // instead, so every model that draws on the spent bucket cools down together while the
    // working siblings stay in rotation.
    if kind_lower == "billing_api_budget_exhausted"
        || kind_lower == "billing_no_api_budget_configured"
        || kind_lower == "billing_vibe_budget_exhausted"
        || message.to_ascii_lowercase().contains("api budget")
        || message.to_ascii_lowercase().contains("vibe budget")
    {
        return Some(BodyRefusal {
            reason: select::CooldownReason::QuotaExhausted,
            wait_ms: announced.or(Some(SPENT_BALANCE_PARK_MS)),
            scope: Some(mr_core::model::CooldownScope::Model),
        });
    }
    // A refusal that names money rather than shape is about the account even when it arrives as a
    // 400. Providers do this: a credit balance can run out and come back as a plain `BAD_REQUEST`
    // with a generic code, which reads as "the request is malformed" and is not cooled down, so a
    // spent account is re-probed on every single request. The wording is the only signal there is.
    let spent_account = mentions_a_spent_account(message);
    if !exhausted && spoken.is_none() && !spent_account && !is_concurrency_refusal(message) {
        return None;
    }
    let wait_ms = announced
        .or(google_short_wait)
        .or_else(|| names_a_spent_balance(message).then_some(SPENT_BALANCE_PARK_MS));
    // A body that states a recovery wait but is an ordinary *throttle* — "Rate limit exceeded …
    // Retry after 12s" — must stay RateLimited: it is not a spent window. Parking it as quota
    // changes its lifecycle (longer default park, different panel wording). Only genuine
    // exhaustion/spend/plan refusals become QuotaExhausted.
    // A concurrency refusal is a slot count, not a clock: fail over to a sibling now (the
    // load-aware picker already prefers the least-busy account) and let this account back
    // within a second or two, instead of holding the request for a throttle minute.
    if is_concurrency_refusal(message) {
        return Some(BodyRefusal {
            reason: select::CooldownReason::RateLimited,
            wait_ms: Some(CONCURRENCY_RETRY_MS),
            scope: Some(mr_core::model::CooldownScope::Account),
        });
    }
    if resource_exhausted
        || (!exhausted
            && !spent_account
            && !names_a_plan_limit(message)
            && is_rate_limit_message(message))
    {
        // Google-style RESOURCE_EXHAUSTED is used for transient per-account cooldowns as well as
        // actual exhausted quota. Without a quota reader proving the account has no remaining
        // capacity, treat it as a rate limit: cool this account, try its siblings, and keep the
        // request waiting rather than leaking the upstream 429 or advancing to another provider.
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

/// Whether a refusal message reads as an ordinary throttle rather than a spent window.
/// Whether a refusal says the account's CONCURRENT-REQUEST slots are full, rather than a window
/// being spent. Phrases are provider-neutral on purpose; the noun is what matters - a
/// concurrency limit is a slot count that frees itself, not a quota a clock refills.
fn is_concurrency_refusal(message: &str) -> bool {
    const PHRASES: [&str; 6] = [
        "concurrency",
        "concurrent request",
        "concurrent_requests",
        "requests in flight",
        "in-flight request",
        "parallel request",
    ];
    let lower = message.to_ascii_lowercase();
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

fn is_rate_limit_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    ["rate limit", "too many requests", "throttl"]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

/// Whether a message says the account itself cannot pay, rather than the request being wrong.
///
/// The phrases are deliberately about *money and balance* and not about throttling: "rate limit",
/// "too many requests" and friends are already answered by the status code, and matching them here
/// would turn an ordinary 429 into a day-long quota park. Nothing in this list names a provider, a
/// model or an error code — it is the small set of English phrases that mean the credit is gone or
/// the plan's quota is spent, which is a statement no retry can change until someone tops up or the
/// window turns over.
fn mentions_a_spent_account(message: &str) -> bool {
    // A quota that comes back on its own is still about the account, but it is not about a balance,
    // so it is parked by the configured default rather than by the hour.
    const WINDOWS: [&str; 10] = [
        "quota exceeded",
        "quota exhausted",
        "exceeded your quota",
        "exceeded your current quota",
        "spend limit",
        "credit limit",
        "resource has been exhausted",
        "check quota",
        // A spent *allowance* phrased as a usage limit. amd-cn answers a used-up daily key
        // point with "Daily usage limit exceeded: at most 1 pt per day (Beijing time) for
        // this key" — a window that is spent, not a throttle, and it names no quota word.
        "usage limit exceeded",
        "daily usage limit",
    ];
    let lower = message.to_ascii_lowercase();
    names_a_spent_balance(message) || WINDOWS.iter().any(|phrase| lower.contains(phrase))
}

/// Whether a message says the account's *balance* is gone, rather than a window being spent.
///
/// The difference decides the park: a spent window turns over on its own, while a balance only comes
/// back when a person pays. The list is English and provider-neutral on purpose — it is the small
/// set of sentences that mean "no money", and it names no vendor, no model and no error code.
fn names_a_spent_balance(message: &str) -> bool {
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
    let lower = message.to_ascii_lowercase();
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

/// Whether a message says the plan does not cover the model that was asked for.
///
/// This is narrower than a spent account and must be read that way: the same credential keeps
/// serving the models its plan does include, so the refusal is parked against the one model. Both
/// halves are required — a plan word and a limit word — because "your plan has been upgraded" and
/// "this model is not included" are different statements, and only the pair means what it says here.
fn names_a_plan_limit(message: &str) -> bool {
    const PLAN: [&str; 6] = [
        "free plan",
        "free tier",
        "your plan",
        "your current plan",
        "your subscription",
        // Mistral's platform answers a model the tier lacks with `tier_not_allowed` and the
        // sentence "This model is not available in your subscription tier" (code 1910). The word
        // "tier" alone carries the plan meaning here, and the sentence names no upgrade path.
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
        // The tier sentence's limit phrasing: the model is simply not offered at this tier.
        "not available in",
    ];
    let lower = message.to_ascii_lowercase();
    PLAN.iter().any(|phrase| lower.contains(phrase))
        && LIMIT.iter().any(|phrase| lower.contains(phrase))
}

/// A recovery instant the provider states in words rather than in a field.
///
/// Bodies in the wild say `Resets every 24 hours`, `It resets in 13h 24m` and `try again in 30
/// seconds`. Those are as actionable as `resets_in_seconds`: the account is spent until the named
/// moment, and a flat one-minute cooldown spends that minute being refused again on every request.
///
/// The anchor word is what makes this safe. A duration is read only when it follows a word that
/// promises recovery, because a bare number in an error message is usually a limit or an offset
/// (`messages must not exceed 5 per request`) and attaching a day's cooldown to a validation error
/// would take a healthy account out of rotation.
fn stated_wait_ms(text: &str) -> Option<u64> {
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
    let lower = text.to_ascii_lowercase();
    ANCHORS
        .iter()
        .find_map(|anchor| {
            lower
                .find(anchor)
                .and_then(|at| duration_after(&lower[at + anchor.len()..]))
        })
        .or_else(|| reset_instant_ms(&lower, time::OffsetDateTime::now_utc()))
}

/// A reset the provider states as a calendar date rather than as a distance in time.
///
/// `Your free allowance is used up. It comes back on 12 Nov 2026 at 15:05 UTC` is the same
/// knowledge as `resets in 4 hours`, just harder to read, and providers that meter a week or a
/// month tend to write it this way. Reading it is worth the code: the alternative is a one-minute
/// guess that walks the account back into the same refusal, sixty times an hour, for a week.
///
/// The shape accepted is narrow on purpose — a promising anchor, then a day, a month name, a
/// four-digit year, and optionally a clock. Anything else is not a reset: a bare date in a
/// validation message must not park an account, so the anchor is required, the year is required
/// (guessing one turns a typo into a year-long cooldown), and a date in the past, or further away
/// than ninety days, is left to the default guess.
/// The positional spellings month_of accepts, indexed by month number, for reading an ISO date.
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
        // A reset the provider states as a clock rather than a calendar day. amd-cn parks a
        // daily key allowance with "It resets at 2026-12-08 16:00 UTC" — the same knowledge as
        // "resets on 12 dec 2026", and leaving it unread re-probed a spent key every request
        // until the config default let it back.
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
    // amd-cn states the reset as an ISO date with a clock -- `2026-12-08 16:00 UTC` -- which
    // has no month name for the loop above to find. Read it directly: the shape is narrow
    // (four digits, dash, two, dash, two) so a version string or an id cannot pose as a date.
    if let Some(rest) = text
        .split("resets at")
        .nth(1)
        .or_else(|| text.split("reset at").nth(1))
    {
        // The anchor is followed by a space (`resets at 2026-12-08`), so leading whitespace
        // has to be skipped before the digits start or take_while stops on it and reads nothing.
        let trimmed = rest.trim_start();
        let digits: String = trimmed
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '-')
            .collect();
        let parts: Vec<&str> = digits.split('-').filter(|s| !s.is_empty()).collect();
        // The digit widths are what make this a date rather than any three numbers: a version
        // string or an id that happens to sit after the anchor has no reason to be 4-2-2.
        if parts.len() == 3 && parts[0].len() == 4 && parts[1].len() == 2 && parts[2].len() == 2 {
            if let (Ok(year), Ok(month_num), Ok(day)) = (
                parts[0].parse::<i32>(),
                parts[1].parse::<u8>(),
                parts[2].parse::<u8>(),
            ) {
                // `month_num - 1` would underflow on 0 and index past the table on 13, so the
                // range is checked before it is used as an index.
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

/// A `HH:MM` clock within the next few words, as in `at 15:05 UTC`.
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

/// Read a human duration at the start of `rest`: `13h 24m`, `24 hours`, `45 minutes`, `2 days`.
///
/// Returns `None` unless at least one number was followed by a unit, so `resets in 3 requests` is
/// not a wait. Units are matched by their first letter (`s`, `m`, `h`, `d`), with `mo` excluded so
/// that "months" cannot be read as minutes; the result is clamped to a day by the caller.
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
        // `ms` is milliseconds, not minutes: OpenAI states a sub-second throttle as "try again in
        // 20ms", and reading it by its first letter parked the account for 20 minutes.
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

/// The hold of a request behind a down auto-started rental endpoint, across its re-dials.
#[derive(Debug, Clone)]
struct AutoStartHold {
    /// When the provider's cold-start budget runs out and the request must stop holding and let
    /// the ordinary park and failover run.
    ///
    /// Measured from the request's own start, not from the moment the hold began: a dial that has
    /// already spent most of the budget must not be given a full second one, and a client's own
    /// total timeout (when set) is the ceiling the deadline respects.
    deadline: std::time::Instant,
    /// How long the next re-dial waits: 5 s, 10 s, then 15 s and held there. Growing past the
    /// ceiling would make the probe slower than the boot it is waiting for.
    next_wait: Duration,
}

/// The body Modal's proxy writes when the hostname names an app that is not deployed.
///
/// A stopped, never-deployed or renamed Modal app does not refuse the connection: Modal's edge
/// still accepts it and answers `404` with this line. That is why it has to be recognised
/// separately from every other 404 — the status alone is indistinguishable from a client that
/// mistyped a path, and the two want opposite handling.
const MODAL_NO_SUCH_FUNCTION: &str = "invalid function call";

/// Whether a refusal body is Modal saying "no app is deployed at this hostname".
///
/// Narrow on purpose. `vllm` answers a genuinely wrong path with its own JSON 404, and treating
/// that as a down signal would spend a deploy on every typo a client makes.
fn is_modal_no_such_function(body: Option<&[u8]>) -> bool {
    body.is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(MODAL_NO_SUCH_FUNCTION))
}

/// Whether a dial result is a *down signal* for a `modal-vllm` endpoint: the endpoint is not up
/// (a connection refused, a DNS failure or a connect timeout), it is still answering while its
/// app scales from cold (`HeadersTimeout`/`TtfbTimeout` while Modal holds the dial through the
/// boot), or it answered 502/503 — the two statuses a down or cold Modal endpoint produces.
///
/// A `404` carrying Modal's `invalid function call` is also a down signal, and it is the one that
/// mattered most: a rental that was stopped, renamed or never deployed still resolves and still
/// answers, so it produced no connection error and no 502 — only that 404. Without this arm the
/// auto-start hold never fired for an undeployed app, the request fell through to the ordinary
/// `InvalidRequest` park, and the operator saw `404 invalid function call` for a machine the
/// router was supposed to start. That is the failure this arm exists to end.
///
/// Every other result is not a down signal: a 4xx refusal means the endpoint answered, and a
/// mid-stream `Body` error or a proxy failure means something else broke entirely, so neither
/// may start a deploy.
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
                // Modal's edge answers `303 See Other` while the app behind it has no worker to
                // hand the request to -- the window between `modal deploy` finishing and the
                // container opening its port. It is a redirect, and the relay client does not
                // follow redirects, so without this arm that boot looks like a refusal and the
                // request fails over exactly while the machine it was waiting for is coming up.
                // Holding is what turns it into the answer a caller expects.
                || resp.status == StatusCode::SEE_OTHER
                // The undeployed-app case: an edge that answers is still an edge with no app
                // behind it. The body is what separates it from a mistyped client path.
                || (resp.status == StatusCode::NOT_FOUND
                    && is_modal_no_such_function(
                        resp.body.first_frame_bytes().map(|b| b.as_ref()),
                    ))
        }
        _ => false,
    }
}

/// Whether this provider is a GPU *rental* - a machine we started, which can be booting -
/// rather than a hosted API.
///
/// The distinction is the whole safety of the auto-start hold. A rental that answers 502 is
/// usually a container still pulling weights, so holding the request is the honest answer; a
/// hosted API that answers 503 is having an outage, and holding for the cold-start budget would
/// park every client for minutes and then fail anyway.
///
/// Two things mark a rental, because rentals reach configuration by two different roads:
///
/// * `serve` in [`Provider::extra`], which `create-serve-deployment` writes when a Kaggle or
///   Colab tunnel is bound to a provider. That record only exists for a session we started.
/// * [`Dialect::ModalVllm`], which is by construction a Modal app we deploy ourselves.
///
/// An account whose `secret_ref` names a `rental:` slot is deliberately *not* sufficient on its
/// own: the operator can attach one to any provider, and a marker that can be set by accident is
/// not a gate.
fn is_rental_endpoint(provider: &mr_core::snapshot::ProviderPlan, dialect: Dialect) -> bool {
    dialect == Dialect::ModalVllm || provider.rental
}

/// Which cooldown a status code deserves.
fn classify_status(status: StatusCode, modal_cold_start: bool) -> select::CooldownReason {
    match status.as_u16() {
        // The credential is wrong. Retrying cannot fix that, and the long cooldown is what stops the
        // logs filling with the same unchanged failure while nobody acts on it.
        401 | 403 => select::CooldownReason::AuthFailed,
        402 => select::CooldownReason::QuotaExhausted,
        429 => select::CooldownReason::RateLimited,
        // A client error (400, 404, 422…) is the client’s fault. Do not cool down the account
        // and do not retry: another account would reject the same malformed request.
        400 | 404 | 405 | 413 | 415 | 422 | 501 => select::CooldownReason::InvalidRequest,
        503 if modal_cold_start => select::CooldownReason::ColdStart,
        _ => select::CooldownReason::Backoff,
    }
}

/// A `retry-after` in milliseconds, accepting only the seconds form.
///
/// The seconds form is easy; the HTTP-date form is where implementations break, because taking the
/// digits out of `Wed, 21 Oct 2026` and reading them as seconds produces a cooldown measured in
/// decades. Returning `None` for the date form is deliberate: the configured default is a better
/// answer than a confidently wrong measurement, and the date form is rare enough that it is an
/// acceptable loss.
pub(crate) fn retry_after_ms(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    let secs: u64 = raw.parse().ok()?;
    // Capped, so a provider sending a bogus large value cannot park an account indefinitely.
    Some(secs.min(86_400).saturating_mul(1000))
}

/// A stated reset delay, in seconds, with the millisecond misread corrected.
///
/// A real quota-window delay is minutes to a month — at most ~2.6 million seconds. A `resets_in_seconds`-style
/// field carrying anything from ~3 years upward is a millisecond count of the same statement
/// (observed in the wild: `resets_in_seconds: 252` beside a cooldown computed as exactly
/// 86_400_000 ms). Reading the millisecond form as seconds parks a healthy account for a day,
/// which is how a provider with remaining quota ends up skipped — the unit, not the quota.
pub(crate) fn stated_reset_delay_secs(raw: u64) -> u64 {
    const DELAY_MS_FLOOR: u64 = 100_000_000; // 100e6 s ≈ 3.2 years: no reset delay is this long
    let secs = if raw >= DELAY_MS_FLOOR {
        raw / 1000
    } else {
        raw
    };
    secs.min(86_400)
}

/// A stated reset instant, in epoch seconds, with the millisecond misread corrected.
///
/// The same hazard as [`stated_reset_delay_secs`] for `resets_at`-style fields: epoch
/// **milliseconds** (≈1.8×10¹² today) read as epoch seconds would put the recovery in year 58,000
/// and clamp the park to the 24-hour ceiling.
pub(crate) fn stated_reset_instant_secs(raw: u64) -> u64 {
    const INSTANT_MS_FLOOR: u64 = 100_000_000_000; // 1e11 s ≈ year 5138: not a real epoch second
    if raw >= INSTANT_MS_FLOOR {
        raw / 1000
    } else {
        raw
    }
}

/// Collect every stated reset a refusal body carries, as second-denominated delays, soonest last.
///
/// Walks the refusal's objects to a bounded depth, reading the field names providers actually use
/// for a recovery: a delay (`resets_in_seconds`, `reset_after_seconds`, `retry_after_seconds`) and
/// an absolute instant (`resets_at`, `resets_at_epoch`). A delay that cannot be a real count of
/// seconds is read as its millisecond spelling; an instant is converted against the wall clock.
///
/// Callers take the **minimum**: when a refusal reports several buckets (codex's five-hour session
/// beside its weekly window), the soonest recovery is the reset-aware one — parking the account on
/// the longest bucket is how an account with a fresh short window ends up skipped for a day.
/// A duration stated with its own unit, in milliseconds: `"0.540642551s"`, `"540.642551ms"`,
/// `"2m30s"`, `"1h"`.
///
/// Google's `RetryInfo` and `ErrorInfo` put the recovery the account is actually waiting for here,
/// as a decimal string with a unit suffix, and the prose that accompanies it ("Resets in 0s")
/// discards the fraction entirely. A `0.54s` wait rounded to a whole second reads as "resets now",
/// which is the opposite of the truth. Reading the fraction matters for the same reason the unit
/// matters: a tenth of a second is a real window, and the difference between 0 and 1 is the
/// difference between failing over and holding.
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

/// The seconds until an RFC 3339 instant, never negative and capped at a day.
///
/// `quotaResetTimeStamp: "2026-11-29T15:45:01Z"` is an absolute statement of the same recovery
/// the relative fields give, and comparing it against the clock is the only way to read it.
/// An instant that has already passed yields `None` rather than zero: callers take the minimum
/// of the candidates, so a zero would out-vote the real delay stated beside it in the same body.
pub(crate) fn reset_instant_secs_from_rfc3339(text: &str) -> Option<u64> {
    let parsed =
        time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()?;
    let delta = parsed - time::OffsetDateTime::now_utc();
    if delta.is_negative() {
        // The instant has already passed. Saying "wait zero" is not a measurement of a
        // recovery — it is the absence of one, and callers take the *minimum* of the
        // candidates, so a zero here would out-vote the real delay sitting beside it in the
        // same body. `RetryInfo.retryDelay: "0.540642551s"` beside an already-elapsed
        // `quotaResetTimeStamp` would otherwise collapse to a 0 ms cooldown and skip the
        // park the sub-second value was asking for. An elapsed instant is not an answer;
        // `None` lets the sibling field speak.
        return None;
    }
    // Rounded up, for the same reason `unit_duration_ms` rounds up: a positive delta under a
    // second still needs the account parked long enough not to be re-probed immediately. The
    // signed `i128` is safe to narrow here because the negative case returned above.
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
                // A distance in time stated as a *string with a unit* is the same statement as
                // the integer field below, and Google states it this way: a RESOURCE_EXHAUSTED
                // refusal carries `RetryInfo.retryDelay: "0.540642551s"` beside
                // `ErrorInfo.quotaResetDelay: "540.642551ms"`, with the prose saying "Resets in
                // 0s". None of those are integers under a `resets_in_seconds`-style key, so every
                // one was ignored and the refusal fell through to the ten-second
                // RESOURCE_EXHAUSTED default — parking a healthy account for twenty times the
                // wait the provider had just named, and failing the request when the capacity was
                // back in half a second.
                if let Some(text) = inner.as_str() {
                    if lower.contains("retrydelay")
                        || lower.contains("retry_delay")
                        || lower.contains("resetdelay")
                        || lower.contains("reset_delay")
                    {
                        if let Some(ms) = unit_duration_ms(text) {
                            // Rounded up to the second the vector is denominated in, and never
                            // down to zero: a sub-second recovery still needs the account parked
                            // long enough not to be re-probed on the very next sweep.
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

/// The provider's own path for the client's route, if it has one.
///
/// `route_overrides` is keyed by the route's *configuration* spelling — "chat-completions",
/// "responses", "messages" — not by the raw request path, so the lookup is by
/// [`RouteKind::as_config_key`]. A key that still looks like a raw request path can never match,
/// and it is worth saying so by name rather than leaving the operator to wonder why the override
/// never fires. That warning is a report, not a fallback: it is made even when the canonical key
/// is present, because the stray key is a mistake either way.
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

/// The path to put on the upstream URL, and where it came from.
///
/// The distinction matters for one thing only: whether a version segment may be added to a path
/// that has none. A path the dialect produced may have one filled in; an operator's own path is
/// used exactly as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UpstreamPath<'a> {
    /// A path the dialect produced: the dialect's own default, or the translator's path.
    Dialect(&'a str),
    /// An operator's explicit `route_overrides` path.
    Operator(&'a str),
}

/// The path for one attempt, and where it came from.
///
/// The precedence is: the provider's own `route_overrides` entry for the client's route, then a
/// path the translator produced, then the dialect's default path for that route.
///
/// The override comes first because it is the operator's explicit statement of where *this*
/// provider serves *this* route, and that is strictly more specific than a path derived from a
/// dialect's naming convention. A translator path is a convention; an override is a fact about
/// the provider, and the fact wins.
///
/// Copilot is the exception. Its base host comes from its OAuth token, and it has no upstream
/// path of its own for an override to replace, so it keeps the translator's path — or, failing
/// that, the Copilot default.
///
/// The count-tokens route is the other exception. A translator names the endpoint for a
/// *generation* — `/v1/messages`, `/v1/chat/completions` — and a count asked on one of those is a
/// billed generation rather than a count. So for that route the dialect's own path wins over a
/// translator's, and the count can only ever reach a counting endpoint.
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

/// The version segment a dialect's canonical path starts with.
///
/// `None` for the dialects whose upstream paths carry no version segment: Codex's `/responses`,
/// Copilot's `/chat/completions` and Command Code's `/alpha/generate`.
fn dialect_version(dialect: Dialect) -> Option<&'static str> {
    match dialect {
        Dialect::OpenAi | Dialect::MistralVibeApi => Some("v1"),

        Dialect::Anthropic => Some("v1"),
        // The plan base URL is `…/api/v1/zcode-plan/anthropic`, i.e. it already carries the `v1` of
        // the API prefix but not the one the Messages endpoint needs, so the version is added.
        Dialect::Zcode => Some("v1"),
        // Freecode's base URL already ends in `/workspace/inference/v1`: the Messages path this
        // dialect builds is `/messages` relative to it, and no second version is added.
        Dialect::Freecode => None,
        Dialect::Google => Some("v1beta"),
        Dialect::GoogleAiStudio => Some("v1beta"),
        Dialect::Antigravity => Some("v1internal"),
        Dialect::Codex => None,
        Dialect::Copilot => None,
        Dialect::CommandCodeGo => None,
        Dialect::ModalVllm => None,
        // Freebuff's base URL ends in `/api/v1`: the version is already in the base, and the paths
        // this dialect builds (`/chat/completions`, the session and run paths in
        // `freebuff_transport`) are relative to it.
        Dialect::Freebuff => None,
        // Cursor's base URL is an *origin*, not a path prefix, and the RPC path is absolute
        // (`/agent.v1.AgentService/Run`). Nothing is ever appended to it, so there is no version
        // segment to add — and adding one would produce a path the server does not serve.
        Dialect::Cursor => None,
        // Claude Code's base is `https://api.anthropic.com/v1`, the same API prefix the plain
        // Anthropic dialect uses, and its endpoints are the same `/v1/messages` pair.
        Dialect::ClaudeCli => Some("v1"),
    }
}

/// Whether a path segment looks like a version segment: a "v" followed by a digit.
///
/// "v1", "v2", "v1beta" and "v4" qualify. The test is a prefix test, so
/// "v1internal:generateContent" — where the version and the action share one segment — qualifies
/// too, and that is what stops Antigravity's path from being given a second version.
/// Whether a path segment looks like an API version: a `v` followed by a digit.
///
/// A prefix test, not a full match: `v1`, `v1beta`, `v4` and `v1internal:generateContent` all
/// qualify. Shared with the realtime socket's URL builder, which applies the same rule to the
/// path it was handed.
pub(crate) fn is_version_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some('v')) && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Whether a path segment is a version and nothing else: `^v\d[a-z0-9]*$`.
///
/// "v1", "v4" and "v1beta" qualify. "v1internal:generateContent" does not, because the colon
/// means the segment carries the action as well as the version — and that segment is the one
/// Antigravity's path needs. A pure version segment is a version that can be replaced by
/// another: the base URL's version takes its place, so that the URL carries exactly one.
pub(crate) fn is_pure_version_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some('v'))
        && chars.next().is_some_and(|c| c.is_ascii_digit())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
}

/// The version segment a base URL carries, if it has one.
///
/// The segment does not have to be the last one: DeepInfra's base is
/// "https://api.deepinfra.com/v1/openai", and the version there is "v1", not "openai". The job of
/// this lookup is to answer "does the base URL already carry a version?", because the rule it
/// feeds is that the version appears exactly once in the final URL — so the last version-like
/// segment anywhere in the base's path is the one that counts.
///
/// The host is not a path segment: for "https://api.openai.com/v1" the path is "v1", and for
/// "https://api.deepseek.com" there is no path at all.
pub(crate) fn base_version_segment(base: &str) -> Option<&str> {
    // A query string is not part of the path.
    let base = base.split('?').next().unwrap_or(base);
    // The path begins after the authority, which begins after the scheme.
    let after_scheme = base.split_once("://").map_or(base, |(_, rest)| rest);
    let path = after_scheme
        .find('/')
        .map(|index| &after_scheme[index + 1..])?;
    path.split('/').rfind(|segment| is_version_segment(segment))
}

/// Build the upstream URL.
///
/// The version segment appears exactly once. The base URL may carry one
/// ("https://api.openai.com/v1") and the path may carry one ("/v1/chat/completions"), and joining
/// them gives "…/v1/v1/chat/completions"; or the base may carry none
/// ("https://api.deepseek.com") and the path may carry none ("chat/completions"), which drops the
/// version altogether. So a duplicated version is dropped, and a missing one is added — the second
/// only for a path the dialect produced.
///
/// The base's version is the one that stands. A path the dialect produced carries the dialect's
/// version ("v1" for OpenAI, "v1beta" for Google), and the base may carry a different one — the
/// GLM coding surface's base ends in "v4" — so the path's version is replaced by the base's
/// rather than sitting beside it. An operator's `route_overrides` path is theirs, spelled out:
/// only a version that is exactly the base's is dropped from it, and nothing is ever added.
fn build_url(step: &StepPlan, path: UpstreamPath<'_>) -> Option<String> {
    let base = step.base_url.trim_end_matches('/');
    if base.is_empty() {
        return None;
    }
    let (raw, is_operator) = match path {
        UpstreamPath::Dialect(p) => (p, false),
        UpstreamPath::Operator(p) => (p, true),
    };
    // A declared path may be relative. Command Code's own constant is `alpha/generate`, with no
    // leading slash, because it reads as a path fragment rather than a route; the base has just had
    // its trailing slash trimmed, so concatenating the two produced `…commandcode.aialpha/generate`.
    // The separator is supplied here so that no constant has to remember to include it.
    let mut segments: Vec<&str> = raw
        .trim_start_matches('/')
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    let base_version = base_version_segment(base);

    // A version the base already carries is not repeated.
    if let Some(version) = base_version {
        // A path the dialect produced gives up its own version, whatever it is called: the
        // base's version is the one the URL carries. An operator's path gives up only a version
        // that is exactly the base's — a version the operator wrote that differs is theirs, and
        // is never replaced.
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
    // A version the base does not carry is added, but only to a path the dialect produced.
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

/// The default upstream path for a dialect and a route.
///
/// The route matters: an OpenAI-shaped provider serves six routes, and an embeddings request sent
/// to its chat-completions path reaches the wrong endpoint. The dialect's convention says where
/// each route lives; a provider that deviates from it says so in `route_overrides`.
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
            // The family prefix only: a read names its render by id in the path, and that path is
            // the client's own, so the capability-addressed proxy forwards it verbatim rather than
            // building it from this default. Naming a concrete job here would send every poll to
            // the same non-existent video.
            RouteKind::VideoRetrieve | RouteKind::VideoContent => "/v1/videos",
            RouteKind::RealtimeClientSecrets => "/v1/realtime/client_secrets",
            RouteKind::RealtimeCalls => "/v1/realtime/calls",
            RouteKind::Search => "/v1/search",
            RouteKind::Ocr => "/v1/ocr",
            RouteKind::VoiceList => "/v1/audio/voices",
            // An Anthropic client is translated, so the translator names the path. These are the
            // fallback for a request that was not translated.
            RouteKind::Messages | RouteKind::CountTokens => "/v1/chat/completions",
        },
        Dialect::Anthropic => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            // Every other route falls back to the messages path: an OpenAI client is translated,
            // so the translator names the path.
            _ => "/v1/messages",
        },
        // ZCode is the same Anthropic Messages surface on a different origin. Its count-tokens
        // path is named for completeness only: the route is answered locally for this dialect (the
        // app never asks the endpoint to count, and a count sent to `/v1/messages` would be billed
        // as a generation), so nothing reaches it in practice.
        Dialect::Zcode => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            _ => "/v1/messages",
        },
        // Claude Code posts to the same two endpoints on the same host as the plain Anthropic
        // dialect. What differs is the body's identity block and the credential's headers, not
        // the address.
        Dialect::ClaudeCli => match route {
            RouteKind::CountTokens => "/v1/messages/count_tokens",
            _ => "/v1/messages",
        },
        // Freecode's base ends in `/workspace/inference/v1`, so the Messages path is relative to
        // it — the same shape as Anthropic with the version already in the base.
        Dialect::Freecode => match route {
            RouteKind::CountTokens => "/messages/count_tokens",
            _ => "/messages",
        },
        Dialect::Google => "/v1beta/models:generateContent",
        Dialect::GoogleAiStudio => "/v1beta/models:generateContent",
        Dialect::Antigravity => "/v1internal:generateContent",
        Dialect::Codex => "/responses",
        // Copilot is OpenAI-shaped and its host serves the platform's other surfaces natively:
        // `/responses`, `/embeddings` and `/models` exist beside `/chat/completions` (the provider
        // guide documents them). Routing a /v1/responses call to the chat path returned a chat
        // answer shape to a Responses client; each native path it advertises is now its own arm.
        Dialect::Copilot => match route {
            RouteKind::Responses => "/responses",
            RouteKind::Embeddings => "/embeddings",
            RouteKind::Models => "/models",
            _ => "/chat/completions",
        },
        Dialect::CommandCodeGo => "/alpha/generate",
        Dialect::ModalVllm => "/v1/chat/completions",
        // Freebuff's base URL already carries the API prefix (`https://www.codebuff.com/api/v1`),
        // so the path is relative to it — the same shape as Copilot. The chat path is also where an
        // unrecognised route lands: the transport wraps only chat turns, and this dialect serves
        // nothing else.
        Dialect::Freebuff => "/chat/completions",
        // Not reachable in practice: a Cursor attempt is opened by `cursor_transport`, which builds
        // its own request and never asks this function for a path. It is named here rather than
        // defaulted to a chat path because a chat path does not exist on that host, and a wrong
        // path in an error message sends the operator looking in the wrong place.
        Dialect::Cursor => "/agent.v1.AgentService/Run",
    }
}

/// The per-request headers ZCode's app attaches to a model request.
///
/// Four ids, and nothing else: `x-request-id` and `x-zcode-trace-id` are fresh for every attempt,
/// `x-zcode-session-type` is `main` because a relay request is a turn somebody asked for, and
/// `x-session-id` is the client's own conversation marker when it sent one — with the `sess_` and
/// `subagent_agent_` prefixes the app strips before putting it on the wire.
///
/// `anthropic-version` is set only when the provider row did not already supply it: the AI SDK's
/// Anthropic client always sends it, so a request without one is not a request the app could make,
/// but an operator who pinned a different value keeps it.
///
/// A session id is minted when the client sent no marker. The app always has a conversation to name,
/// and a request the endpoint cannot correlate is a request it can reject; the cost of the minted id
/// is that two turns of one conversation do not share it, which is why the client's own marker is
/// preferred whenever there is one.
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

/// Normalise a client's conversation marker into the id ZCode's endpoint expects.
///
/// Returns `None` for a marker that cannot be an id on this wire: the app strips a `sess_` or
/// `subagent_agent_` prefix, and its source-header sanitiser drops anything outside printable ASCII.
/// Normalising here rather than forwarding verbatim keeps a marker that was meaningful to the client
/// from reaching an endpoint that would reject it.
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

/// Build the outgoing headers for one attempt.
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
            // A malformed header in a provider's configuration is an operator typo. Skipping it logs
            // the problem; refusing every request would turn a typo into an outage.
            tracing::warn!(header = %name, "skipping an invalid provider header");
            continue;
        };
        map.insert(n, v);
    }

    // OAuth platforms declare the static fingerprint the wire actually requires (Copilot's
    // Editor-Version and friends). Provider headers win when present; the platform list is the
    // floor so a provider with empty headers still identifies itself instead of getting a hard
    // 400 from an upstream that treats the fingerprint as mandatory.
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

    // A translated body is JSON by construction, so the client's content type is dropped for it —
    // forwarding `multipart/form-data` alongside a JSON body would be a lie the upstream acts on.
    // Untranslated bodies keep the client's content type, so multipart uploads stay multipart.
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

    // Command Code and Codex answer only in `text/event-stream`, whatever the client asked for. A
    // non-streaming client still gets an event stream from upstream; the relay folds it back into
    // one JSON document on the way out. Asking for JSON here would get a JSON *error* instead.
    if head.wants_stream() || force_stream {
        map.insert("accept", HeaderValue::from_static("text/event-stream"));
    }

    // Command Code will not answer without these two: they are how its CLI identifies itself, and
    // the constants live next to the translator that writes the body so the two cannot drift apart.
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

    // ZCode's plan endpoint is Anthropic Messages behind the desktop app's own correlation
    // headers. `apply_auth` has already put the credential in `x-api-key`; what is left is what the
    // app's attribution layer attaches to every model request, and `x-session-id` is the one its
    // signing layer refuses to sign without. The app's *identity* headers — `User-Agent`,
    // `X-ZCode-App-Version`, `X-Title`, `X-Platform` and the `X-Client-*` family — are deliberately
    // absent: they ride its configuration requests, not its model requests, and a header the app
    // would never send is exactly what this dialect exists to avoid.
    if step.dialect == Dialect::Zcode {
        zcode_attribution_headers(&mut map, client_session_hint(client_headers));
    }

    // Freecode Desktop's workspace inference endpoint requires the bundled engine User-Agent
    // (`opencode/latest/2.5.1/cli`), desktop surface and funded catalog headers
    // (`x-freecode-surface: desktop`, `x-freecode-desktop-funded-catalog: 1`), non-empty
    // conversation correlation headers, `accept: application/json`, and `accept-encoding: identity`
    // alongside the per-request DPoP proof and desktop client identity headers already added above.
    // Strip legacy non-desktop headers (`x-freecode-architecture`, `x-freecode-timezone`) that may
    // remain in older persisted provider configs.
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

    // The Mistral platform gates on the official Vibe CLI's identity (the `user-agent` must
    // match a request Vibe itself would send), so the dialect owns this header outright: an
    // operator template pinning some other agent's UA would turn every account into a client
    // Mistral has never seen. The value lives beside the flow's own constants.
    if step.dialect == Dialect::MistralVibeApi {
        map.insert(
            "user-agent",
            HeaderValue::from_static(mr_core::published::mistral::USER_AGENT),
        );
    }

    // Claude Code's subscription surface. `apply_auth` has already produced `Authorization:
    // Bearer` from `AuthKind::OAuth`; what the Messages API additionally validates is the CLI
    // fingerprint — the beta flag that accepts an `sk-ant-oat*` token at all, the version the CLI is
    // built against, the client marker, and the CLI's own `User-Agent`. `x-api-key` is never sent:
    // a subscription token on that header is refused, and the `claude-code` template configures
    // OAuth auth so a key-shaped credential cannot end up there by accident. The body side of the
    // fingerprint — the identity sentence in `system` — is `mr_dialects::claudecli`'s business.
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

    // Cloud Code refuses clients below a rolling minimum build ("This version of Antigravity is
    // no longer supported"). The recorded fingerprint is a browser User-Agent whose version is a
    // literal, so rewrite just that token from the release feed; every other recorded header stays
    // exactly as the operator configured it.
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
        // Wire capture of the real CLI (2026-11-28) shows exactly these headers on the
        // generate call: Host, User-Agent, Content-Length, Authorization, Content-Type,
        // Accept-Encoding. No `x-goog-api-client`, no `client-metadata` — earlier additions of
        // those were extra identity the backend had never matched against, so they are not
        // sent. The UA itself already carries the `cl=` build token.
    }

    map
}

/// The client route a request arrived on, from its path.
///
/// The fallback is Chat Completions because that is the route an unknown path cannot have reached:
/// `router()` registers an explicit list, and a path outside it is a 404 before this is called.
fn route_kind_for(path: &str) -> RouteKind {
    // Exact paths first: a path that is exactly a route can never be confused with a prefix of a
    // sibling, and reading them in one table is what makes "every registered route maps to its own
    // kind" checkable at a glance.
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

    // Paths that carry an id after a fixed prefix. Videos are the only family whose *read* is
    // addressed by id in the path rather than by a model in the body, so the suffix decides between
    // the metadata read and the binary content read.
    if let Some(rest) = path.strip_prefix("/v1/videos/") {
        let rest = rest.trim_end_matches('/');
        if !rest.is_empty() {
            return match rest.strip_suffix("/content") {
                Some(id) if !id.is_empty() && !id.contains('/') => RouteKind::VideoContent,
                _ => RouteKind::VideoRetrieve,
            };
        }
    }

    // Anything else is a chat-completions request. The fallback is deliberate rather than an error:
    // a client may spell the chat path with a trailing slash, and a 404 for a path the router does
    // not serve is produced by axum's own fallback, not by this function guessing wrong.
    RouteKind::ChatCompletions
}

/// Apply a provider's auth to the outgoing headers.
///
/// A credential is **never** placed in a URL. Query-parameter auth is recognised and deliberately not
/// applied: a key in a URL ends up in provider logs, in intermediary logs and in browser history, and
/// no provider in the catalogue requires it.
fn apply_auth(headers: &mut HeaderMap, auth: &AuthKind, credential: Option<&str>) {
    let Some(secret) = credential else {
        // Sending an empty `Authorization` would have the provider parse it and reject it with a
        // confusing message. Sending nothing lets it say "missing credentials", which is true.
        return;
    };

    if matches!(auth, AuthKind::Modal) {
        let Some((key, token_secret)) = secret.split_once('.') else {
            tracing::warn!(
                "could not build a Modal auth header; the credential must be TokenId.TokenSecret"
            );
            return;
        };
        match (
            HeaderValue::from_str(key),
            HeaderValue::from_str(token_secret),
        ) {
            (Ok(key), Ok(token_secret)) => {
                headers.insert("modal-key", key);
                headers.insert("modal-secret", token_secret);
            }
            _ => tracing::warn!(
                "could not build a Modal auth header; the credential contains invalid header bytes"
            ),
        }
        return;
    }

    let (name, value) = match auth {
        AuthKind::Bearer => ("authorization".to_owned(), format!("Bearer {secret}")),
        AuthKind::ApiKeyHeader { header } => (header.to_ascii_lowercase(), secret.to_owned()),
        AuthKind::Header { name, prefix } => {
            let value = if prefix.is_empty() {
                secret.to_owned()
            } else {
                format!("{prefix}{secret}")
            };
            (name.to_ascii_lowercase(), value)
        }
        AuthKind::Modal => unreachable!("modal auth is handled above"),
        AuthKind::QueryParam { .. } => {
            tracing::warn!(
                "query-parameter authentication is not applied; the credential will be missing"
            );
            return;
        }
        AuthKind::OAuth { .. } => {
            // The token exchange happens in the control plane, but the relay refreshes an expiring
            // token itself just before use (`Refresher::ensure_fresh`, called in the step loop above)
            // so a long-lived relay does not need a restart to pick up a new access token. By the
            // time this runs, `secret` is already the current access token.
            ("authorization".to_owned(), format!("Bearer {secret}"))
        }
    };

    match (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(&value),
    ) {
        (Ok(n), Ok(v)) => {
            headers.insert(n, v);
        }
        _ => tracing::warn!("could not build an auth header; the credential will be missing"),
    }
}

/// Share one upstream-body observation between the key and account ledgers.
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

/// Build the client-facing response, translating the body back when the request was translated.
///
/// `translated` is whether `translate_request` produced a body. It is the response half's only
/// signal, and it is deliberately the same flag: a pairing that needed no request translation needs
/// no response translation either, and deriving the two from one decision is what stops them
/// disagreeing. `translate_request` already knows the answer — `is_passthrough` is documented as a
/// necessary but not sufficient condition, so re-deriving it here could only introduce a second,
/// subtler opinion.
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
        let mut state = StreamState::default();
        let mut commandcode = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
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
                Some(chunk) => translate_stream_chunk(
                    &ctx,
                    &mut commandcode,
                    &mut responses,
                    &mut state,
                    pending,
                    &chunk,
                ),
                None => flush_stream_chunk(
                    &ctx,
                    &mut commandcode,
                    &mut responses,
                    &mut state,
                    pending,
                    failed,
                ),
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

/// Forward raw SSE frames except the OpenAI usage-only report. Inspection is bounded even when
/// the upstream sends a long event or never puts a blank line on the wire.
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
                // Forward an oversized event as-is. Keep enough bytes to detect a split CRLF
                // boundary and resume filtering the following event.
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

/// Keep framing and failure state with the body that owns it. The terminal marker lets a
/// translator emit its closing frames after a clean EOF or report a truncated answer.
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

/// Per-stream translation state for the dialects that used to keep it in a `thread_local!`.
///
/// The relay runs a multi-threaded runtime, so a thread-local cannot separate two answers in
/// flight on one worker: the second stream inherited the first stream's id, role flag,
/// open content block and tool bookkeeping, and its answer was emitted against them. Owning
/// this per stream and dropping it with the body removes the sharing entirely.
#[derive(Default)]
struct StreamState {
    state: mr_dialects::StreamState,
}

/// Translate one upstream chunk, carrying any partial trailing line into the next call.
///
/// Returns one result per output frame. A chunk that contains no complete line yields nothing, and
/// its bytes stay in `pending` — an event stream is line-oriented, so a chunk boundary in the middle
/// of a `data:` line is normal rather than exceptional.
fn translate_stream_chunk(
    ctx: &TranslateCtx<'_>,
    commandcode: &mut mr_dialects::commandcode::Translator,
    responses: &mut mr_dialects::responses::Translator,
    stream: &mut StreamState,
    pending: &mut Vec<u8>,
    chunk: &Bytes,
) -> Vec<Result<Bytes, hyper::Error>> {
    // The carry is kept as bytes, not as `str`. A multi-byte character split across two frames is
    // normal on a byte stream, and decoding each frame on its own would replace both halves with
    // U+FFFD; only complete lines are decoded, so the character arrives intact with the next frame.
    pending.extend_from_slice(chunk);

    // When both ends speak the same dialect the bytes are passed through untouched, so the
    // upstream's own framing — `event:` names, separators — is what the client expects. Once
    // anything is translated it is not: the translator emits complete frames of its own, in the
    // *client's* dialect, and an upstream frame marker forwarded alongside them describes an event
    // that does not exist. That is the difference between a chat client receiving chat chunks and
    // it receiving `event: response.created` with no data at all.
    let pass_through = ctx.upstream_dialect == ctx.client_dialect;

    let mut out = Vec::new();
    let end = memchr::memrchr(b'\n', pending).map_or(0, |index| index + 1);
    for line in pending[..end].split_inclusive(|&byte| byte == b'\n') {
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            // The blank line that ends an upstream event. Translated frames already end with their
            // own separator, so forwarding this one dispatches an extra, empty event between them,
            // and a client that parses each event's data reads an empty string. Only a pass-through
            // needs it, where it separates the upstream's own frames.
            if pass_through {
                out.push(Ok(Bytes::from_static(b"\n")));
            }
            continue;
        }
        let data = trimmed
            .strip_prefix("data: ")
            // The SSE grammar allows the space after the colon to be omitted (`data:{"..."}` is a
            // legal record), and several upstreams write it that way. Stripping only the spaced
            // form made those records look like non-data lines and they were dropped for every
            // translated dialect.
            .or_else(|| trimmed.strip_prefix("data:"))
            .or_else(|| {
                // The live Command Code endpoint emits newline-delimited JSON event objects rather
                // than standard SSE `data:` records. Treat each JSON line as one event; metadata
                // events are ignored by the dialect translator, while text/tool/finish events
                // become OpenAI SSE.
                (ctx.upstream_dialect == Dialect::CommandCodeGo && trimmed.starts_with('{'))
                    .then_some(trimmed)
            });
        match data {
            Some(data) => match if ctx.upstream_dialect == Dialect::CommandCodeGo {
                mr_dialects::commandcode::translate(commandcode, ctx, data)
            } else if ctx.upstream_dialect == Dialect::Codex && !ctx.is_passthrough() {
                responses.translate(ctx, data)
            } else {
                mr_dialects::translate_sse_data_for(ctx, data, Some(&mut stream.state))
            } {
                Ok(lines) => {
                    for line in lines {
                        if line.is_empty() {
                            continue;
                        }
                        out.push(Ok(translated_frame(&line)));
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not translate an event-stream frame");
                }
            },
            // Command Code metadata JSON is intentionally suppressed.
            None if ctx.upstream_dialect == Dialect::CommandCodeGo => {}
            // A comment is a keep-alive: no payload, ignored by every SSE parser.
            None if trimmed.starts_with(':') => out.push(Ok(Bytes::from(format!("{trimmed}\n")))),
            None if pass_through => out.push(Ok(Bytes::from(format!("{trimmed}\n")))),
            // `event:`, `id:` and `retry:` name a frame in the *upstream's* dialect. The translated
            // output's frames are named after the client's, so keeping these would either mislabel a
            // chunk or — with no `data:` to join — hand a strict client an event whose data is empty
            // and unparseable, which surfaces as malformed server-sent event JSON.
            None => {}
        }
    }
    pending.drain(..end);
    out
}

/// Write out whatever the end of the upstream body still owes the client.
///
/// Two things are still held when the upstream stops sending: the bytes of a line that never got its
/// newline, and the closing frame of a translated dialect. Both are part of the answer. A final
/// `data: [DONE]` very often arrives without a trailing newline, and a Codex stream whose terminal
/// event was cut off still has to be closed honestly — see
/// [`mr_dialects::responses::Translator::finish`].
fn flush_stream_chunk(
    ctx: &TranslateCtx<'_>,
    commandcode: &mut mr_dialects::commandcode::Translator,
    responses: &mut mr_dialects::responses::Translator,
    stream: &mut StreamState,
    pending: &mut Vec<u8>,
    upstream_failed: bool,
) -> Vec<Result<Bytes, hyper::Error>> {
    let mut out = Vec::new();
    if !pending.is_empty() {
        let mut tail = std::mem::take(pending);
        tail.push(b'\n');
        out.extend(translate_stream_chunk(
            ctx,
            commandcode,
            responses,
            stream,
            pending,
            &Bytes::from(tail),
        ));
    }
    if ctx.upstream_dialect == Dialect::Codex && !ctx.is_passthrough() {
        for line in responses.finish(ctx) {
            if !line.is_empty() {
                out.push(Ok(translated_frame(&line)));
            }
        }
    }
    if !upstream_failed {
        if let Some(state) = stream.state.anthropic.as_mut() {
            match mr_dialects::openai::sse_to_anthropic_for(ctx, "[DONE]", Some(state)) {
                Ok(lines) => out.extend(
                    lines
                        .iter()
                        .filter(|line| !line.is_empty())
                        .map(|line| Ok(translated_frame(line))),
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "could not close the translated Anthropic stream")
                }
            }
        }
        if let Some(state) = stream.state.openai.as_mut() {
            match mr_dialects::openai::sse_to_openai_for(
                ctx,
                r#"{"type":"message_stop"}"#,
                Some(state),
            ) {
                Ok(lines) => out.extend(
                    lines
                        .iter()
                        .filter(|line| !line.is_empty())
                        .map(|line| Ok(translated_frame(line))),
                ),
                Err(e) => {
                    tracing::warn!(error = %e, "could not close the translated OpenAI stream")
                }
            }
        }
    }
    // Gemini (and the Antigravity envelope around it) does not always state a reason for
    // finishing. A clean end of body is still the end of the answer, and a strict Chat client
    // rejects an unterminated stream even when every token arrived. A broken body is different:
    // it ends without a synthesized completion.
    if matches!(
        ctx.upstream_dialect,
        Dialect::Google | Dialect::Antigravity | Dialect::GoogleAiStudio
    ) && !ctx.is_passthrough()
        && !upstream_failed
    {
        match mr_dialects::google::finish_stream_for(ctx, Some(&mut stream.state.google)) {
            Ok(lines) => {
                for line in lines {
                    out.push(Ok(translated_frame(&line)));
                }
            }
            Err(e) => tracing::warn!(error = %e, "could not close the translated Gemini stream"),
        }
    }
    out
}

/// One translated frame, on the wire exactly once.
///
/// Two things go wrong if this is spliced naively. A frame the dialect layer rendered already ends
/// with its blank line, so appending another separator dispatches an extra empty event between
/// frames — an event whose `data` is the empty string, which a client that parses every event
/// cannot read. And a translator that hands back a bare payload still has to become an SSE frame:
/// without the `data:` field the line is not a field at all, so the client silently receives
/// nothing. Both are invisible in a test that only checks the payloads are present.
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

/// Headers that describe the connection between the relay and the provider, hoisted so the direct
/// and translated response paths drop exactly the same set.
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

/// Copy the upstream's headers onto the client's response, minus the hop-by-hop set.
///
/// Hop-by-hop headers describe the connection between the relay and the provider; forwarding them
/// would tell the client something false about its own connection. `content-length` is dropped
/// because every response body here is streamed from a source whose length is not known at this
/// point. The three call sites are the direct pass-through, the translated path, and the
/// content-normalization wrapper — the identical loop lived in each before this collected it.
fn copy_non_hop_headers(response: &mut Response, headers: &HeaderMap) {
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
}

/// Whether a step still has an account that has not been cooled down.
///
/// Used after a failed attempt to decide whether retrying the *same* step can reach a different
/// account. The failed account is cooled down before this runs, so its own entry excludes it.
fn step_has_a_live_account(
    app: &AppState,
    table: &RouteTable,
    step: &StepPlan,
    now_ms: u64,
) -> bool {
    step_can_serve(app, table, step, now_ms)
}

/// The wall clock, read fresh, for decisions that are made more than once per request.
///
/// `now_ms` is captured once when a request is admitted and carried on the context, which is
/// right for anything that describes the request itself. A cooldown is not one of those: it is a
/// comparison against a moving clock, and the request path can spend a hold budget waiting before
/// it asks the question again. Re-reading here keeps "can this step serve" an answer about now
/// rather than about the instant the client connected.
fn live_now_ms() -> u64 {
    mr_core::ids::now_millis().max(0) as u64
}

/// Whether a step can accept a request right now, by every test an attempt would apply.
///
/// This is the predicate the ordering, sticky-preference, sibling-probe and failover decisions all
/// read, and it deliberately matches what [`attempt_step`] accepts: the provider exists and
/// declares the step's needs-attempt qualities, some account passes the step's selection, allows
/// the model, is not cooled down, **and** is not full per the declared-quota ledger. The cooldown
/// map alone said "available" for steps whose every account was spent in the ledger, so the
/// ordering pinned them first and the request paid a failed attempt before falling through — the
/// disagreement between "available" here and "usable" in an attempt is what this closes.
fn step_can_serve(app: &AppState, table: &RouteTable, step: &StepPlan, now_ms: u64) -> bool {
    let health = app.health.view();
    let Some(provider) = table.snapshot.providers().get(step.provider_index as usize) else {
        return false;
    };
    select::step_has_usable_account_if(provider, &health, now_ms, step, |account| {
        crate::account_spend::exhaustion_for(&app.quota_store, account, Some(&step.model), now_ms)
            .is_none()
            && crate::account_spend::model_spent_until(
                &app.quota_store,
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

/// Normalize one stream chunk's complete lines, in order, preserving framing.
///
/// A chunk may end mid-line; the partial tail stays in `pending` until another chunk completes it. A `data: ` line whose payload carries array `content` is
/// re-emitted with the normalized payload; a payload of any other shape (including `[DONE]` and
/// frames with no choices) is re-emitted exactly as it arrived, newline included.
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
    // The tap reads the bytes the client is about to receive and changes none of them; it only
    // notices what the upstream said it spent.
    let mut response = Response::new(AxumBody::new(wrap_usage_taps(
        upstream.body,
        ticket.as_ref(),
        spend_ticket.as_ref(),
    )));
    *response.status_mut() = status;

    copy_non_hop_headers(&mut response, &upstream.headers);

    response
}

/// Clamp a generation request's output-token caps to the model's own ceiling.
///
/// `max_tokens`, `max_completion_tokens` and `max_output_tokens` are the three spellings clients
/// use. When a model entry declares `max_output_tokens` and a field exceeds it, the field is
/// lowered to the ceiling; unknown bodies and bodies without a matching model pass through
/// untouched. The result is re-encoded (compact), so the bytes are not guaranteed identical even
/// when nothing changed — callers treat it as a fresh body.
fn clamp_generation_caps(body: Bytes, ceiling: Option<u32>) -> Bytes {
    let Some(ceiling) = ceiling.filter(|ceiling| *ceiling > 0) else {
        return body;
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    let mut changed = false;
    // The OpenAI-shaped caps live at the top level.
    for field in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
        let Some(current) = value.get(field).and_then(serde_json::Value::as_u64) else {
            continue;
        };
        if current > u64::from(ceiling) {
            value[field] = serde_json::json!(ceiling);
            changed = true;
        }
    }
    // Gemini and Antigravity spell the same cap `maxOutputTokens`, nested under `generationConfig`
    // (and, for Antigravity, inside the Cloud Code envelope's `request`). Missing it is not a
    // cosmetic gap: the antigravity translator fills in a 262144 default for every model, and the
    // models that cap lower — Claude at 128000 on that same provider — then refuse the whole
    // request with "max_tokens: 262144 > 128000". A top-level-only clamp never saw those bodies, so
    // every antigravity Claude call failed until the client happened to send a small enough cap.
    //
    // The two paths are resolved one at a time rather than collected into an array: both are
    // mutable borrows of the same root value, and holding them together does not borrow-check.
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
    // A `Value` that was parsed from JSON always serializes back; the `unwrap_or_default` that
    // lived here would have answered a serialization failure with an empty 200 body, spending the
    // client's request to say nothing. The original bytes are the honest fallback.
    serde_json::to_vec(&value).map(Bytes::from).unwrap_or(body)
}

/// Walk a JSON object down a path of keys, returning the object at the end.
///
/// A recursion rather than a `for` loop that reassigns a `&mut` cursor: reborrowing a moved
/// mutable reference inside a loop body is rejected by the borrow checker (it keeps the first
/// borrow alive for the whole loop), and the usual workarounds — re-walking and indexing — cannot
/// express "assign into the node this path names" without a second borrow. One frame per key
/// sidesteps it entirely.
fn nested_object_mut<'a>(
    value: &'a mut serde_json::Value,
    path: &[&str],
) -> Option<&'a mut serde_json::Value> {
    match path.split_first() {
        None => Some(value),
        Some((head, rest)) => nested_object_mut(value.get_mut(*head)?, rest),
    }
}

/// A JSON response.
pub(crate) fn json_response(status: StatusCode, body: serde_json::Value) -> Response {
    let bytes = serde_json::to_vec(&body).unwrap_or_else(|_| b"{}".to_vec());
    let mut response = Response::new(AxumBody::from(bytes));
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
}

/// An error in the dialect the client asked in.
///
/// The two envelopes genuinely differ. A client debugging a `/v1/messages` failure must not be handed
/// OpenAI's fields — answering in the dialect you were asked in is the entire point of a shim.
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

/// A refused request, in the dialect the client asked in.
///
/// The status is 429 and the code is `rate_limit_error`, because that is what a client already
/// knows how to read: a budget that has been spent is a rate limit from the caller's point of
/// view, and a client that retries on a 429 with backoff will behave sensibly against it.
fn quota_error(denial: &crate::quota::Denial, dialect: Dialect) -> Response {
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        dialect,
        "rate_limit_error",
        &denial.message,
    );
    if let Some(ms) = denial.retry_after_ms {
        // `retry-after` is in seconds, and a fractional value is not allowed by the header's
        // grammar, so a sub-second wait is rounded up to one second rather than to zero — telling
        // a client to retry immediately is worse than telling it to wait a moment too long.
        let seconds = (ms as f64 / 1000.0).ceil().max(1.0) as u64;
        if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
            response.headers_mut().insert("retry-after", value);
        }
    }
    response
}

/// Bind a listener that several workers can share.
///
/// `SO_REUSEPORT` lets the kernel spread accepts across workers, which removes the single accept queue
/// as a serialisation point: each worker gets its own queue and connections are hashed across them, so
/// a burst does not queue behind one thread's `accept`.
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

/// Accept plain TCP connections, wrap each in TLS, and serve the application over it.
///
/// Graceful shutdown mirrors the plain listener: stop accepting when the signal arrives; in-flight
/// connections are left to finish and dropped when the process exits.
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
                    // `with_upgrades` is what lets the realtime WebSocket take the connection over
                    // after its `101`; without it the upgrade never completes on a TLS listener.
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

/// Resolve when the process is asked to stop.
///
/// Graceful shutdown earns its place here for a specific reason: a completion in flight is a request
/// the client is waiting on and, on a metered provider, one that has already been billed. Cutting it
/// off to save a second of shutdown time spends the operator's money.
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

// --- The batch lane's executor --------------------------------------------------------------

/// The relay's implementation of [`crate::batch::ItemExecutor`]: where a batch item goes, and how
/// it is dispatched.
///
/// The lane owns *when* an item runs and what it costs; this owns *where* it goes. The split is what
/// makes the lane's scheduler testable without an HTTP server, and it is also why the two halves are
/// allowed to be in different modules: the lane must never import the request path, or the seam that
/// lets it admit an item before dispatch (and therefore refuse to start work it cannot run) would
/// disappear.
///
/// `app` is installed after the state is built, because the state owns the lane and the lane owns
/// this executor: constructing one of them first and the other second is unavoidable, and a
/// [`OnceLock`] says so without an `Option` that every caller has to unwrap.
#[derive(Clone, Default)]
pub struct ServerBatchExecutor {
    app: Arc<OnceLock<AppState>>,
}

impl ServerBatchExecutor {
    /// Attach the shared state. Called once, after `build_state` has assembled it.
    pub fn install(&self, app: AppState) {
        // A second install is a startup bug, not a runtime condition: the only writer is
        // `build_state`, and the lane cannot be running before the state exists. Ignoring it keeps
        // the failure visible in the logs without taking the process down.
        if self.app.set(app).is_err() {
            tracing::error!("the batch executor was installed twice; the first state is kept");
        }
    }

    /// The shared state, or `None` before startup finished.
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
            // A combo, an alias chain, or a name that resolves to nothing: there is no single
            // endpoint to reserve against, so the item is dispatched like any other request and the
            // lane claims no cost for it. Guessing a provider here would bill the wrong card.
            Resolution::Direct { step, .. } => step,
            _ => return None,
        };
        let provider = table
            .snapshot
            .providers()
            .get(step.provider_index as usize)?;

        // The admission condition is copied from the request path on purpose. If this returned a
        // plan for a provider the request path would not admit — and the request path's own
        // reservation is skipped for the provider named here — then the item would run with no
        // reservation at all, which is exactly the over-subscription the pool exists to prevent.
        // The reverse mistake is cheaper but still a mistake: reserving where the request path does
        // not would write GPU-second ledger rows for an endpoint the operator did not enable
        // billing for.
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
        // The same store the request path bills against, so a batch's GPU-second rows and an
        // interactive request's rows land in one table and one `gpu_usage_totals` answers for both.
        self.app().map(|app| Arc::clone(&app.quota_store))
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

            // Cold starts are counted by observation, not by asking: the relay records a cold start
            // as a cooldown with `CooldownReason::ColdStart` on the model's cooldown scope, and the
            // only way to know one happened during *this* item is to see an entry appear (or change
            // to cold-start) between the two snapshots. Counting them as errors would be wrong;
            // counting them as nothing would hide the fixed fee the batch paid.
            // The health map is shared, so a clone of the handle is all the observation needs: the
            // dispatch may consume its own clone, and this one still sees what the dispatch recorded.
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
            // A batch item is never a stream, so the whole answer is buffered here. The bound is the
            // relay's own body limit: an upstream that answers a single item with more than that is
            // a failure of the upstream, not something to hold in memory.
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

/// Dispatch one batch item through the request path.
///
/// Deliberately **not** `router(app).oneshot(...)`: that would re-enter authentication, which has
/// already happened once for the batch's client at upload time, and it would re-read a body this
/// function already holds. What is reused is everything that matters — resolution, dialects, account
/// selection, cooldowns, fallbacks, the KV-token reservation and the GPU-second ledger.
///
/// The key check is skipped (`pre_authorized`) because the items are pre-authorized: the client that
/// uploaded the file proved its key then, and a key revoked between upload and execution should not
/// leave a half-run batch. The consequence — per-item client-key metering is not re-applied to the
/// individual items — is reported as a limitation of this lane rather than hidden.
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

/// Authenticate an OpenAI-shaped side surface. Keep the outcome when that surface dispatches
/// model calls, so it can enforce the same key scopes and quota as the interactive endpoint.
#[allow(clippy::result_large_err)] // the Err is the Response the caller returns untouched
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

/// Whether a refusal body actually says the model cannot accept this modality.
///
/// Learning a modality failure is permanent for the life of the process, so the evidence has to
/// be the upstream naming the modality itself. A 400 is not that evidence: a request that carries
/// an image is also a request that can be refused for its tool choice, its sampling parameters,
/// its context length or a dozen other fields. Treating any refusal of an image-bearing request
/// as "this model has no vision" turned a transient, unrelated 400 into a permanent, local
/// refusal of every later image -- the router inventing a limitation the upstream never declared,
/// which is exactly what `effective_modalities` says it must never do.
///
/// So this looks for the upstream *naming* the modality: "does not support image", "image input is
/// not supported", "unsupported content type: image_url". A body that never mentions an image, or
/// that mentions images only to count them, is not evidence and must not clear the modality.
fn refusal_is_modality_unsupported(body: &[u8]) -> bool {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    let message = serde_json::from_slice::<serde_json::Value>(body)
        .ok()
        .as_ref()
        .map(refusal_text)
        .unwrap_or_default()
        .to_ascii_lowercase();
    contains_modality_unsupported_phrase(&message) || contains_modality_unsupported_phrase(&lower)
}

fn contains_modality_unsupported_phrase(text: &str) -> bool {
    // Every phrase pairs a negative with the modality, so a body that merely contains the word
    // "image" -- a count limit, a size limit, an echo of the request -- cannot match.
    matches!(
        text,
        _ if text.contains("does not support image")
            || text.contains("does not accept image")
            || text.contains("image input is not supported")
            || text.contains("image_input is not supported")
            || text.contains("images are not supported")
            || text.contains("unsupported content type: image")
            || text.contains("unsupported modality: image")
            || text.contains("no image support")
            || text.contains("vision is not supported")
    )
}

#[cfg(test)]
mod rate_limit_hold_tests {
    use super::{
        exhausted_by_body, rate_limit_hold_ceiling_ms, select, HOLD_CEILING_WITH_SIBLING_MS,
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
            let refusal = exhausted_by_body(body.as_bytes()).unwrap();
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
        let refusal = exhausted_by_body(body).expect("the promo refusal is recognised");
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
            let rewritten = super::apply_reasoning_level(
                translated_base,
                step,
                true,
                None,
                level_override,
                RouteKind::ChatCompletions,
            )
            .unwrap();
            match expected_budget {
                Some(budget) => {
                    let body: serde_json::Value =
                        serde_json::from_slice(&rewritten.expect("expected reasoning fragment"))
                            .unwrap();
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
                    assert!(rewritten.is_none(), "{requested} should not inject thinking");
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
        // Simulate an older persisted config.toml carrying stale legacy headers.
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
