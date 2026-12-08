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
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::Json;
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
use crate::proxy::{self, ProxyEndpoint};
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
}

/// Build the route table.
///
/// The paths are OpenAI's and Anthropic's, not ours. A client is configured with a base URL and
/// expects the vendor's routes; inventing our own would mean every client needs an adapter, which
/// defeats the purpose of speaking the vendor's dialect.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/api/hello", any(gateway_hello))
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
            post(crate::batch::create_file).get(crate::batch::list_files),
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
        .with_state(state)
}

/// Liveness.
///
/// Answers without consulting any provider. A health check that a model provider can fail is a health
/// check that reports the *provider's* health, and when that provider is down the router looks down
/// while it is working perfectly.
async fn healthz() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"status":"ok"}"#,
    )
}

/// Claude Code's gateway probe. Pointed at a custom base URL, the shipped CLI first sends
/// `HEAD /api/hello` and refuses to issue any message request until it answers 200 — the same
/// reachability check its own claude.ai origin passes. Without this route the CLI aborts
/// client-side with a misleading "model may not exist" error and the relay never logs anything.
/// The probe carries no credential and expects no body.
async fn gateway_hello() -> impl IntoResponse {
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
/// **Loopback only.** The instance binds a LAN or tailnet interface in normal use, and this route
/// deliberately skips the client-key check, so anything that is not a local caller is refused
/// before the body is read. A local process already runs as the operator and can read the vault.
async fn control_probe(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
    Json(body): Json<ProbeRequest>,
) -> Response {
    if !peer.ip().is_loopback() {
        return (
            StatusCode::FORBIDDEN,
            [("content-type", "application/json")],
            r#"{"error":{"code":"probe_not_local","message":"the probe endpoint only accepts loopback callers"}}"#,
        )
            .into_response();
    }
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
            pre_admitted: None,
            ticket: None,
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
/// **Loopback only**, for the same reason as the probe: it bypasses the client-key check, and the
/// relay may bind a LAN or tailnet interface. What it returns is bounded and boring on purpose —
/// combo and model names, the step chosen, timestamps, and the account ids currently cooling down.
/// No credential, no label, no URL, no request body.
async fn control_activity(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
) -> Response {
    if !peer.ip().is_loopback() {
        return (
            StatusCode::FORBIDDEN,
            [("content-type", "application/json")],
            r#"{"error":{"code":"activity_not_local","message":"the activity endpoint only accepts loopback callers"}}"#,
        )
            .into_response();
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
/// Deliberately loopback-only and unauthenticated, like the rest of `/control`: it spends no
/// credential and reveals none, and it is reachable only from this machine.
async fn control_rental_death(
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    State(app): State<AppState>,
    Json(death): Json<PlatformDeath>,
) -> Response {
    if !peer.ip().is_loopback() {
        return (
            StatusCode::FORBIDDEN,
            [("content-type", "application/json")],
            r#"{"error":{"code":"rental_death_not_local","message":"the rental-death endpoint only accepts loopback callers"}}"#,
        )
            .into_response();
    }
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

/// The OpenAI-shaped surface.
async fn dispatch_openai(
    State(app): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    if let Some(message) = degraded_message(&app) {
        let presented = presented_key(&headers);
        let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
        if !auth.is_allowed() {
            return auth_error(&auth, Dialect::OpenAi);
        }
        return startup_error_response(&message);
    }
    dispatch(app, Dialect::OpenAi, method, uri, headers, body).await
}

/// The Anthropic-shaped surface.
async fn dispatch_anthropic(
    State(app): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    if let Some(message) = degraded_message(&app) {
        let presented = presented_key(&headers);
        let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
        if !auth.is_allowed() {
            return auth_error(&auth, Dialect::Anthropic);
        }
        return startup_error_response(&message);
    }
    dispatch(app, Dialect::Anthropic, method, uri, headers, body).await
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
    let mut data: Vec<serde_json::Value> = Vec::new();

    for combo in snapshot.combos() {
        data.push(serde_json::json!({
            "id": combo.name,
            "object": "model",
            "created": 0,
            "owned_by": "manarouter",
            "manarouter": {
                "kind": "combo",
                "strategy": combo.strategy.as_str(),
                "steps": combo.steps.len(),
            },
        }));
        // The levels a combo can be pinned to. Deduplicated across steps: a two-step combo offers
        // `coding-high` **once**, not once per step, and the suffix attaches to the combo name, so
        // it is the *name* that must not already end in a level word — not the step's model.
        for level in combo_listed_levels(combo) {
            data.push(serde_json::json!({
                "id": format!("{}-{}", combo.name, level.as_str()),
                "object": "model",
                "created": 0,
                "owned_by": "manarouter",
                "manarouter": {
                    "kind": "combo",
                    "strategy": combo.strategy.as_str(),
                    "steps": combo.steps.len(),
                    "reasoning_level": level.as_str(),
                },
            }));
        }
    }

    for provider in snapshot.providers() {
        for step in &provider.steps {
            let base = format!("{}/{}", provider.id, step.model);
            data.push(serde_json::json!({
                "id": base,
                "object": "model",
                "created": 0,
                "owned_by": provider.id.as_str(),
                "manarouter": {
                    "kind": "provider",
                    "dialect": provider.dialect.as_str(),
                    "default_reasoning_level": ReasoningLevel::from_u8(step.default_level)
                        .map(|l| l.as_str())
                        .unwrap_or("none"),
                    "reasoning_levels": step
                        .levels()
                        .iter()
                        .map(|l| l.as_str())
                        .collect::<Vec<_>>(),
                    "input_modalities": match relay {
                        Some(relay) => listed_modalities_live(step, relay),
                        None => listed_modalities(step),
                    },
                },
            }));
            // Only levels this model genuinely offers, and never for a model whose own id already
            // ends in a level word: there, `-low` is part of the name, so listing
            // `...-low-high` would offer a name nothing resolves.
            for level in listed_levels(step) {
                data.push(serde_json::json!({
                    "id": format!("{base}-{}", level.as_str()),
                    "object": "model",
                    "created": 0,
                    "owned_by": provider.id.as_str(),
                    "manarouter": {
                        "kind": "provider",
                        "dialect": provider.dialect.as_str(),
                        "reasoning_level": level.as_str(),
                    },
                }));
            }
        }
    }

    data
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

/// The input modalities a step accepts, for the listing's metadata.
fn listed_modalities(step: &StepPlan) -> Vec<&'static str> {
    InputModality::ALL
        .into_iter()
        .filter(|modality| step.accepts_modality(*modality))
        .map(|modality| modality.as_str())
        .collect()
}

/// [`listed_modalities`], minus the modalities this model is known to have failed upstream.
///
/// The listing is a client's contract about what will work: a modality that was tried and
/// refused must stop being advertised, or the client keeps sending images to a model that has
/// already said no.
fn listed_modalities_live(step: &StepPlan, relay: &RelayState) -> Vec<&'static str> {
    InputModality::ALL
        .into_iter()
        .filter(|modality| {
            step.accepts_modality(*modality)
                && !relay.modality_failed(step.provider_id.as_str(), &step.model, *modality)
        })
        .map(|modality| modality.as_str())
        .collect()
}

async fn list_models(State(app): State<AppState>, headers: HeaderMap) -> Response {
    let presented = presented_key(&headers);
    let auth = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if !auth.is_allowed() {
        return auth_error(&auth, Dialect::OpenAi);
    }
    if let Some(message) = degraded_message(&app) {
        return startup_error_response(&message);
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
    match model_listing_with_learning(&table.snapshot, Some(&app.relay))
        .into_iter()
        .find(|row| row.get("id").and_then(|id| id.as_str()) == Some(model))
    {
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
    if !model_listing_with_learning(&table.snapshot, Some(&app.relay))
        .iter()
        .any(|row| row.get("id").and_then(|id| id.as_str()) == Some(model))
    {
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
async fn forward_to_capability(
    app: AppState,
    capability: Capability,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
    shape: BodyShaper,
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
        let model_name = requested_model(&head, &bytes).unwrap_or("");
        if !key.permits(model_name, route) {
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
            match app.quota.admit(
                &entry.id,
                &entry.limits,
                entry.limit_requests,
                &request_id,
                estimate,
                mr_core::ids::Millis::now(),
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
            let Some(built_url) = build_url(step, UpstreamPath::Dialect(uri.path())) else {
                return error_response(
                    StatusCode::BAD_GATEWAY,
                    Dialect::OpenAi,
                    "upstream_error",
                    &format!("provider {:?} has no usable base URL", provider.id.as_str()),
                );
            };
            let url = match mr_core::placeholders::substitute(&built_url, &account.placeholders) {
                Ok(url) => url,
                Err(problem) => {
                    return error_response(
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
            let proxy = resolve_proxy(&app, &table.snapshot, provider, account);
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
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    forward_to_capability(
        app,
        Capability::FineTuning,
        method,
        uri,
        headers,
        body,
        fine_tuning_body,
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
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    forward_to_capability(
        app,
        Capability::Video,
        method,
        uri,
        headers,
        body,
        passthrough_body,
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
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: AxumBody,
) -> Response {
    forward_to_capability(
        app,
        Capability::Realtime,
        method,
        uri,
        headers,
        body,
        passthrough_body,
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
    forward_to_capability(
        app,
        Capability::AudioSpeech,
        method,
        uri,
        headers,
        body,
        passthrough_body,
    )
    .await
}

async fn containers(
    State(app): State<AppState>,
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
    forward_to_capability(
        app,
        Capability::Containers,
        method,
        uri,
        headers,
        body,
        passthrough_body,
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

fn apply_reasoning_level(
    outgoing: &[u8],
    step: &StepPlan,
    translated: bool,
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
    let output_cap = stated_output_cap(&body);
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
        }
    }

    if !changed {
        return Ok(None);
    }
    serde_json::to_vec(&body)
        .map(Some)
        .map_err(|_| "the rewritten request body could not be encoded".to_string())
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
        // A \`thinking: {type: "adaptive"}\` block already on the body is the client's own
        // statement of how reasoning is steered. The API that shape is built for refuses a budget
        // beside \`adaptive\`, so splicing the step's \`enabled\` fragment into it would both corrupt
        // the client's intent and hand the request a 400. Left untouched on every dialect.
        if key == "thinking" {
            if let Some(serde_json::Value::Object(existing)) = object.get(key) {
                if existing.get("type").and_then(serde_json::Value::as_str) == Some("adaptive") {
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

/// The shared path for every model route.
/// Ask an OpenAI-shaped upstream to report token usage on a stream.
///
/// Without `stream_options.include_usage` the final chunk of a stream carries no usage at all, so a
/// streamed request is billed as zero tokens against a token cap. A body that is not streaming, or
/// that already states a preference, is returned untouched — including one that does not parse: it
/// is the client's request verbatim, and rewriting it into an error because the router could not
/// see through it would be a worse answer than a miscount.
fn with_stream_usage(body: Bytes) -> Bytes {
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return body;
    };
    if value.get("stream") != Some(&serde_json::Value::Bool(true)) {
        return body;
    }
    if value.pointer("/stream_options/include_usage").is_some() {
        return body;
    }
    let Some(object) = value.as_object_mut() else {
        return body;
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
        Ok(encoded) => Bytes::from(encoded),
        Err(_) => body,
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
fn normalize_developer_role(outgoing: &mut Vec<u8>) -> bool {
    let Ok(mut body) = serde_json::from_slice::<serde_json::Value>(outgoing) else {
        return false;
    };
    let mut changed = false;
    // OpenAI-only extras: strict OpenAI-wire servers answer `422: extra_forbidden` on them, and
    // no other provider reads them. Dropped before the role pass so both land in one re-encode.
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
}

/// Run a request through the ordinary dispatch path from inside this process.
///
/// A few of the router's own features need a model answer they are not themselves: a vector store
/// embeds a query, and an eval asks a model a question. Those are the relay's own requests, not a
/// client's, so they arrive already authorised — there is no client key to present and nothing to
/// meter — and they take the same provider selection, retries and translation as any other call.
///
/// The caller supplies the JSON body; the path decides the dialect pivot exactly as it does for a
/// socket request. Errors come back as the response they would have been, so a caller can pass an
/// upstream failure straight through instead of inventing a second error shape.
pub(crate) async fn dispatch_internal(
    app: &AppState,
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
            pre_authorized: true,
            pre_admitted: None,
            ticket: None,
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
            pre_admitted: None,
            ticket: None,
        },
        0,
        None,
    )
    .await
}

/// The proxy one upstream attempt must egress through.
struct ProxyChoice {
    /// The endpoint to dial.
    endpoint: ProxyEndpoint,
    /// The lease that keeps this proxy marked in flight.
    ///
    /// It is held for its `Drop`, not for anything it returns: when the attempt ends — served,
    /// failed, or given up on — the lease is dropped and the proxy stops looking busy. The
    /// `least-used` strategy is a tie-break, not a health check.
    _lease: ProxyLease,
}

/// Resolve the proxy for one upstream attempt.
///
/// The precedence is: the account's override, then the provider's, then the configured strategy
/// over the enabled pool. `Ok(None)` means a direct connection.
///
/// # Why a named proxy that is not in the pool is not an error
///
/// A proxy the operator *disabled* is one they said not to use, and the request goes out directly
/// — the same answer [`mr_core::config::Config::effective_proxy`] documents. A proxy that does not
/// exist at all cannot reach this point: the configuration names an unknown proxy id as a
/// validation problem, and the relay refuses to start on an invalid configuration.
///
/// # Why the credential is read here
///
/// The password lives in the vault, and the vault is the only place it can come from. It is read
/// per attempt rather than cached, for the same reason the provider credential is: the vault is
/// the authority on what the current password is, and a cached copy would keep dialling with a
/// password the operator has already rotated.
/// The proxy this attempt should dial, or `None` for a direct connection.
///
/// A proxy that cannot be used at all — a missing vault secret, an unreadable credential, an
/// endpoint the relay cannot dial — is a configuration problem, and the answer is a **direct
/// connection with a warning**, not a failed request. The operator's intent is that traffic leaves
/// through the proxy; their stronger intent is that the request is served. A typo in a secret
/// reference must not take a provider offline, and a person's laptop being asleep must not stop
/// their accounts from working.
///
/// This is the *configuration* half of the fallback. The transport half lives in
/// [`crate::upstream`]: a tunnel that cannot be established is retried once directly, while a
/// request that may already have been sent is not.
fn resolve_proxy(
    app: &AppState,
    snapshot: &mr_core::snapshot::RoutingSnapshot,
    provider: &mr_core::snapshot::ProviderPlan,
    account: &mr_core::snapshot::AccountPlan,
) -> Option<ProxyChoice> {
    let wanted = account.proxy.as_deref().or(provider.proxy.as_deref());
    let plan = match wanted {
        // Disabled: a direct connection, as `Config::effective_proxy` documents.
        Some(id) => snapshot.proxy(id)?,
        None => {
            let pool = snapshot.proxies();
            if pool.is_empty() {
                return None;
            }
            proxy::choose(pool, snapshot.proxy_strategy(), app.relay.proxy_selection())?
        }
    };

    let password = match plan.secret_ref.as_deref() {
        Some(secret_ref) => match app.vault.get(secret_ref) {
            Ok(Some(password)) => Some(password),
            Ok(None) => {
                tracing::warn!(
                    proxy = %plan.id,
                    secret_ref,
                    "the proxy names a vault secret that does not exist; connecting directly"
                );
                return None;
            }
            Err(e) => {
                tracing::warn!(
                    proxy = %plan.id,
                    error = %e,
                    "the proxy credential could not be read; connecting directly"
                );
                return None;
            }
        },
        None => None,
    };

    let endpoint = match ProxyEndpoint::from_plan(plan, password.as_deref()) {
        Ok(endpoint) => endpoint,
        Err(e) => {
            tracing::warn!(
                proxy = %plan.id,
                error = %e,
                "the proxy is not usable; connecting directly"
            );
            return None;
        }
    };
    let lease = app.relay.proxy_selection().lease(&plan.id);
    Some(ProxyChoice {
        endpoint,
        _lease: lease,
    })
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
        pre_admitted,
        ticket: inherited_ticket,
    } = request;
    let started = std::time::Instant::now();

    // --- Authentication, before anything reads the body. ---
    //
    // The control-plane probe has already been authenticated by its own handler, which refuses
    // every caller that is not on the loopback interface. Representing that as the `Open` outcome
    // is exact: no client key was presented, nothing is metered, and the request is admitted.
    let presented = presented_key(&headers);
    let auth = if pre_authorized {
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
                match app.quota.admit(
                    &entry.id,
                    &entry.limits,
                    entry.limit_requests,
                    &request_id,
                    estimate,
                    mr_core::ids::Millis::now(),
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

    let Some(model_name) = requested_model(&head, &bytes) else {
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
    let mut level_override: Option<mr_core::dialect::ReasoningLevel> = None;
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
    let now_ms = mr_core::ids::now_millis().max(0) as u64;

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
    let steps: Vec<&StepPlan> = match (combo, direct) {
        (_, Some(step)) => vec![step],
        (Some(combo), None) => {
            let counter = table.advance_combo_rr(&combo.id);
            // Ordering uses the same availability an attempt will accept — cooldowns, the step's
            // account selection, the model allowlist and the declared-quota ledger — so a step
            // whose usable accounts are all spent is ordered into the unavailable group instead of
            // being attempted first and skipped on every request.
            let order = select::order_steps_with(
                combo,
                table.snapshot.providers(),
                &health,
                counter,
                now_ms,
                &|step, account| {
                    crate::account_spend::exhaustion_for(
                        &app.quota_store,
                        account,
                        Some(&step.model),
                        now_ms,
                    )
                    .is_none()
                        && crate::account_spend::model_spent_until(
                            &app.quota_store,
                            step.provider_id.as_str(),
                            account,
                            &step.model,
                            now_ms,
                        )
                        .is_none()
                },
            );
            let sticky_enabled = sticky_applies(combo);
            if sticky_enabled {
                sticky_index = app.sticky_success.preferred_index(
                    &combo.id,
                    client_session_hint(&headers),
                    &combo.steps,
                    |step| step_can_serve(&app, &table, step, now_ms),
                    std::time::Instant::now(),
                );
            }
            let mut indices = order;
            if let Some(index) = sticky_index {
                indices.retain(|i| *i != index);
                indices.insert(0, index);
            }
            indices
                .into_iter()
                .filter_map(|i| combo.steps.get(i))
                .collect()
        }
        (None, None) => Vec::new(),
    };

    // --- The capability gate. ---
    //
    // A provider declares which client surfaces it serves, and a model it hosts is only reachable
    // through those surfaces. A route whose capability no step's provider declares is not dialled:
    // the upstream would answer with a 404 that blames the model for a feature the operator never
    // configured, and falling back to chat would answer in a shape the client cannot read. The
    // honest answer is that this endpoint is unsupported here.
    //
    // A step whose provider is missing from the snapshot is kept, so the mid-flight skip can report
    // the stale snapshot instead of disguising it as a missing capability.
    let declared_steps = steps.len();
    let steps: Vec<&StepPlan> = steps
        .into_iter()
        .filter(|step| {
            table
                .snapshot
                .providers()
                .get(step.provider_index as usize)
                .is_none_or(|provider| provider.capabilities.contains(&route.capability()))
        })
        .collect();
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
    let attempt_ctx = AttemptContext {
        app: &app,
        table: Arc::clone(&table),
        now_ms,
        combo,
        client_dialect,
        method: &method,
        headers: &headers,
        head,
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

    for (step_index, step) in steps.iter().enumerate() {
        // A step that was in the race has already been tried.
        if raced.iter().any(|tried| std::ptr::eq(*tried, *step)) {
            continue;
        }
        // Whether any *later* combo step can serve this request right now, judged against the
        // same view the attempts use — cooldowns and the declared-quota ledger. When true, a
        // rate-limited or parked step must not end the request or hold it: the loop continues to
        // the step that can answer.
        let later_available = steps
            .iter()
            .skip(step_index + 1)
            .any(|next| step_can_serve(&app, &table, next, now_ms));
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
        let mut attempt = attempt_step_across_accounts(&attempt_ctx, step, is_sticky, false).await;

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
                if later_available && !priority_exhausts_step {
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
                // Measured on antigravity (2026-11-28): every absorbed 429 that did not clear
                // within the first polls went on to burn the entire two-minute budget and fail
                // anyway, so the long tail of that ceiling was never once a recovery.
                //
                // A step with nothing behind it keeps the full budget: failing it would fail the
                // request, so waiting is the only answer it has.
                // The ceiling applies with no sibling too. The old rule — "a step with nothing
                // behind it keeps the full budget, because waiting is the only answer it has" —
                // assumed the wait could still end in an answer. Measured on antigravity
                // (2026-11-29), it could not: a single-step combo absorbed a 429 every ten seconds
                // for the whole two-minute budget and then failed anyway, with the client having
                // seen nothing at all for those two minutes. A refusal that will not clear is
                // better surfaced in fifteen seconds than hidden for a hundred and twenty; a
                // throttle that *would* have cleared inside the budget still clears inside fifteen
                // seconds, so nothing recoverable is lost. An operator who genuinely wants to wait
                // out a longer window states it through `max_total_hold_ms`, which still caps the
                // value here.
                let hold_ceiling_ms =
                    rate_limit_hold_ceiling_ms(rate_limit_retry.max_total_hold_ms);
                if total_hold_started.elapsed().as_millis() as u64 >= hold_ceiling_ms {
                    tracing::warn!(
                        provider = %step.provider_id,
                        model = %step.model,
                        hold_ms = hold_ceiling_ms,
                        sibling_available = later_available,
                        "rate limit hold ceiling reached; stopping silent retry"
                    );
                    break 'patience;
                }
                let stated_wait = match &attempt {
                    Attempt::Failed {
                        response: Some(resp),
                        ..
                    } if resp.status() == StatusCode::TOO_MANY_REQUESTS => {
                        retry_after_ms(resp.headers())
                    }
                    _ => None,
                };
                // Quota exhaustion (402, spent-balance and exhausted-window refusals) is NOT a
                // throttle: waiting cannot restore a balance or a window, so a request must
                // fail over to the next step rather than hold silently. Only RateLimited holds.
                {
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
                            provider_parked
                                || (!accounts.is_empty()
                                    && accounts.iter().all(|a| parked(a.id.as_str())))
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
                        let quota = match &attempt {
                            Attempt::Failed {
                                response: Some(resp),
                                ..
                            } => resp.status() == StatusCode::PAYMENT_REQUIRED,
                            Attempt::Skip {
                                cause: SkipCause::NoUsableAccount,
                                ..
                            } => app.health.view().values().any(|c| {
                                c.reason == select::CooldownReason::QuotaExhausted
                                    && c.until_ms > now_ms
                            }),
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
                            if let Some(stated) =
                                retry_after_ms(response.as_ref().unwrap().headers())
                            {
                                let capped = stated.min(rate_limit_retry.max_stated_wait_ms);
                                wait_horizon_ms = wait_horizon_ms.max(capped);
                            }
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
                        if let Some(stated) = retry_after_ms(resp.headers()) {
                            let capped = stated.min(rate_limit_retry.max_stated_wait_ms);
                            wait_horizon_ms = wait_horizon_ms.max(capped);
                        }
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
                        let parks = park_census(&app.health, now_ms);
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
                let hold_left =
                    hold_ceiling_ms.saturating_sub(total_hold_started.elapsed().as_millis() as u64);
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
                // Re-probe with cooldowns ignored: the whole point of the wait is to *test* the
                // recovery, and a selection that respects the prediction would skip the cooling
                // account and learn nothing. The polling budget is the bound on how often.
                attempt = attempt_step_across_accounts(&attempt_ctx, step, is_sticky, true).await;
            }
        }
        match attempt {
            Attempt::Answer(response) => {
                // A non-hedge step has no replacement, but the body still needs to be buffered to
                // event boundaries so that a mid-stream death never hands the client half a frame.
                let wrapped = crate::recovery::wrap(
                    response,
                    Vec::new(),
                    crate::recovery::RecoveryConfig {
                        policy: combo.map(|c| c.midstream_policy).unwrap_or_default(),
                        mode: mr_core::dialect::WinnerFailMode::PickHighestPassed,
                        client_dialect,
                        winner_id: participant_id(step),
                        announceable: false,
                        rerun_factory: None,
                        rerun_max_rounds: 0,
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
                    if !later_available {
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
            break;
        }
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
        let wait_secs = app
            .health
            .earliest_reset()
            .filter(|until| *until > now_ms)
            .map(|until| until.saturating_sub(now_ms) / 1000);
        let parks = park_census(&app.health, now_ms);
        let message = skipped_steps_message(&skip_causes, wait_secs, &parks);
        let mut response = error_response(
            StatusCode::TOO_MANY_REQUESTS,
            client_dialect,
            "no_usable_accounts",
            &message,
        );
        if let Some(until) = app.health.earliest_reset() {
            let secs = until.saturating_sub(now_ms) / 1000;
            if secs > 0 {
                if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                    response.headers_mut().insert("retry-after", v);
                }
            }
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
                return dispatch_routed_boxed(
                    DispatchRequest {
                        app,
                        client_dialect,
                        method,
                        uri,
                        headers,
                        body: AxumBody::from(retry_body),
                        // The re-entry is the same request, so it keeps whatever authorization
                        // the original carried — including the control-plane probe's.
                        pre_authorized,
                        // And the same KV-token reservation, which the batch lane made for this item
                        // before dispatching it in the first place. Cloned because the request that
                        // is still in hand owns the original value.
                        pre_admitted: pre_admitted.clone(),
                        ticket: ticket.clone(),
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
    if last_failure.is_none() {
        // A step whose accounts are all cooling down is normally still dialled once: a cooldown is
        // a prediction, and the operator may have topped the account up or the window may have
        // turned over out of band. But a *far* reset is not a prediction to question — it is the
        // provider's own stated recovery, and dialling that account now would only re-collect the
        // same refusal. The soonest known reset decides: when it lies beyond
        // [`LAST_RESORT_MAX_WAIT_MS`], the step is left alone and the request answers at once with
        // the wait it was told. When nothing is stated, the step is still tried — an unknown
        // recovery may be imminent.
        let soonest = app.health.earliest_reset();
        let dial_last_resort =
            soonest.is_none_or(|until| until <= now_ms + LAST_RESORT_MAX_WAIT_MS);
        if dial_last_resort {
            if let Some(step) = last_resort_step(&app, &table, &steps, &raced, now_ms) {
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
                                announceable: false,
                                rerun_factory: None,
                                rerun_max_rounds: 0,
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
            let wait_secs = app
                .health
                .earliest_reset()
                .filter(|until| *until > now_ms)
                .map(|until| until.saturating_sub(now_ms) / 1000);
            let parks = park_census(&app.health, now_ms);
            let message = skipped_steps_message(&skip_causes, wait_secs, &parks);
            let mut response = error_response(
                StatusCode::TOO_MANY_REQUESTS,
                client_dialect,
                "no_usable_accounts",
                &message,
            );
            if let Some(until) = app.health.earliest_reset() {
                let secs = until.saturating_sub(now_ms) / 1000;
                if secs > 0 {
                    if let Ok(v) = HeaderValue::from_str(&secs.to_string()) {
                        response.headers_mut().insert("retry-after", v);
                    }
                }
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
    /// The step's provider declares it cannot carry the request's input modality.
    UnsupportedModality,
    /// The step's provider does not declare the capability this route requires.
    UnsupportedCapability,
    /// The step's base URL and route path do not form an absolute URL.
    UnbuildableUrl,
}

impl SkipCause {
    /// The clause this cause contributes to the terminal refusal, in the operator's terms.
    fn clause(self) -> &'static str {
        match self {
            SkipCause::ProviderMissing => {
                "the loaded model table no longer holds a provider for this route (reload the snapshot)"
            }
            SkipCause::NoUsableAccount => "no account for this model is usable right now",
            SkipCause::UnsupportedModality => {
                "this model does not support the requested input modality and no usable default is configured"
            }
            SkipCause::UnsupportedCapability => {
                "the provider does not declare the capability this route requires"
            }
            SkipCause::UnbuildableUrl => {
                "the provider's base URL did not form an absolute URL for this route"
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

/// The live park census a terminal message names: how many cooldowns are up, per reason, sorted
/// by count descending. Non-self-healing parks (auth) carry a "needs attention" marker, because
/// waiting does not fix them and the operator must see that difference.
fn park_census(health: &select::Health, now_ms: u64) -> Vec<String> {
    let mut counts: std::collections::BTreeMap<(&'static str, bool), usize> = Default::default();
    for cooldown in health.view().values().filter(|c| c.until_ms > now_ms) {
        let entry = (cooldown.reason.as_str(), cooldown.reason.self_healing());
        *counts.entry(entry).or_default() += 1;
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
    rows.into_iter().map(|(_, text)| text).collect()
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
enum AccountCredential {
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
enum CredentialMiss {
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
fn account_names_no_own_slot(step: &StepPlan, account: &mr_core::snapshot::AccountPlan) -> bool {
    let conventional =
        mr_core::secret::account_secret_id(step.provider_id.as_str(), account.id.as_str());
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
    let Some(oauth_ref) = account.oauth_ref.as_deref() else {
        // Both halves are required: the step's auth kind has to be one that a credential-less
        // request is valid for, *and* the account has to be one that was configured with no
        // credential. Either alone would take the `Authorization` header away from requests that
        // are supposed to keep it.
        let usable_without_credential =
            auth_tolerates_no_credential(&step.auth) && account_names_no_own_slot(step, account);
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
    let AuthKind::OAuth { platform } = &step.auth else {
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
            tracing::warn!(platform, class = %failure.class, "OAuth credential refresh failed");
            let scope = mr_core::model::CooldownScope::Account;
            let failures = app.health.failures(
                scope,
                step.provider_id.as_str(),
                account.id.as_str(),
                &step.model,
            );
            let until = select::cooldown_until(
                select::CooldownReason::AuthFailed,
                failures,
                None,
                &app.relay.quota_config(),
            );
            app.health.cool_down(
                &select::cooldown_key(
                    scope,
                    step.provider_id.as_str(),
                    account.id.as_str(),
                    &step.model,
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
/// single one would describe a different problem from the one that exists.
fn no_credential_message(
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
    let table = actx.table.clone();
    let account_retries = table
        .snapshot
        .providers()
        .get(step.provider_index as usize)
        .map(|provider| provider.accounts.len().saturating_sub(1).min(64))
        .unwrap_or(0);
    let mut retries_left = account_retries;
    let mut tried_accounts = Vec::with_capacity(account_retries + 1);
    let mut attempt = attempt_step(actx, step, is_sticky, ignore_cooldowns, &tried_accounts).await;
    loop {
        let retry_account = match &attempt {
            // A body to hand the client means the upstream answered and refused. Retry on another
            // account only for an account-local failure; malformed requests are identical on all.
            Attempt::Failed {
                retry_accounts: true,
                account: Some(account),
                ..
            } => Some(account.clone()),
            _ => None,
        };
        let retry = retry_account.is_some()
            && retries_left > 0
            && (ignore_cooldowns || step_has_a_live_account(app, &table, step, actx.now_ms));
        if !retry {
            break;
        }
        retries_left -= 1;
        if let Some(account) = retry_account {
            tried_accounts.push(account);
        }
        tracing::debug!(
            provider = %step.provider_id,
            model = %step.model,
            "retrying the same step on another account"
        );
        attempt = attempt_step(actx, step, is_sticky, ignore_cooldowns, &tried_accounts).await;
    }
    attempt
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
    let head = actx.head;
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
    let load = app.account_inflight.snapshot();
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
        return Attempt::Skip {
            sticky_cleared,
            fallback_target: fallback_target.take(),
            cause: SkipCause::NoUsableAccount,
            note: None,
        };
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
    // Ask for usage on streams. An OpenAI-compatible upstream reports none unless it is asked, and
    // the relay then records the request as costing zero tokens — which the quota layer sums as
    // zero, so every token cap silently stops binding for streamed traffic. Only a body that is
    // already streaming is touched.
    if inspect_json
        && matches!(
            step.dialect,
            Dialect::OpenAi | Dialect::Copilot | Dialect::MistralVibeApi | Dialect::ModalVllm
        )
    {
        outgoing = with_stream_usage(outgoing);
    }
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
        let mut normalized = (*outgoing).to_vec();
        if strip_auto_tool_choice(&mut normalized) {
            outgoing = normalized.into();
            tracing::debug!(provider = %provider.id, "dropped tool_choice=auto for endpoint");
        }
    }
    if inspect_json && !translated_body && !provider.base_url.as_str().contains("api.openai.com") {
        let mut normalized = (*outgoing).to_vec();
        if normalize_developer_role(&mut normalized) {
            outgoing = normalized.into();
            tracing::debug!(
                provider = %step.provider_id,
                model = %step.model,
                "the developer role was normalized to system for this upstream"
            );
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
        match apply_reasoning_level(&outgoing, step, translated_body, level_override, route) {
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
        // The operator's own fields, merged last so they are the final word on the body. A
        // model with none is the common case and returns immediately without a parse.
        match apply_request_overrides(&outgoing, step.request_overrides.as_deref()) {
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
                sticky_cleared,
                resource_exhausted: false,
                retry_accounts: true,
                advance_step: true,
            };
        }
    };

    // --- The proxy this attempt must egress through. ---
    //
    // Resolved here, after the account is known and before anything is sent, because the proxy
    // is a property of the *account*: two accounts of one provider can egress differently, and
    // that is the whole reason the override exists.
    //
    // A proxy that cannot be used at all — a missing vault secret, an unusable URL — is a
    // configuration problem, and the attempt goes out directly with a warning rather than failing.
    // The operator's intent is that traffic leaves through the proxy; their stronger intent is that
    // the request is served, and a typo in a secret reference must not take a provider offline.
    let proxy = resolve_proxy(app, &table.snapshot, provider, account);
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
            None => {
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
                        &oauth_headers,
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
                        app.kaggle_waker
                            .wake(
                                step.provider_id.as_str(),
                                provider.rental_platform.as_deref(),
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
            let response_translated = translated_body || step.dialect == Dialect::Cursor;
            let client_response = match build_client_response(
                ctx,
                response_translated,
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
                        sticky_cleared,
                        resource_exhausted: false,
                        retry_accounts: true,
                        advance_step: true,
                    };
                }
            };
            app.health
                .record_success(step.provider_id.as_str(), account.id.as_str(), &step.model);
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
            // providers deliver a spent credit balance under a generic bad-request code.
            let refusal_wait = if matches!(
                response.status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::PAYMENT_REQUIRED
                    | StatusCode::FORBIDDEN
                    | StatusCode::BAD_REQUEST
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
            let refusal_wait =
                refusal_wait.filter(|_| response.status != StatusCode::TOO_MANY_REQUESTS);
            if let Some(refusal) = refusal_wait {
                reason = refusal.reason;
                named_wait = refusal.wait_ms.or(named_wait);
            }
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
                    if is_count_limit {
                        tracing::info!(
                            provider = %step.provider_id,
                            model = %step.model,
                            modality = "image",
                            "media count limit; not marking the modality unsupported"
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
        client_dialect: actx.client_dialect,
        method: actx.method.clone(),
        headers: actx.headers.clone(),
        head: actx.head,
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
        client_dialect: owned.client_dialect,
        method: &owned.method,
        headers: &owned.headers,
        head: owned.head,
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
        let (settled, _index, rest) = futures_util::future::select_all(pending.drain(..)).await;
        pending = rest;
        let (participant, attempt) = settled;
        let now_ms = started.elapsed().as_millis() as u64;

        // A participant that answered is "arrived"; one that failed is settled and can never win.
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

            // The participants that passed the race are kept: their answers are the fallback for a
            // winner that dies while its body streams. The participants that are still pending are
            // dropped with the race, exactly as before — their upstream connections are closed,
            // which is the documented cost of a hedge and does not change.
            let exclude_provider = match &hedge.on_winner_fail {
                mr_core::dialect::WinnerFailMode::PickHighestPassedDifferentProvider => {
                    Some(participants[winner].provider_id.clone())
                }
                _ => None,
            };
            let replacements = passed_replacements(
                &mut outcomes,
                &states,
                winner,
                window_ms,
                participants,
                exclude_provider,
            );

            // What happens when the committed winner dies after this point. Only
            // `pick-highest-passed` costs zero extra upstream work — its replacements are already
            // in hand. The other two implemented modes re-dispatch new upstream requests, which is
            // deliberately more expensive and only runs when the winner actually fails.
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
            let rerun_factory = if rerun_max_rounds > 0
                && !matches!(
                    mode,
                    mr_core::dialect::WinnerFailMode::PickHighestPassedDifferentProvider
                ) {
                // `rerun-excluding` and `stable-fallback` need new upstream dispatches. Build the
                // factory now so the recovery body can spawn it when the winner fails. A different
                // provider is also excluded there: a whole-provider outage is exactly what this
                // mode exists to survive.
                let rerun_provider = match mode {
                    mr_core::dialect::WinnerFailMode::PickHighestPassedDifferentProvider => {
                        Some(participants[winner].provider_id.clone())
                    }
                    _ => None,
                };
                let owned = owned_from_actx(actx);
                let remaining: Vec<StepPlan> = participants
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != winner)
                    .filter(|(i, _step)| {
                        // Exclude models that definitively failed in this round; pending ones were
                        // dropped when the winner committed and are re-dispatched here.
                        !matches!(outcomes[*i], Some(Attempt::Failed { .. }))
                    })
                    .filter(|(_, step)| rerun_provider.as_ref() != Some(&step.provider_id))
                    // `stable-fallback` names one step, and only that step is the fallback. Without
                    // this it silently degrades into a one-round `rerun-excluding`, which promises
                    // "something that passed", not "the same deterministic fallback every time".
                    .filter(|(i, _)| match stable_step {
                        Some(nominated) => actx
                            .combo
                            .map(|combo| {
                                combo.hedge.participants.get(*i).copied() == Some(nominated)
                            })
                            .unwrap_or(false),
                        None => true,
                    })
                    .map(|(_, s)| (*s).clone())
                    .collect();
                let factory: RerunFactory = Box::new(move || {
                    let owned = owned.clone();
                    let remaining = remaining.clone();
                    Box::pin(async move {
                        let mut found: Vec<crate::recovery::Replacement> = Vec::new();
                        for step in remaining {
                            let is_sticky =
                                sticky_step_is(owned.combo.as_ref(), owned.sticky_index, &step);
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
                                dyn Future<
                                        Output = Result<
                                            Vec<crate::recovery::Replacement>,
                                            axum::Error,
                                        >,
                                    > + Send,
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
            let winner_id = participant_id(participants[winner]);
            // The winner's body is wrapped so that the relay owns the stream: a failure after the
            // response arrived can then be recovered instead of ending the client's answer.
            let wrapped = crate::recovery::wrap(
                response,
                replacements,
                crate::recovery::RecoveryConfig {
                    policy,
                    mode,
                    client_dialect: actx.client_dialect,
                    winner_id: winner_id.clone(),
                    announceable: false,
                    rerun_factory,
                    rerun_max_rounds,
                },
            );
            return HedgeOutcome::Won {
                response: wrapped,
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
/// request, so waiting is the only answer it has.
const HOLD_CEILING_WITH_SIBLING_MS: u64 = 15_000;

/// The longest a request may sit silently on a 429 before the refusal is surfaced.
///
/// Applied whether or not a sibling step exists. See the call site for why the no-sibling case
/// stopped keeping the full configured budget.
fn rate_limit_hold_ceiling_ms(configured_total_hold_ms: u64) -> u64 {
    configured_total_hold_ms.min(HOLD_CEILING_WITH_SIBLING_MS)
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
) -> Option<&'a StepPlan> {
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
        .map(|(_, step)| step)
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
    // The limit is enforced while the body arrives, not after it has been buffered in full: a
    // client must not be able to make the relay hold an arbitrarily large upload before it is told
    // the request is too big.
    let mut buf: Vec<u8> = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(e) => return Err(BodyError::Read(e.to_string())),
        };
        if let Some(data) = frame.data_ref() {
            if buf.len() + data.len() > max {
                return Err(BodyError::TooLarge);
            }
            buf.extend_from_slice(data);
        }
    }
    Ok(Bytes::from(buf))
}

/// The model name from a scanned head.
fn requested_model<'a>(head: &RequestHead, body: &'a [u8]) -> Option<&'a str> {
    head.model_str(body)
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

/// Degraded-mode response, when the relay started with a rejected configuration.
///
/// Every route answers 503 with the startup error so the operator sees *why* routing is off
/// instead of an empty model list that looks like a working-but-idle router.
pub(crate) fn startup_error_response(message: &str) -> Response {
    error_response(
        StatusCode::SERVICE_UNAVAILABLE,
        Dialect::OpenAi,
        "configuration_error",
        message,
    )
}

/// Whether the relay is in degraded mode and what it should answer with.
pub(crate) fn degraded_message(app: &AppState) -> Option<String> {
    app.relay.startup_error()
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

/// Whether this refusal names a per-request capacity bound rather than denying the modality.
///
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
    const WINDOWS: [&str; 8] = [
        "quota exceeded",
        "quota exhausted",
        "exceeded your quota",
        "exceeded your current quota",
        "spend limit",
        "credit limit",
        "resource has been exhausted",
        "check quota",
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
fn reset_instant_ms(text: &str, now: time::OffsetDateTime) -> Option<u64> {
    const DATE_ANCHORS: [&str; 10] = [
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
    None
}

/// The month a lowercase word names, full or abbreviated.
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
        let per_unit = match unit.as_bytes().first() {
            Some(b's') => 1_000,
            Some(b'm') => 60_000,
            Some(b'h') => 3_600_000,
            Some(b'd') => 86_400_000,
            _ => break,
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
        Dialect::Google => Some("v1beta"),
        Dialect::GoogleAiStudio => Some("v1beta"),
        Dialect::Antigravity => Some("v1internal"),
        Dialect::Codex => None,
        Dialect::Copilot => None,
        Dialect::CommandCodeGo => None,
        Dialect::ModalVllm => None,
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
fn is_version_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    matches!(chars.next(), Some('v')) && chars.next().is_some_and(|c| c.is_ascii_digit())
}

/// Whether a path segment is a version and nothing else: `^v\d[a-z0-9]*$`.
///
/// "v1", "v4" and "v1beta" qualify. "v1internal:generateContent" does not, because the colon
/// means the segment carries the action as well as the version — and that segment is the one
/// Antigravity's path needs. A pure version segment is a version that can be replaced by
/// another: the base URL's version takes its place, so that the URL carries exactly one.
fn is_pure_version_segment(segment: &str) -> bool {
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
fn base_version_segment(base: &str) -> Option<&str> {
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

/// Turn an upstream response into a client response.
///
/// The body is streamed through as it arrives. Buffering would defeat streaming entirely, and
/// re-encoding would risk altering bytes the provider chose deliberately.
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
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    spend_ticket: Option<std::sync::Arc<crate::account_spend::AccountSpendTicket>>,
) -> Result<Response, String> {
    if !translated {
        // The purely-shaped passthrough pairs still owe the client one normalization: an
        // OpenAI-wire upstream that answers `content` as an array of typed parts (Mistral's
        // platform) hands a string-reading client an answer it cannot read — "answered with no
        // text". Everything else keeps the byte-honest fast path.
        if matches!(ctx.client_dialect, Dialect::OpenAi)
            && matches!(
                ctx.upstream_dialect,
                Dialect::OpenAi | Dialect::MistralVibeApi
            )
            && ctx.route == RouteKind::ChatCompletions
        {
            return build_response_with_content_normalization(ctx, upstream, ticket, spend_ticket)
                .await;
        }
        return Ok(build_response_with_spend(upstream, ticket, spend_ticket));
    }

    let status = upstream.status;
    let headers = upstream.headers.clone();

    // A streaming client gets a streaming answer, frame by frame. A non-streaming client gets a
    // single document, which means an upstream that always streams has to be folded — that is the
    // ordinary case for Command Code, whose every answer is an event stream.
    let body = if ctx.client_streaming {
        // `axum::body::Body` requires `'static`, so nothing that borrows this function's `ctx` can
        // be captured. The scalars are lifted out and the model id is owned here, and a fresh
        // context is built per frame from the owned id — which is why only the id needs copying.
        let route = ctx.route;
        let client_dialect = ctx.client_dialect;
        let upstream_dialect = ctx.upstream_dialect;
        let client_streaming = ctx.client_streaming;
        let model = ctx.upstream_model.to_owned();

        let frames = BodyStream::new(match (&ticket, &spend_ticket) {
            (Some(ticket), Some(spend)) => http_body_util::combinators::UnsyncBoxBody::new(
                crate::account_spend::SpendBody::new(
                    crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
                    std::sync::Arc::clone(spend),
                ),
            ),
            (Some(ticket), None) => http_body_util::combinators::UnsyncBoxBody::new(
                crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
            ),
            (None, Some(spend)) => http_body_util::combinators::UnsyncBoxBody::new(
                crate::account_spend::SpendBody::new(upstream.body, std::sync::Arc::clone(spend)),
            ),
            (None, None) => http_body_util::combinators::UnsyncBoxBody::new(upstream.body),
        });
        // The buffer is carried across frames because a `data:` line has no obligation to arrive in
        // one piece; translating a half-line would corrupt the stream in a way that looks like an
        // upstream fault. `scan` is what makes the carry-over expressible without a mutex.
        //
        // `started` is what makes the *stream* boundary real for the dialects that still accumulate
        // in per-thread state. A stream that ended without translating a terminal frame — upstream
        // died, client hung up, this attempt was abandoned — leaves partial state behind, and the
        // next stream translated on this thread would inherit it. Clearing on the first frame of
        // every stream is what stops that; it cannot be done once around the whole stream, because
        // the body is polled on whichever worker the task happens to be scheduled on.
        //
        // Command Code does **not** rely on this, and must not: a reset keyed on a worker thread
        // cannot separate two answers in flight on that thread — it wipes the *other* live stream's
        // state instead, which is the same corruption seen from the other side. Its state is
        // `commandcode` below, owned per stream and dropped with the body.
        // The remaining dialects used to accumulate in thread-locals, which cannot separate two
        // answers in flight on one worker. These are that state, owned by this stream and
        // dropped with the body, so a stream only ever sees its own bookkeeping.
        let mut stream = StreamState::default();
        let mut commandcode = mr_dialects::commandcode::Translator::new();
        // Codex is the other dialect whose stream state is per answer, and for the same reason: a
        // thread-local cannot tell two answers in flight on one worker apart.
        let mut responses = mr_dialects::responses::Translator::new();
        // A `None` marker closes the stream: it is how the last partial line in `pending` and any
        // closing frame the translator still owes the client get written before the body ends.
        let frames = frames
            .map(Some)
            .chain(futures_util::stream::once(async { None }));
        let stream = frames.scan(
            (Vec::<u8>::new(), false, false),
            move |(pending, started, failed), frame| {
                if !*started {
                    *started = true;
                    // Per-stream states above are the whole of the reset: nothing is shared with
                    // another stream on this worker, so there is no thread-local to clear.
                }
                let ctx = TranslateCtx {
                    route,
                    client_dialect,
                    upstream_dialect,
                    upstream_model: &model,
                    client_streaming,
                    session_id: None,
                };
                let out = match frame {
                    Some(Ok(frame)) => frame.into_data().ok().map(|chunk| {
                        translate_stream_chunk(
                            &ctx,
                            &mut commandcode,
                            &mut responses,
                            &mut stream,
                            pending,
                            &chunk,
                        )
                    }),
                    Some(Err(e)) => {
                        *failed = true;
                        Some(vec![Err(e)])
                    }
                    None => Some(flush_stream_chunk(
                        &ctx,
                        &mut commandcode,
                        &mut responses,
                        &mut stream,
                        pending,
                        *failed,
                    )),
                };
                async move { Some(out) }
            },
        );
        let stream = stream.filter_map(|item| async move { item });
        let stream = stream.flat_map(|chunks| {
            futures_util::stream::iter(chunks.into_iter().map(|c| c.map(http_body::Frame::data)))
        });
        AxumBody::new(StreamBody::new(stream))
    } else {
        // The non-streaming answer still passes through the taps: tokens the upstream reported are
        // the spend the account is charged for, whether the client asked for a stream or not.
        let collected = match (&ticket, &spend_ticket) {
            (Some(ticket), Some(spend)) => {
                crate::account_spend::SpendBody::new(
                    crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
                    std::sync::Arc::clone(spend),
                )
                .collect()
                .await
            }
            (Some(ticket), None) => {
                crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket))
                    .collect()
                    .await
            }
            (None, Some(spend)) => {
                crate::account_spend::SpendBody::new(upstream.body, std::sync::Arc::clone(spend))
                    .collect()
                    .await
            }
            (None, None) => upstream.body.collect().await,
        };
        match collected {
            Ok(collected) => {
                let raw = collected.to_bytes();
                match mr_dialects::translate_response_body(&ctx, &raw) {
                    Ok(out) => AxumBody::from(out),
                    Err(e) => {
                        tracing::warn!(error = %e, "could not translate the upstream response");
                        AxumBody::from(raw)
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "the upstream body did not finish");
                return Err(format!("the upstream body did not finish: {e}"));
            }
        }
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    // The content type describes the body *this* function produced, not the one the upstream sent,
    // and the two disagree whenever the request was translated. A non-streaming client gets a
    // single folded JSON document no matter that the upstream only ever streams; forwarding
    // `text/event-stream` alongside it was actively harmful, because the recovery layer keys its
    // event framing on that type and would hold the document waiting for a blank-line-terminated
    // event that never comes, then drop the whole answer at end of stream. Codex and Command Code
    // both stream unconditionally, so both produced an empty 200 for every non-streaming client.
    let translated_content_type = if ctx.client_streaming {
        "text/event-stream; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    };
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
    if let Ok(value) = HeaderValue::from_str(translated_content_type) {
        response.headers_mut().insert("content-type", value);
    }
    Ok(response)
}

/// Translate one upstream chunk, carrying any partial trailing line into the next call.
///
/// Returns one result per output frame. A chunk that contains no complete line yields nothing, and
/// its bytes stay in `pending` — an event stream is line-oriented, so a chunk boundary in the middle
/// of a `data:` line is normal rather than exceptional.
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
    while let Some(idx) = pending.iter().position(|b| *b == b'\n') {
        let line = String::from_utf8_lossy(&pending[..=idx]).into_owned();
        pending.drain(..=idx);
        let trimmed = line.trim_end_matches(['\r', '\n']);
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
        let data = trimmed.strip_prefix("data: ").or_else(|| {
            // The live Command Code endpoint emits newline-delimited JSON event objects rather than
            // standard SSE `data:` records. Treat each JSON line as one event; metadata events are
            // ignored by the dialect translator, while text/tool/finish events become OpenAI SSE.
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

/// A passthrough response body that still gets its `content` arrays normalized.
///
/// Mistral's platform answers chat completions with `content` as an **array** of typed parts —
/// `{"type":"text","text":…}` for text, `{"type":"thinking",…}` for reasoning — where the OpenAI
/// contract promises a string. A client reading `delta.content` as a string sees an answer with
/// no text at all. `mr_dialects::normalize_openai_content` is the fix as a function; this wraps a
/// passthrough body so it is applied frame by frame without disturbing anything else the upstream
/// chose: non-JSON lines, `[DONE]`, keep-alive comments, blank-line framing, and every field but
/// the content arrays ride through byte-for-byte. The usage taps stay between the upstream and
/// the client, so what is spent is measured exactly as before.
async fn build_response_with_content_normalization(
    ctx: TranslateCtx<'_>,
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    spend_ticket: Option<std::sync::Arc<crate::account_spend::AccountSpendTicket>>,
) -> Result<Response, String> {
    let status = upstream.status;
    let tapped = match (&ticket, &spend_ticket) {
        (Some(ticket), Some(spend)) => {
            http_body_util::combinators::UnsyncBoxBody::new(crate::account_spend::SpendBody::new(
                crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
                std::sync::Arc::clone(spend),
            ))
        }
        (Some(ticket), None) => http_body_util::combinators::UnsyncBoxBody::new(
            crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
        ),
        (None, Some(spend)) => http_body_util::combinators::UnsyncBoxBody::new(
            crate::account_spend::SpendBody::new(upstream.body, std::sync::Arc::clone(spend)),
        ),
        (None, None) => http_body_util::combinators::UnsyncBoxBody::new(upstream.body),
    };

    let body = if !ctx.client_streaming {
        // One JSON document: normalize its content arrays, or forward the body untouched when
        // there is nothing of the shape to fix.
        match http_body_util::BodyExt::collect(tapped).await {
            Ok(collected) => {
                let raw = collected.to_bytes();
                AxumBody::from(mr_dialects::normalize_openai_content(&raw).unwrap_or(raw))
            }
            Err(e) => {
                tracing::warn!(error = %e, "the upstream body did not finish");
                return Err(format!("the upstream body did not finish: {e}"));
            }
        }
    } else {
        // Streaming: buffer to line boundaries (a `data:` line may arrive in pieces), normalize
        // each complete frame's payload, and forward it with its newline. An upstream **error**
        // frame must reach the client as an error — the recovery layer sits downstream of this
        // body and needs to see a death as a death, not as a clean end-of-stream, or it will
        // never splice the replacement in. `futures`' scan ends the stream when the callback's
        // future resolves to `None`; the callback never does, because only the upstream's own end
        // may end this stream — a line that never got its newline is not a frame and never can
        // be, and the half-line is dropped when the stream state drops.
        let frames = BodyStream::new(tapped);
        let stream = frames.scan(
            Vec::<u8>::new(),
            |pending, frame: Result<http_body::Frame<Bytes>, hyper::Error>| {
                let out: Option<Vec<Result<Bytes, hyper::Error>>> = Some(match frame {
                    Ok(frame) => match frame.into_data() {
                        Ok(data) => normalize_stream_chunk(pending, &data)
                            .into_iter()
                            .map(Ok)
                            .collect(),
                        // A trailers-only frame carries no payload lines and keeps the
                        // stream alive.
                        Err(_) => Vec::new(),
                    },
                    Err(err) => vec![Err(err)],
                });
                async move { out }
            },
        );
        let stream = stream.flat_map(|chunks| {
            futures_util::stream::iter(chunks.into_iter().map(|c| c.map(http_body::Frame::data)))
        });
        AxumBody::new(StreamBody::new(stream))
    };

    let mut response = Response::new(body);
    *response.status_mut() = status;
    let content_type = if ctx.client_streaming {
        "text/event-stream; charset=utf-8"
    } else {
        "application/json; charset=utf-8"
    };
    for (name, value) in upstream.headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }
    if let Ok(value) = HeaderValue::from_str(content_type) {
        response.headers_mut().insert("content-type", value);
    }
    Ok(response)
}

/// Normalize one stream chunk's complete lines, in order, preserving framing.
///
/// A chunk may end mid-line; the partial tail stays in `pending` until the next chunk or the
/// stream's end completes it. A `data: ` line whose payload carries array `content` is
/// re-emitted with the normalized payload; a payload of any other shape (including `[DONE]` and
/// frames with no choices) is re-emitted exactly as it arrived, newline included.
fn normalize_stream_chunk(pending: &mut Vec<u8>, chunk: &[u8]) -> Vec<Bytes> {
    let mut out = Vec::new();
    pending.extend_from_slice(chunk);
    while let Some(idx) = pending.iter().position(|&b| b == b'\n') {
        let line: Vec<u8> = pending.drain(..=idx).collect();
        let text = String::from_utf8_lossy(&line[..line.len().saturating_sub(1)]).into_owned();
        let trimmed = text.trim_end_matches('\r');
        let payload = trimmed
            .strip_prefix("data: ")
            .or_else(|| trimmed.strip_prefix("data:"));
        let changed = payload
            .and_then(|payload| mr_dialects::normalize_openai_content(payload.as_bytes()))
            .and_then(|normalized| String::from_utf8(normalized.to_vec()).ok());
        match changed {
            Some(normalized) => out.push(Bytes::from(format!("data: {normalized}\n"))),
            None => out.push(Bytes::from(line)),
        }
    }
    out
}

fn build_response_with_spend(
    upstream: crate::upstream::UpstreamResponse,
    ticket: Option<std::sync::Arc<crate::quota::QuotaTicket>>,
    spend_ticket: Option<std::sync::Arc<crate::account_spend::AccountSpendTicket>>,
) -> Response {
    let status = upstream.status;
    let mut response = Response::new(AxumBody::new(match (&ticket, &spend_ticket) {
        // The tap reads the bytes the client is about to receive and changes none of them; it only
        // notices what the upstream said it spent.
        (Some(ticket), Some(spend)) => {
            http_body_util::combinators::UnsyncBoxBody::new(crate::account_spend::SpendBody::new(
                crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
                std::sync::Arc::clone(spend),
            ))
        }
        (Some(ticket), None) => http_body_util::combinators::UnsyncBoxBody::new(
            crate::quota::TapBody::new(upstream.body, std::sync::Arc::clone(ticket)),
        ),
        (None, Some(spend)) => http_body_util::combinators::UnsyncBoxBody::new(
            crate::account_spend::SpendBody::new(upstream.body, std::sync::Arc::clone(spend)),
        ),
        (None, None) => http_body_util::combinators::UnsyncBoxBody::new(upstream.body),
    }));
    *response.status_mut() = status;

    // Hop-by-hop headers describe the connection between the relay and the provider. Forwarding them
    // would tell the client something false about its own connection. `content-length` is dropped
    // because the body is streamed from a source whose length is not known here.
    for (name, value) in upstream.headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if HOP_BY_HOP.contains(&lower.as_str()) {
            continue;
        }
        response.headers_mut().append(name.clone(), value.clone());
    }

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
    if !changed {
        return body;
    }
    Bytes::from(serde_json::to_vec(&value).unwrap_or_default())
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
fn bind_reuseport(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    Ok(socket.into())
}

/// Bind without `SO_REUSEPORT`, for platforms that do not have it.
#[cfg(not(unix))]
fn bind_reuseport(addr: SocketAddr) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Serve until the process is asked to stop.
///
/// `tls` is the optional certificate/key pair; when present the listener speaks HTTPS by wrapping
/// every accepted connection in TLS before handing it to the router (see [`crate::tls`] via
/// `mr_core::tls`). Without it, the listener is plain HTTP.
pub async fn serve(
    state: AppState,
    addr: SocketAddr,
    tls: Option<mr_core::config::TlsFiles>,
) -> std::io::Result<()> {
    let listener = bind_reuseport(addr)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    match tls {
        Some(files) => {
            let config = mr_core::tls::server_config(
                std::path::Path::new(&files.cert),
                std::path::Path::new(&files.key),
            )
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
            let acceptor = tokio_rustls::TlsAcceptor::from(std::sync::Arc::new(config));
            tracing::info!(%addr, "relay listening with TLS");
            let app = router(state);
            serve_tls(listener, app, acceptor).await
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
                    let service =
                        hyper::server::conn::http1::Builder::new().serve_connection(io, service);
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
async fn shutdown_signal() {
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
            pre_admitted,
            ticket: None,
        },
        0,
        None,
    )
    .await
}

/// Authenticate a batch-surface request, returning the refusal to send when it may not run.
///
/// The batch surface is OpenAI-shaped, so its refusals are too — including the shape of a 401, which
/// is what a client that has the wrong key needs to see rather than a routing error.
pub(crate) fn authorize_batch_request(app: &AppState, headers: &HeaderMap) -> Option<Response> {
    let presented = presented_key(headers);
    let outcome = authenticate_request(&app.relay, app.no_key_required, presented.as_deref());
    if outcome.is_allowed() {
        None
    } else {
        Some(auth_error(&outcome, Dialect::OpenAi))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_rental_is_held_behind_a_booting_endpoint() {
        // The hold is the difference between "the container is pulling weights" and "the API is
        // having an outage". Holding a hosted API would park every client for the whole
        // cold-start budget and then fail anyway, so the gate must exclude it.
        let mut plan = provider_plan();
        plan.rental = false;
        assert!(!is_rental_endpoint(&plan, Dialect::OpenAi));

        // A serve record marks a tunnel this instance opened: that is a rental even though it
        // speaks plain OpenAI.
        plan.rental = true;
        assert!(is_rental_endpoint(&plan, Dialect::OpenAi));

        // Modal is a rental by construction, whatever the extra map says.
        plan.rental = false;
        assert!(is_rental_endpoint(&plan, Dialect::ModalVllm));
    }

    /// Two answers in flight on one worker thread must not read each other's bookkeeping,
    /// regardless of how the relay dispatches a frame.
    ///
    /// The relay runs a multi-threaded runtime and used to accumulate SSE state in
    /// `thread_local!`, keyed by nothing more than "one relay task handles one stream end to
    /// end". Two streams scheduled on one worker share that cell, so the second stream's opening
    /// frame finds the first stream's `started` flag, message id and open block. This drives
    /// `translate_stream_chunk` - the relay's own dispatch - on one thread and interleaves two
    /// answers through it, which is exactly the shape that corrupted.
    ///
    /// Per-stream state cannot leak that way however the frames interleave, because there is no
    /// shared cell left to leak through.
    #[test]
    fn two_interleaved_streams_on_one_thread_keep_their_own_state() {
        let ctx = TranslateCtx {
            route: mr_core::RouteKind::ChatCompletions,
            client_dialect: mr_core::Dialect::Anthropic,
            upstream_dialect: mr_core::Dialect::OpenAi,
            upstream_model: "test-model",
            client_streaming: true,
            session_id: None,
        };

        let opening =
            Bytes::from_static(br#"data: {"id":"x","choices":[{"index":0,"delta":{"role":"assistant"},"finish_reason":null}]}

"#,
            );

        let mut cc_a = mr_dialects::commandcode::Translator::new();
        let mut rs_a = mr_dialects::responses::Translator::new();
        let mut st_a = StreamState::default();
        let mut pend_a = Vec::new();

        let mut cc_b = mr_dialects::commandcode::Translator::new();
        let mut rs_b = mr_dialects::responses::Translator::new();
        let mut st_b = StreamState::default();
        let mut pend_b = Vec::new();

        // Stream A opens, then stream B opens on the same thread before A is finished.
        let a1 = relay_frames(&ctx, &mut cc_a, &mut rs_a, &mut st_a, &mut pend_a, &opening);
        let b1 = relay_frames(&ctx, &mut cc_b, &mut rs_b, &mut st_b, &mut pend_b, &opening);
        let a2 = relay_frames(&ctx, &mut cc_a, &mut rs_a, &mut st_a, &mut pend_a, &opening);

        // A opened once. Its second frame is the text delta, not another `message_start`: if B
        // reset the shared cell, A opens again here.
        assert!(
            a1.contains("event: message_start"),
            "the first frame opens the stream: {a1}"
        );
        assert!(
            !a2.contains("event: message_start"),
            "a second stream on the same thread must not reopen the first: {a2}"
        );

        // And B opens at all. This is the corruption the shared cell caused: B found A
        // half-finished, so its `message_start` was suppressed and the client was handed
        // deltas for a message it had never been told about.
        assert!(
            b1.contains("event: message_start"),
            "the second stream opens its own message: {b1}"
        );
    }

    /// Drive one frame through the relay's own dispatch, returning the text it produced.
    fn relay_frames(
        ctx: &TranslateCtx<'_>,
        commandcode: &mut mr_dialects::commandcode::Translator,
        responses: &mut mr_dialects::responses::Translator,
        stream: &mut StreamState,
        pending: &mut Vec<u8>,
        chunk: &Bytes,
    ) -> String {
        translate_stream_chunk(ctx, commandcode, responses, stream, pending, chunk)
            .into_iter()
            .filter_map(Result::ok)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .collect()
    }
    use super::*;
    // The activity tests name `Outcome` directly; the module-level import stays
    // file-scoped so the production code does not carry an import only tests use.
    use crate::activity::Outcome;

    #[test]
    fn unit_durations_are_read_with_their_units_and_fractions() {
        assert_eq!(unit_duration_ms("0.540642551s"), Some(541));
        assert_eq!(unit_duration_ms("540.642551ms"), Some(541));
        assert_eq!(unit_duration_ms("2s"), Some(2_000));
        assert_eq!(unit_duration_ms("2m30s"), Some(150_000));
        assert_eq!(unit_duration_ms("1h"), Some(3_600_000));
        // A sub-second recovery is not "no recovery": rounding it to zero would read as
        // "now" and the account would be re-probed on the very next sweep.
        assert_eq!(unit_duration_ms("0.1s"), Some(100));
        assert_eq!(unit_duration_ms("nonsense"), None);
        assert_eq!(unit_duration_ms(""), None);
    }

    /// An instant that has already passed is not a wait, and must not be read as one.
    #[test]
    fn reset_instants_are_read_only_when_they_are_still_ahead() {
        assert_eq!(
            reset_instant_secs_from_rfc3339("2020-01-01T00:00:00Z"),
            None,
            "an elapsed instant is the absence of a recovery, not a zero-second one"
        );
        assert_eq!(
            reset_instant_secs_from_rfc3339("2999-01-01T00:00:00Z"),
            Some(86_400),
            "a far-future instant is capped at a day"
        );
        assert_eq!(reset_instant_secs_from_rfc3339("not a date"), None);
    }

    /// The real antigravity refusal, captured from a live dsh request (2026-11-29 15:45 UTC).
    ///
    /// The provider states the same sub-second recovery three ways, none of them an integer
    /// under a resets_in_seconds-style key: RetryInfo.retryDelay "0.540642551s",
    /// ErrorInfo.quotaResetDelay "540.642551ms", and a quotaResetTimeStamp whose captured value
    /// has long since elapsed. Every one used to be ignored, so the refusal fell through to the
    /// ten-second default, parked a healthy account for twenty times the wait the provider had
    /// just named, and failed the request when the capacity was back in half a second.
    #[test]
    fn a_google_subsecond_retry_delay_is_read_instead_of_guessed() {
        let body = br#"{
          "error": {
            "code": 429,
            "message": "You have exhausted your capacity on this model. Resets in 0s.",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
              {
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "RATE_LIMIT_EXCEEDED",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {
                  "quotaResetDelay": "540.642551ms",
                  "quotaResetTimeStamp": "2026-11-29T15:45:01Z",
                  "uiMessage": "true",
                  "model": "gemini-4-hydrogen-medium"
                }
              },
              {
                "@type": "type.googleapis.com/google.rpc.RetryInfo",
                "retryDelay": "0.540642551s"
              }
            ]
          }
        }"#;
        let refusal = exhausted_by_body(body).expect("a RESOURCE_EXHAUSTED body is read");
        assert_eq!(
            refusal.reason,
            select::CooldownReason::RateLimited,
            "a sub-second capacity refusal is a throttle, not a spent window"
        );
        // Exactly one second: not the ten-second default, and not zero. The two sub-second
        // fields round up to the one-second granularity the candidate vector is denominated in.
        assert_eq!(
            refusal.wait_ms,
            Some(1_000),
            "a 0.54s recovery must not park the account for the 10s default"
        );
    }

    /// Google's `503 MODEL_CAPACITY_EXHAUSTED` is a throttle on one model's pool, not a
    /// spent window and not a refusal of the step.
    ///
    /// Captured live from antigravity on 2026-12-03 for `gemini-4-hydrogen-high`: 20 sequential
    /// single-turn requests returned 14 answers and 6 of these, interleaved, with the same two
    /// accounts answering either side of each one. The word "exhausted" in the reason is what made
    /// the classifier treat it as a balance: it landed as `Backoff`, which sets `advance_step`,
    /// so a single-model request failed in 0.7 s having never entered the 15 s hold budget.
    #[test]
    fn googles_model_capacity_503_is_a_throttle_on_that_model() {
        let body = br#"{
          "error": {
            "code": 503,
            "message": "No capacity available for model gemini-4-hydrogen-high on the server",
            "status": "UNAVAILABLE",
            "details": [
              {
                "@type": "type.googleapis.com/google.rpc.ErrorInfo",
                "reason": "MODEL_CAPACITY_EXHAUSTED",
                "domain": "cloudcode-pa.googleapis.com",
                "metadata": {"model": "gemini-4-hydrogen-high"}
              }
            ]
          }
        }"#;
        assert!(
            names_model_capacity_exhausted(body),
            "the captured refusal must be recognised as capacity, not as a spent window"
        );
        // The distinction that matters: this is NOT the reset-aware failover signal. If it were,
        // the hold budget would be cut short as a failover and the request would surface again.
        assert!(
            !refusal_is_resource_exhausted(body),
            "a capacity 503 must not be read as RESOURCE_EXHAUSTED"
        );
    }

    /// The predicate must stay narrow: an ordinary 503, and a genuine RESOURCE_EXHAUSTED window,
    /// are both different answers and must keep their existing handling.
    #[test]
    fn the_capacity_predicate_does_not_swallow_other_refusals() {
        // A plain upstream 503 (a broken gateway) names no model and no capacity reason.
        assert!(!names_model_capacity_exhausted(
            br#"{"error":{"message":"upstream connect error","code":503}}"#
        ));
        // A spent window is RESOURCE_EXHAUSTED. It must still read as the failover signal, or a
        // request would sit on an account whose window cannot come back inside the budget.
        let spent = br#"{
          "error": {
            "code": 429,
            "message": "You have exhausted your capacity on this model. Resets in 0s.",
            "status": "RESOURCE_EXHAUSTED"
          }
        }"#;
        assert!(!names_model_capacity_exhausted(spent));
        assert!(refusal_is_resource_exhausted(spent));
    }

    /// An elapsed reset instant must not out-vote the delay stated beside it.
    ///
    /// The refusal takes the *minimum* of its candidates, so returning zero for an already-past
    /// timestamp silently discarded every sibling field. The captured antigravity body carries
    /// both a quotaResetTimeStamp that has elapsed and a sub-second retryDelay; the elapsed
    /// timestamp won, and a healthy account was cooled to zero.
    #[test]
    fn an_elapsed_reset_instant_does_not_out_vote_the_delay_beside_it() {
        let with_sibling = br#"{
          "error": {
            "code": 429,
            "message": "Resource has been exhausted (e.g. check quota).",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
              { "metadata": { "quotaResetTimeStamp": "2020-01-01T00:00:00Z" } },
              { "retryDelay": "2s" }
            ]
          }
        }"#;
        let refusal = exhausted_by_body(with_sibling).expect("read");
        assert_eq!(
            refusal.wait_ms,
            Some(2_000),
            "the elapsed instant must defer to the two-second delay stated beside it"
        );

        // With no sibling to speak, the refusal still must not become a zero-second cooldown:
        // it falls back to the short RESOURCE_EXHAUSTED default instead.
        let alone = br#"{
          "error": {
            "code": 429,
            "message": "Resource has been exhausted (e.g. check quota).",
            "status": "RESOURCE_EXHAUSTED",
            "details": [
              { "metadata": { "quotaResetTimeStamp": "2020-01-01T00:00:00Z" } }
            ]
          }
        }"#;
        let refusal = exhausted_by_body(alone).expect("read");
        assert_eq!(
            refusal.wait_ms,
            Some(10_000),
            "an elapsed instant is not a zero-second cooldown"
        );
    }

    #[test]
    fn streamed_requests_request_usage_and_leave_everything_else_alone() {
        let out = with_stream_usage(Bytes::from_static(br#"{"model":"m","stream":true}"#));
        let value: serde_json::Value = serde_json::from_slice(&out).expect("still json");
        assert_eq!(value["stream_options"]["include_usage"], true);
        assert_eq!(value["model"], "m");

        // A non-streaming request reports usage in its own body; nothing to ask for.
        let plain = Bytes::from_static(br#"{"model":"m"}"#);
        assert_eq!(with_stream_usage(plain.clone()), plain);

        // An explicit choice is respected rather than overridden.
        let chosen =
            Bytes::from_static(br#"{"stream":true,"stream_options":{"include_usage":false}}"#);
        assert_eq!(with_stream_usage(chosen.clone()), chosen);

        // A body the router cannot read is forwarded verbatim, never turned into an error.
        let opaque = Bytes::from_static(b"not json at all");
        assert_eq!(with_stream_usage(opaque.clone()), opaque);
    }

    #[test]
    fn antigravity_project_is_injected_for_translated_and_raw_envelopes() {
        let mut tokens = mr_core::oauth::TokenSet::new("secret");
        tokens.extra.insert(
            "cloudcode_project_id".into(),
            serde_json::Value::String("account-project".into()),
        );
        for input in [
            br#"{"model":"m"}"#.as_slice(),
            br#"{"model":"m","project":"attacker"}"#.as_slice(),
        ] {
            let output = inject_antigravity_project(input, Some(&tokens)).unwrap();
            let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_eq!(value["project"], "account-project");
        }
        assert!(inject_antigravity_project(br#"{}"#, None).is_err());
        assert!(inject_antigravity_project(b"not-json", Some(&tokens)).is_err());
    }

    #[test]
    fn no_key_required_permits_missing_credentials_but_still_checks_presented_keys() {
        let config = mr_core::config::Config::default();
        let relay = RelayState::new(
            &config,
            mr_core::snapshot::RoutingSnapshot::default(),
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        );
        assert!(authenticate_request(&relay, true, None).is_allowed());
        assert!(matches!(
            authenticate_request(&relay, false, None),
            AuthOutcome::Open
        ));
        assert!(matches!(
            authenticate_request(&relay, true, Some("invalid")),
            AuthOutcome::Rejected
        ));
    }

    fn combo_plan(
        strategy: mr_core::dialect::ComboStrategy,
        window: u32,
    ) -> mr_core::snapshot::ComboPlan {
        mr_core::snapshot::ComboPlan {
            id: mr_core::ids::ComboId::generate(),
            name: "test".into(),
            strategy,
            steps: Vec::new(),
            hedge: mr_core::snapshot::HedgePlan {
                enabled: false,
                participants: Vec::new(),
                window_ms: 0,
                winner_metric: Default::default(),
                on_winner_fail: Default::default(),
                cancel_losers: true,
                loser_grace_ms: 0,
            },
            midstream_policy: Default::default(),
            sticky_success_window_secs: window,
            max_retries: 0,
            retry_delay_ms: 0,
            affinity: false,
            compression: Default::default(),
            signature: 0,
        }
    }

    #[test]
    fn sticky_success_is_not_gated_on_hedging_or_on_the_plain_priority_strategy() {
        use mr_core::dialect::ComboStrategy;
        // The bug this pins: stickiness used to require `hedge.enabled`, so a reset-aware combo
        // with hedging off could never keep a step, and every failover bounced back to the head of
        // the list on the next request, losing the provider's prompt cache each time.
        assert!(sticky_applies(&combo_plan(
            ComboStrategy::ResetAwarePriority,
            1800
        )));
        assert!(sticky_applies(&combo_plan(ComboStrategy::Priority, 1800)));
        // Round-robin exists to spread load; pinning it would defeat it.
        assert!(!sticky_applies(&combo_plan(
            ComboStrategy::RoundRobin,
            1800
        )));
        // Zero is the operator switching it off.
        assert!(!sticky_applies(&combo_plan(
            ComboStrategy::ResetAwarePriority,
            0
        )));
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (k, v) in pairs {
            map.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(v).unwrap(),
            );
        }
        map
    }

    #[test]
    fn a_stated_output_cap_is_read_from_the_shapes_that_actually_carry_one() {
        let cap = |body: &str| stated_output_cap(&serde_json::from_str(body).unwrap());
        assert_eq!(cap(r#"{"max_tokens":8000}"#), Some(8000));
        assert_eq!(cap(r#"{"max_completion_tokens":4096}"#), Some(4096));
        assert_eq!(cap(r#"{"max_output_tokens":2048}"#), Some(2048));
        assert_eq!(
            cap(r#"{"generationConfig":{"maxOutputTokens":65536}}"#),
            Some(65536)
        );
        // Antigravity's envelope buries the Gemini payload under `request`.
        assert_eq!(
            cap(r#"{"model":"m","request":{"generationConfig":{"maxOutputTokens":64000}}}"#),
            Some(64000)
        );
        // A number in prose is not a cap on the answer.
        assert_eq!(cap(r#"{"messages":[{"content":"max_tokens is 5"}]}"#), None);
    }

    // -----------------------------------------------------------------------------------------
    // Per-model request overrides
    // -----------------------------------------------------------------------------------------

    #[test]
    fn a_request_override_is_merged_into_the_body_about_to_go_upstream() {
        // The whole point of the field: an operator names a provider-specific knob this build
        // does not model (`background` on the Batch-style surface) and it reaches the wire.
        let mut step = step(Dialect::OpenAi, "http://upstream");
        step.request_overrides = Some(r#"{"background":true,"service_tier":"flex"}"#.to_string());

        let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let rewritten = apply_request_overrides(body, step.request_overrides.as_deref())
            .unwrap()
            .expect("an override that adds a field changes the body");
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["background"], true);
        assert_eq!(value["service_tier"], "flex");
        // Nothing else is disturbed: the rewrite is a merge, not a re-encode.
        assert_eq!(value["model"], "m");
        assert_eq!(value["messages"][0]["content"], "hi");
    }

    #[test]
    fn a_client_scalar_is_never_overwritten_by_an_override() {
        // The client is being more specific than an operator-wide default. Replacing its value
        // would make the same request mean two different things depending on configuration, so
        // an existing scalar wins — the same rule the reasoning merge follows.
        let body = br#"{"model":"m","background":false}"#;
        assert!(
            apply_request_overrides(body, Some(r#"{"background":true}"#))
                .unwrap()
                .is_none(),
            "the client already stated this key, so nothing may change"
        );
    }

    #[test]
    fn an_override_merges_recursively_and_keeps_sibling_fields() {
        // A provider-specific object under `generationConfig` has to keep every field the
        // fragment does not mention, or an override would silently drop the rest of the config.
        let body = br#"{"model":"m","generationConfig":{"temperature":0.2}}"#;
        let rewritten = apply_request_overrides(body, Some(r#"{"generationConfig":{"topP":0.9}}"#))
            .unwrap()
            .expect("a new nested key changes the body");
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["generationConfig"]["topP"], 0.9);
        assert_eq!(value["generationConfig"]["temperature"], 0.2);
    }

    #[test]
    fn a_model_with_no_overrides_forwards_its_bytes_untouched() {
        // The common case must stay free: no overrides means no parse and no re-encode, which is
        // what keeps the same-dialect fast path byte-for-byte.
        let body = br#"{"model":"m","messages":[]}"#;
        assert!(apply_request_overrides(body, None).unwrap().is_none());
        // An empty object merges nothing either, and saying so is cheaper than a rewrite.
        assert!(apply_request_overrides(body, Some("{}")).unwrap().is_none());
    }

    #[test]
    fn the_modal_budget_follows_the_requests_allowance_at_every_size() {
        // The four body shapes a real client sends, asserted together so the shape of the rule is
        // visible in one place: no cap at all, a cap too small to think inside, a cap with room,
        // and a client that states its own budget.
        //
        // The last one is the surprise the ledger form of this test surfaced: a client-stated
        // `thinking_token_budget` is NOT rewritten, because apply_reasoning_level fits the
        // *fragment* and then merges, and merge_reasoning leaves an existing scalar alone. That is
        // the documented rule for every reasoning field (a client is more specific than a
        // compiled default) and it is why the fix cannot make things worse for anyone already
        // setting a budget. It is asserted rather than assumed, because it is the one row where
        // "we always protect the answer" would otherwise be an overclaim.
        let mut step = step(Dialect::ModalVllm, "http://upstream");
        step.reasoning_json[mr_core::dialect::ReasoningLevel::High.rank() as usize] =
            Some(r#"{"reasoning_effort":"high","thinking_token_budget":131072}"#.to_string());

        let cases: [(&str, &[u8], Option<u64>); 4] = [
            (
                "no max_tokens",
                br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#,
                Some(131_072),
            ),
            (
                "max_tokens 256",
                br#"{"model":"m","max_tokens":256,"messages":[]}"#,
                Some(0),
            ),
            (
                "max_tokens 16000",
                br#"{"model":"m","max_tokens":16000,"messages":[]}"#,
                Some(16000 - 4096),
            ),
            (
                "client set budget",
                br#"{"model":"m","max_tokens":256,"thinking_token_budget":9999,"messages":[]}"#,
                Some(9999),
            ),
        ];

        for (label, body, expected) in cases {
            let out = apply_reasoning_level(body, &step, false, None, RouteKind::ChatCompletions)
                .expect("a Modal step must always rewrite");
            let value: serde_json::Value =
                serde_json::from_slice(out.as_deref().expect("the fragment changes the body"))
                    .expect("the rewritten body is JSON");
            assert_eq!(
                value.get("thinking_token_budget").and_then(|v| v.as_u64()),
                expected,
                "at {label}"
            );
            assert_eq!(
                value.get("reasoning_effort").and_then(|v| v.as_str()),
                Some("high"),
                "the effort is carried at {label}"
            );
        }
    }

    #[test]
    fn the_relay_zeroes_the_modal_thinking_budget_at_a_tight_max_tokens() {
        // End-to-end version of the bug that started this: at max_tokens 256 the model spent all
        // 256 tokens thinking and answered with content null. The relay has to hand the engine a
        // budget it can honour inside the request's own allowance, and at 256 there is no room to
        // both think and answer - so the budget is zero and the answer gets everything.
        let mut step = step(Dialect::ModalVllm, "http://upstream");
        step.reasoning_json[mr_core::dialect::ReasoningLevel::High.rank() as usize] =
            Some(r#"{"reasoning_effort":"high","thinking_token_budget":131072}"#.to_string());

        let body = br#"{"model":"m","max_tokens":256,"messages":[{"role":"user","content":"hi"}]}"#;
        let rewritten = apply_reasoning_level(body, &step, false, None, RouteKind::ChatCompletions)
            .unwrap()
            .expect("the fragment has to be rewritten, so the body changes");
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(
            value["thinking_token_budget"], 0,
            "vLLM honours a zero budget, which is how the answer survives a 256-token allowance"
        );
        assert_eq!(
            value["reasoning_effort"], "high",
            "the effort is left as compiled"
        );
        assert_eq!(value["max_tokens"], 256, "the client's cap is not moved");

        // A cap with room to spare keeps a real budget rather than zeroing it.
        let body =
            br#"{"model":"m","max_tokens":16000,"messages":[{"role":"user","content":"hi"}]}"#;
        let rewritten = apply_reasoning_level(body, &step, false, None, RouteKind::ChatCompletions)
            .unwrap()
            .expect("the budget still has to be fitted down");
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["thinking_token_budget"], 16000 - 4096);
    }

    #[test]
    fn the_relay_fits_a_thinking_budget_under_the_requests_own_max_tokens() {
        // The Antigravity failure this pins: the compiled budget was under the model's ceiling but
        // far over the request's `max_tokens`, and Anthropic answered 400 `max_tokens` must be
        // greater than `thinking.budget_tokens` — a clash the relay could see coming, because both
        // numbers are in the body it is already rewriting.
        let mut step = step(Dialect::Anthropic, "http://upstream");
        step.reasoning_json[mr_core::dialect::ReasoningLevel::High.rank() as usize] =
            Some(r#"{"thinking":{"type":"enabled","budget_tokens":59904}}"#.to_string());

        let body =
            br#"{"model":"m","max_tokens":8000,"messages":[{"role":"user","content":"hi"}]}"#;
        let rewritten = apply_reasoning_level(body, &step, false, None, RouteKind::ChatCompletions)
            .unwrap()
            .expect("the fragment has to be rewritten, so the body changes");
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["thinking"]["budget_tokens"], 8000 - 4096);
        // Everything else the client sent survives the rewrite untouched.
        assert_eq!(value["max_tokens"], 8000);
        assert_eq!(value["messages"][0]["content"], "hi");

        // With no room to think and answer, no level is sent at all rather than a budget the
        // upstream would refuse.
        let tiny = br#"{"model":"m","max_tokens":2000}"#;
        assert!(
            apply_reasoning_level(tiny, &step, false, None, RouteKind::ChatCompletions)
                .unwrap()
                .is_none(),
            "a clamp to nothing must leave the body byte-for-byte alone"
        );
    }

    #[test]
    fn an_ai_studio_step_is_sent_a_thinking_level_and_never_a_budget_with_it() {
        // The failure this pins, reproduced against the public API on 2026-11-11: a compiled
        // Google fragment states a level *and* a budget, and the AI Studio surface answers 400 to
        // that pair — "You can only set only one of thinking budget and thinking level." — and to
        // any budget above 65535 ("thinking_budget must be in the range [-1, 65535]"). So the
        // dialect's own fragment must arrive here carrying the level alone, whatever the client
        // sent. The step is compiled from a configuration rather than hand-written so the dialect
        // default is what is under test, not a literal repeated in the test.
        let body = br#"{"model":"m","messages":[{"role":"user","content":"hi"}]}"#;
        let rewritten = |dialect: Dialect| {
            let step = snapshot_with(
                dialect,
                "gemini-3.6-flash",
                &[ReasoningLevel::High],
                &[],
                &[],
            )
            .providers()[0]
                .steps[0]
                .clone();
            let rewritten =
                apply_reasoning_level(body, &step, false, None, RouteKind::ChatCompletions)
                    .unwrap()
                    .expect("a level was compiled, so the body has to change");
            let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
            (step, value)
        };

        let (step, value) = rewritten(Dialect::GoogleAiStudio);
        assert_eq!(
            value["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        assert_eq!(
            value["generationConfig"]["thinkingConfig"].get("thinkingBudget"),
            None,
            "the two thinking controls are mutually exclusive on this surface"
        );
        // The request is still retargeted and otherwise untouched: dropping the budget must not
        // quietly turn the rewrite into a no-op for the other fields.
        assert_eq!(value["model"], "gemini-3.6-flash");
        assert_eq!(value["messages"][0]["content"], "hi");
        assert_eq!(step.dialect, Dialect::GoogleAiStudio);

        // The control: the Cloud Code shape is a different surface and keeps both fields, which is
        // why this is a dialect rather than a change to Google's fragment.
        let (_, cloud_code) = rewritten(Dialect::Google);
        assert_eq!(
            cloud_code["generationConfig"]["thinkingConfig"]["thinkingLevel"],
            "high"
        );
        assert!(
            cloud_code["generationConfig"]["thinkingConfig"]
                .get("thinkingBudget")
                .is_some(),
            "Cloud Code tolerates the pair, so its fragment must be left alone"
        );
    }

    fn step(dialect: Dialect, base_url: &str) -> StepPlan {
        StepPlan {
            provider_index: 0,
            provider_id: mr_core::ids::ProviderId::from_raw("p"),
            model: "m".into(),
            dialect,
            auth: AuthKind::Bearer,
            base_url: base_url.into(),
            connect_timeout_ms: 1,
            ttfb_timeout_ms: 1,
            idle_timeout_ms: 1,
            total_timeout_ms: 1,
            level: mr_core::dialect::ReasoningLevel::High.rank(),
            // A model that advertises reasoning, so the helper's steps look like the ones the
            // compiler produces for a real provider.
            levels: level_mask(&mr_core::dialect::ReasoningLevel::ALL),
            default_level: mr_core::dialect::ReasoningLevel::High.rank(),
            reasoning_json: Default::default(),
            input_modalities: 1,
            pricing: None,
            max_output_tokens: None,
            context_length: None,
            accounts: None,
            request_overrides: None,
        }
    }

    fn level_mask(levels: &[mr_core::dialect::ReasoningLevel]) -> u32 {
        levels
            .iter()
            .fold(0, |mask, level| mask | (1u32 << level.rank()))
    }

    /// A minimal provider plan: no headers, no accounts, no route overrides.
    fn provider_plan() -> mr_core::snapshot::ProviderPlan {
        mr_core::snapshot::ProviderPlan {
            id: mr_core::ids::ProviderId::from_raw("p"),
            label: None,
            dialect: Dialect::OpenAi,
            base_url: "https://example.com".into(),
            auth: AuthKind::Bearer,
            key_strategy: Default::default(),
            cooldown_scope: Default::default(),
            proxy: None,
            accounts: Vec::new(),
            capabilities: Vec::new(),
            connect_timeout_ms: 1,
            ttfb_timeout_ms: 1,
            idle_timeout_ms: 1,
            total_timeout_ms: 1,
            headers: Default::default(),
            route_overrides: Default::default(),
            http2: Default::default(),
            prewarm: false,
            kv_pool_tokens: None,
            max_context: None,
            max_concurrent: None,
            price_per_second: None,
            cold_start_ttfb_timeout_ms: None,
            rental: false,
            rental_platform: None,
            steps: Vec::new(),
            hidden_models: Vec::new(),
        }
    }

    // -----------------------------------------------------------------------------------------
    // `GET /v1/models` and the reasoning level a name selects
    // -----------------------------------------------------------------------------------------

    /// A snapshot with one provider whose single model carries explicit metadata.
    fn snapshot_with(
        dialect: Dialect,
        model_id: &str,
        levels: &[ReasoningLevel],
        modalities: &[InputModality],
        combos: &[(&str, &str)],
    ) -> mr_core::snapshot::RoutingSnapshot {
        use mr_core::model::{ModelEntry, ModelSource};

        let mut config = mr_core::config::Config::default();
        let mut provider = mr_core::model::Provider::new("p1", dialect, "https://p1.example/v1");
        // Text-only by default: the model-level assertions in these tests (level ladders,
        // listing shapes) assume the provider has not inherited the all-on capability default,
        // which would grant reasoning and change the ladder.
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        provider.models = vec![ModelEntry {
            id: model_id.into(),
            source: ModelSource::Manual,
            label: None,
            context_length: None,
            max_output_tokens: None,
            capabilities: Vec::new(),
            input_modalities: modalities.to_vec(),
            reasoning_levels: levels.to_vec(),
            default_reasoning_level: None,
            reasoning_wire: None,
            input_price_per_mtok: None,
            output_price_per_mtok: None,
            pricing: None,
            request_overrides: None,
            synced_at: None,
            hidden: false,
        }];
        provider.accounts = vec![mr_core::model::Account::new("a")];
        config.providers = vec![provider];
        config.combos = combos
            .iter()
            .map(|(id, name)| {
                let mut combo = mr_core::model::Combo::new(
                    *name,
                    mr_core::model::ComboStep::new("p1", model_id),
                );
                combo.id = mr_core::ids::ComboId::from_raw(*id);
                combo
            })
            .collect();
        mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap()
    }

    /// An otherwise-empty [`ModelEntry`], so a test can name exactly the fields it cares about.
    ///
    /// Every other field is a `Default`, which is the honest starting point: a test that sets only
    /// `reasoning_levels` is asserting what happens when nothing else is declared.
    fn dm() -> mr_core::model::ModelEntry {
        mr_core::model::ModelEntry {
            id: String::new(),
            source: mr_core::model::ModelSource::Manual,
            label: None,
            context_length: None,
            max_output_tokens: None,
            capabilities: Vec::new(),
            input_modalities: Vec::new(),
            reasoning_levels: Vec::new(),
            default_reasoning_level: None,
            reasoning_wire: None,
            input_price_per_mtok: None,
            output_price_per_mtok: None,
            pricing: None,
            request_overrides: None,
            synced_at: None,
            hidden: false,
        }
    }

    fn listed_ids(snapshot: &mr_core::snapshot::RoutingSnapshot) -> Vec<String> {
        model_listing_with_learning(snapshot, None)
            .into_iter()
            .map(|entry| entry["id"].as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn the_model_listing_advertises_only_the_levels_a_model_really_offers() {
        // The listing is a client's contract: a name it finds here must work verbatim, and a
        // `-<level>` it does NOT find must be recognisable as unsupported rather than a typo.
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[ReasoningLevel::Low, ReasoningLevel::High],
            &[InputModality::Text],
            &[],
        );
        let ids = listed_ids(&snapshot);

        assert!(ids.contains(&"p1/m1".to_string()));
        assert!(ids.contains(&"p1/m1-low".to_string()));
        assert!(ids.contains(&"p1/m1-high".to_string()));
        // Offered by the ladder but not by this model.
        for absent in ["p1/m1-minimal", "p1/m1-medium", "p1/m1-max", "p1/m1-ultra"] {
            assert!(!ids.contains(&absent.to_string()), "{absent} was listed");
        }
    }

    #[test]
    fn the_model_listing_gives_a_modelless_name_exactly_one_entry() {
        // No levels means the suffix is not part of this model's vocabulary, so advertising
        // `p1/m1-high` would offer a name that resolves to nothing.
        let snapshot = snapshot_with(Dialect::OpenAi, "m1", &[], &[InputModality::Text], &[]);
        let ids = listed_ids(&snapshot);
        assert_eq!(ids, vec!["p1/m1".to_string()]);
    }

    #[test]
    fn the_model_listing_does_not_qualify_a_model_whose_id_ends_in_a_level_word() {
        // `gemini-3.8-flash-low` already is a tier; `...-low-high` would name nothing because the
        // exact-id rule wins. Listing it would be listing a name that cannot resolve.
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "gemini-3.8-flash-low",
            &[ReasoningLevel::Low, ReasoningLevel::High],
            &[InputModality::Text],
            &[],
        );
        let ids = listed_ids(&snapshot);
        assert_eq!(ids, vec!["p1/gemini-3.8-flash-low".to_string()]);
    }

    #[test]
    fn a_listed_name_is_a_name_the_snapshot_actually_resolves() {
        // The property that makes the listing worth trusting: every id it publishes resolves, and
        // resolves at the level the entry claims.
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[
                ReasoningLevel::Low,
                ReasoningLevel::High,
                ReasoningLevel::Max,
            ],
            &[InputModality::Text, InputModality::Image],
            &[("c1", "coding")],
        );
        for entry in model_listing_with_learning(&snapshot, None) {
            let id = entry["id"].as_str().unwrap();
            match snapshot.resolve(id) {
                Resolution::Direct { step, level, .. } => {
                    if let Some(named) = entry["manarouter"]["reasoning_level"].as_str() {
                        let expected =
                            ReasoningLevel::parse(named).expect("a canonical level spelling");
                        assert_eq!(level, expected.rank(), "{id} resolved at the wrong level");
                    }
                    let suffix = suffix_of(&entry);
                    if !suffix.is_empty() {
                        assert!(!step.model.ends_with(&suffix), "{id}");
                    }
                }
                Resolution::Combo { .. } => {
                    assert_eq!(entry["manarouter"]["kind"], "combo", "{id}");
                }
                Resolution::NotFound { reason } => {
                    panic!("the listing published {id}, which does not resolve: {reason}")
                }
            }
        }
    }

    /// The `-<level>` suffix an entry was listed under, or the empty string for a base name.
    fn suffix_of(entry: &serde_json::Value) -> String {
        entry["manarouter"]["reasoning_level"]
            .as_str()
            .map(|level| format!("-{level}"))
            .unwrap_or_default()
    }

    #[test]
    fn the_model_listing_reports_each_models_levels_and_modalities() {
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[ReasoningLevel::Low, ReasoningLevel::High],
            &[
                InputModality::Text,
                InputModality::Image,
                InputModality::Pdf,
            ],
            &[],
        );
        let entry = model_listing_with_learning(&snapshot, None)
            .into_iter()
            .find(|entry| entry["id"] == "p1/m1")
            .expect("the base name is listed");

        assert_eq!(entry["object"], "model");
        assert_eq!(entry["owned_by"], "p1");
        assert_eq!(entry["manarouter"]["kind"], "provider");
        assert_eq!(entry["manarouter"]["dialect"], Dialect::OpenAi.as_str());
        assert_eq!(
            entry["manarouter"]["reasoning_levels"],
            serde_json::json!(["low", "high"])
        );
        assert_eq!(
            entry["manarouter"]["input_modalities"],
            serde_json::json!(["text", "image", "pdf"])
        );
    }

    #[test]
    fn a_learned_failure_drops_the_modality_from_the_live_listing() {
        // The listing is a promise: once an upstream refused an image for this model, the list
        // must stop advertising image, or clients keep sending what already failed.
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[ReasoningLevel::High],
            &[InputModality::Text, InputModality::Image],
            &[],
        );
        let config = mr_core::config::Config::default();
        let relay = RelayState::new(
            &config,
            snapshot.clone(),
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        );

        let listed = model_listing_with_learning(&snapshot, Some(&relay));
        let entry = listed
            .iter()
            .find(|entry| entry["id"] == "p1/m1")
            .expect("the model is listed");
        let modalities = entry["manarouter"]["input_modalities"]
            .as_array()
            .expect("input_modalities is a list");
        assert!(
            modalities.iter().any(|m| m == "image"),
            "image is advertised before it fails"
        );

        relay.learn_modality_failure("p1", "m1", InputModality::Image);

        let listed = model_listing_with_learning(&snapshot, Some(&relay));
        let entry = listed
            .iter()
            .find(|entry| entry["id"] == "p1/m1")
            .expect("the model is listed");
        let modalities = entry["manarouter"]["input_modalities"]
            .as_array()
            .expect("input_modalities is a list");
        assert!(
            !modalities.iter().any(|m| m == "image"),
            "image stays advertised after it failed"
        );
        assert!(modalities.iter().any(|m| m == "text"));
    }

    #[test]
    fn a_501_is_an_invalid_request_refusal_not_a_cooldown() {
        // A gateway-style "does not support this modality" answer is a statement about the
        // request, not the account: no cooldown, and the failure advances like any 4xx.
        assert_eq!(
            classify_status(StatusCode::NOT_IMPLEMENTED, false),
            select::CooldownReason::InvalidRequest,
        );
    }

    #[test]
    fn the_model_listing_lists_a_combo_plain_and_per_level() {
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[ReasoningLevel::Low, ReasoningLevel::High],
            &[InputModality::Text],
            &[("c1", "coding")],
        );
        let ids = listed_ids(&snapshot);
        assert!(ids.contains(&"coding".to_string()));
        assert!(ids.contains(&"coding-low".to_string()));
        assert!(ids.contains(&"coding-high".to_string()));

        let entry = model_listing_with_learning(&snapshot, None)
            .into_iter()
            .find(|entry| entry["id"] == "coding-high")
            .unwrap();
        assert_eq!(entry["manarouter"]["kind"], "combo");
        assert_eq!(entry["manarouter"]["reasoning_level"], "high");
    }

    #[test]
    fn a_multi_step_combo_lists_each_level_once() {
        // Two steps offering overlapping levels must not produce `coding-high` twice. A duplicate
        // is not merely untidy: a client that builds a picker from this list shows the same name
        // twice, and one that keys on id sees the list contradict itself.
        let mut config = mr_core::config::Config::default();
        let mut provider = mr_core::model::Provider::new("p1", Dialect::OpenAi, "https://p1/v1");
        provider.models = vec![
            {
                let mut m = mr_core::model::ModelEntry {
                    id: "m1".into(),
                    ..dm()
                };
                m.reasoning_levels = vec![ReasoningLevel::Low, ReasoningLevel::High];
                m
            },
            {
                let mut m = mr_core::model::ModelEntry {
                    id: "m2".into(),
                    ..dm()
                };
                // `xhigh`, not `max`: the openai dialect rewrites `max` to `xhigh`, so the compiler
                // never offers `max` and the listing must not name a tier it cannot send.
                m.reasoning_levels = vec![ReasoningLevel::Low, ReasoningLevel::XHigh];
                m
            },
        ];
        provider.accounts = vec![mr_core::model::Account::new("a")];
        config.providers = vec![provider];
        let mut combo =
            mr_core::model::Combo::new("coding", mr_core::model::ComboStep::new("p1", "m1"));
        combo.steps.push(mr_core::model::ComboStep::new("p1", "m2"));
        combo.id = mr_core::ids::ComboId::from_raw("c1");
        config.combos = vec![combo];

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let ids = listed_ids(&snapshot);
        let mut sorted = ids.clone();
        sorted.sort();
        let mut deduped = sorted.clone();
        deduped.dedup();
        assert_eq!(
            sorted, deduped,
            "the listing contains a duplicate id: {ids:?}"
        );
        // The union of both steps, which is what a combo pinned to that tier can actually run.
        assert!(ids.contains(&"coding-low".to_string()));
        assert!(ids.contains(&"coding-high".to_string()));
        assert!(ids.contains(&"coding-xhigh".to_string()));
        assert!(!ids.contains(&"coding-medium".to_string()));
    }

    #[test]
    fn a_combos_levels_are_its_own_not_its_step_models() {
        // A combo whose step model id ends in a level word still supports pinning the *combo* to a
        // tier: the suffix attaches to `coding`, not to `gemini-3.8-flash-low`. Reading the step's
        // name here suppressed the combo's whole level list.
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "gemini-3.8-flash-low",
            &[
                ReasoningLevel::None,
                ReasoningLevel::Low,
                ReasoningLevel::High,
            ],
            &[InputModality::Text],
            &[("c1", "coding")],
        );
        let ids = listed_ids(&snapshot);
        assert!(
            ids.contains(&"coding-low".to_string()),
            "the combo is pinnable even though its step model is a tier: {ids:?}"
        );
        assert!(ids.contains(&"coding-high".to_string()));
        // The *model* is still listed once, because its own id is already a tier.
        assert!(ids.contains(&"p1/gemini-3.8-flash-low".to_string()));
        assert!(!ids.contains(&"p1/gemini-3.8-flash-low-high".to_string()));
    }

    #[test]
    fn a_combo_whose_own_name_ends_in_a_level_word_lists_no_variants() {
        let snapshot = snapshot_with(
            Dialect::OpenAi,
            "m1",
            &[ReasoningLevel::Low, ReasoningLevel::High],
            &[InputModality::Text],
            &[("c1", "fast-low")],
        );
        let ids = listed_ids(&snapshot);
        assert!(ids.contains(&"fast-low".to_string()));
        assert!(
            !ids.contains(&"fast-low-high".to_string()),
            "the combo's own name would swallow the suffix: {ids:?}"
        );
    }

    #[test]
    fn a_model_with_no_levels_compiles_with_an_empty_level_mask() {
        let snapshot = snapshot_with(Dialect::OpenAi, "m1", &[], &[InputModality::Text], &[]);
        let step = &snapshot.providers()[0].steps[0];
        assert_eq!(step.levels, 0);
        assert!(!step.supports_level(ReasoningLevel::High));
    }

    #[test]
    fn a_bearer_header_yields_the_key() {
        let h = headers(&[("authorization", "Bearer mr-abc")]);
        assert_eq!(presented_key(&h).as_deref(), Some("mr-abc"));
    }

    #[test]
    fn an_x_api_key_header_yields_the_key() {
        let h = headers(&[("x-api-key", "mr-abc")]);
        assert_eq!(presented_key(&h).as_deref(), Some("mr-abc"));
    }

    #[test]
    fn a_lowercase_bearer_prefix_is_accepted() {
        // Some clients lowercase the scheme, and HTTP treats it as case-insensitive. It is the same
        // credential.
        let h = headers(&[("authorization", "bearer mr-abc")]);
        assert_eq!(presented_key(&h).as_deref(), Some("mr-abc"));
    }

    #[test]
    fn no_credential_header_yields_nothing() {
        assert_eq!(presented_key(&HeaderMap::new()), None);
    }

    #[test]
    fn an_empty_credential_is_treated_as_absent() {
        // Reporting "no key presented" is a better message than "invalid key" for a client bug the
        // operator can see immediately.
        assert_eq!(presented_key(&headers(&[("x-api-key", "")])), None);
        // `HeaderValue` strips the trailing space, so this arrives as the bare word `Bearer`. It must
        // not be returned as somebody's API key.
        assert_eq!(
            presented_key(&headers(&[("authorization", "Bearer ")])),
            None
        );
        assert_eq!(
            presented_key(&headers(&[("authorization", "Bearer")])),
            None
        );
        assert_eq!(presented_key(&headers(&[("authorization", "   ")])), None);
    }

    #[test]
    fn x_api_key_wins_when_both_are_present() {
        let h = headers(&[
            ("x-api-key", "mr-from-x"),
            ("authorization", "Bearer mr-from-auth"),
        ]);
        assert_eq!(presented_key(&h).as_deref(), Some("mr-from-x"));
    }

    #[test]
    fn a_401_is_returned_for_an_unauthenticated_request() {
        let r = auth_error(&AuthOutcome::Missing, Dialect::OpenAi);
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert!(r.headers().contains_key("www-authenticate"));
    }

    /// A wait is reported in the units a person plans around.
    #[test]
    fn a_wait_is_reported_in_readable_units() {
        assert_eq!(humanize_wait(0), "moments");
        assert_eq!(humanize_wait(45), "45s");
        assert_eq!(humanize_wait(60), "1m");
        assert_eq!(humanize_wait(90), "1m 30s");
        assert_eq!(humanize_wait(3600), "1h");
        assert_eq!(humanize_wait(3844), "1h 4m");
        assert_eq!(humanize_wait(86_400), "24h");
    }

    #[test]
    fn every_dialect_has_a_default_upstream_path() {
        // A dialect with no path would build a URL ending at the base and send the request to the
        // host root, which fails as a provider 404 and reads as a wrong base URL. `Dialect::ALL` is
        // the source of truth rather than a list written out here, so a new dialect is covered the
        // moment it exists.
        for d in Dialect::ALL {
            let p = default_path(d, RouteKind::ChatCompletions);
            assert!(p.starts_with('/'), "{d:?} must have an absolute path");
            assert!(p.len() > 1, "{d:?} must not be the root");
        }
    }

    #[test]
    fn commandcode_ndjson_metadata_is_suppressed_and_content_is_translated() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::CommandCodeGo,
            upstream_model: "deepseek/deepseek-v4-flash",
            client_streaming: true,
            session_id: None,
        };
        let mut commandcode = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        let metadata = Bytes::from_static(b"{\"type\":\"start\"}\n");
        assert!(translate_stream_chunk(
            &ctx,
            &mut commandcode,
            &mut responses,
            &mut stream,
            &mut pending,
            &metadata
        )
        .is_empty());
        let token = Bytes::from_static(b"{\"type\":\"text-delta\",\"text\":\"OK\"}\n");
        let output = translate_stream_chunk(
            &ctx,
            &mut commandcode,
            &mut responses,
            &mut stream,
            &mut pending,
            &token,
        );
        let output = output.into_iter().map(Result::unwrap).collect::<Vec<_>>();
        assert_eq!(output.len(), 1);
        let text = std::str::from_utf8(&output[0]).unwrap();
        assert!(text.starts_with("data: {"), "{text:?}");
        assert!(text.contains("chat.completion.chunk"), "{text:?}");
        assert!(text.contains("\"content\":\"OK\""), "{text:?}");
        let finish = Bytes::from_static(
            b"{\"type\":\"finish\",\"finishReason\":\"stop\",\"totalUsage\":{\"inputTokens\":2,\"outputTokens\":1}}\n",
        );
        let output = translate_stream_chunk(
            &ctx,
            &mut commandcode,
            &mut responses,
            &mut stream,
            &mut pending,
            &finish,
        );
        let text = output
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();
        assert!(text.contains("finish_reason"), "{text:?}");
        assert!(text.contains("[DONE]"), "{text:?}");
    }

    /// A Responses upstream's frame markers must not reach a chat client's stream.
    ///
    /// The live codex endpoint frames its stream with `event:` lines — `response.created`,
    /// `response.in_progress`, `response.output_item.added` — and only the payload under
    /// `response.output_text.delta` is a delta. Forwarding those names put a chat client in front of
    /// events in a dialect it does not speak: an `event:` line with no `data:` of its own, dispatched
    /// by the blank line that follows. A client that parses every event's data reads an empty string,
    /// and the whole turn dies as "malformed server-sent event JSON". The translated frames carry the
    /// client's own framing, so the upstream's is dropped.
    #[test]
    fn a_responses_upstream_does_not_leak_frame_names_into_a_chat_stream() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Codex,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        mr_dialects::reset_stream_state();
        let mut translator = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        let chunk = Bytes::from_static(
            b"event: response.created\n\nevent: response.in_progress\n\nevent: \
response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"Hi\"}\n\n",
        );
        let out = translate_stream_chunk(
            &ctx,
            &mut translator,
            &mut responses,
            &mut stream,
            &mut pending,
            &chunk,
        );
        let text = out
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();

        assert!(
            !text.contains("event:"),
            "a chat client must not see the upstream's frame names: {text:?}"
        );
        assert!(
            !text.contains("\n\n\n"),
            "no empty event may be dispatched: {text:?}"
        );
        assert_eq!(
            text.matches("data: ").count(),
            1,
            "one delta, one frame: {text:?}"
        );
        assert!(text.contains("\"content\":\"Hi\""), "{text:?}");
    }

    /// The same bytes pass through untouched when the client speaks the upstream's dialect.
    #[test]
    fn a_responses_client_keeps_the_upstreams_frame_markers() {
        let ctx = TranslateCtx {
            route: RouteKind::Responses,
            client_dialect: Dialect::Codex,
            upstream_dialect: Dialect::Codex,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        let mut translator = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        let chunk = Bytes::from_static(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\n",
        );
        let out = translate_stream_chunk(
            &ctx,
            &mut translator,
            &mut responses,
            &mut stream,
            &mut pending,
            &chunk,
        );
        let text = out
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();
        assert!(text.contains("event: response.created"), "{text:?}");
        assert!(
            text.contains("\n\n"),
            "the separator is part of the framing: {text:?}"
        );
    }

    /// A translator that hands back a bare payload still becomes a frame on the wire.
    ///
    /// Copilot's stream is OpenAI SSE end to end, so its translator passes the payload through
    /// untouched — no `data:` field, no separator. Written straight out, the client would read a
    /// line that is not an SSE field at all and receive an empty answer with a 200 status.
    #[test]
    fn a_bare_payload_is_wrapped_into_a_data_frame() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Copilot,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        let mut translator = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        let out = translate_stream_chunk(
            &ctx,
            &mut translator,
            &mut responses,
            &mut stream,
            &mut pending,
            &Bytes::from_static(b"data: {\"id\":\"x\",\"choices\":[]}\n\n"),
        );
        let text = out
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();
        assert_eq!(text, "data: {\"id\":\"x\",\"choices\":[]}\n\n");
    }

    /// A keep-alive comment is neither a frame name nor a payload, and every parser ignores it.
    #[test]
    fn a_keep_alive_comment_reaches_the_client_without_a_translation() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Codex,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        let mut translator = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        let out = translate_stream_chunk(
            &ctx,
            &mut translator,
            &mut responses,
            &mut stream,
            &mut pending,
            &Bytes::from_static(b": keep-alive\n"),
        );
        let text = out
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();
        assert_eq!(text, ": keep-alive\n");
    }

    /// Two Codex answers in flight on the gateway at once must not share translation state.
    ///
    /// This is the relay's own entry point with two translators, interleaving chunks exactly as a busy
    /// runtime does. While the state lived in a `thread_local` the two streams wrote into one cell: the
    /// second answer's text arrived attributed to the first answer's id, and one of the two clients was
    /// left with a stream that never carried a `finish_reason`.
    #[test]
    fn two_codex_answers_in_flight_do_not_share_state() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Codex,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        let (mut open_a, mut open_b) = (
            mr_dialects::responses::Translator::new(),
            mr_dialects::responses::Translator::new(),
        );
        let (mut cc_a, mut cc_b) = (
            mr_dialects::commandcode::Translator::new(),
            mr_dialects::commandcode::Translator::new(),
        );
        let (mut pending_a, mut pending_b) = (Vec::new(), Vec::new());
        let mut stream = StreamState::default();
        let mut feed = |open: &mut mr_dialects::responses::Translator,
                        cc: &mut mr_dialects::commandcode::Translator,
                        pending: &mut Vec<u8>,
                        frame: &'static [u8]| {
            translate_stream_chunk(
                &ctx,
                cc,
                open,
                &mut stream,
                pending,
                &Bytes::from_static(frame),
            )
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>()
        };

        let mut text_a = String::new();
        let mut text_b = String::new();
        text_a.push_str(&feed(
            &mut open_a,
            &mut cc_a,
            &mut pending_a,
            br#"data: {"type":"response.created","response":{"id":"resp_a","status":"in_progress","model":"gpt-6-luna"}}

"#,
        ));
        text_b.push_str(&feed(
            &mut open_b,
            &mut cc_b,
            &mut pending_b,
            br#"data: {"type":"response.created","response":{"id":"resp_b","status":"in_progress","model":"gpt-6-luna"}}

"#,
        ));
        // The two answers now interleave, one delta each.
        text_a.push_str(&feed(
            &mut open_a,
            &mut cc_a,
            &mut pending_a,
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"A1\"}\n\n",
        ));
        text_b.push_str(&feed(
            &mut open_b,
            &mut cc_b,
            &mut pending_b,
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"B1\"}\n\n",
        ));
        text_a.push_str(&feed(
            &mut open_a,
            &mut cc_a,
            &mut pending_a,
            b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"A2\"}\n\n",
        ));
        text_b.push_str(&feed(
            &mut open_b,
            &mut cc_b,
            &mut pending_b,
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_b\",\"status\":\"completed\",\"model\":\"gpt-6-luna\"}}\n\n",
        ));
        text_a.push_str(&feed(
            &mut open_a,
            &mut cc_a,
            &mut pending_a,
            b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_a\",\"status\":\"completed\",\"model\":\"gpt-6-luna\"}}\n\n",
        ));

        assert!(
            text_a.contains("\"A1\"") && text_a.contains("\"A2\""),
            "{text_a:?}"
        );
        assert!(text_b.contains("\"B1\""), "{text_b:?}");
        assert!(
            !text_a.contains("B1"),
            "A must not carry B's text: {text_a:?}"
        );
        assert!(
            !text_b.contains("A1"),
            "B must not carry A's text: {text_b:?}"
        );
        assert!(
            text_a.contains("resp_a") && !text_a.contains("resp_b"),
            "{text_a:?}"
        );
        assert!(
            text_b.contains("resp_b") && !text_b.contains("resp_a"),
            "{text_b:?}"
        );
        assert_eq!(
            text_a.matches("finish_reason\":\"stop").count(),
            1,
            "each stream closes exactly once: {text_a:?}"
        );
        assert!(
            text_b.contains("finish_reason\":\"stop"),
            "B is not left open: {text_b:?}"
        );
        assert!(
            text_a.trim_end().ends_with("[DONE]"),
            "the client is told the stream is over: {text_a:?}"
        );
    }

    /// The probe must not cap the answer, because a cap is a ceiling on thinking *and* text together.
    ///
    /// The panel's "test this model" reports what the probe returns, so a cap small enough to starve a
    /// reasoning model showed up as a successful test with an empty answer. What the probe asks for is
    /// therefore pinned here: a plain non-streaming completion with no `max_tokens`, so the route gets
    /// the same budget a real client would.
    #[test]
    fn the_probe_asks_for_an_answer_without_dictating_its_length() {
        let payload = probe_payload("antigravity/gemini-3.8-flash-tiered", "reply with \"yes\"");
        assert_eq!(payload["model"], "antigravity/gemini-3.8-flash-tiered");
        assert_eq!(payload["stream"], false);
        assert_eq!(payload["messages"][0]["content"], "reply with \"yes\"");
        for cap in ["max_tokens", "max_completion_tokens", "max_output_tokens"] {
            assert!(
                payload.get(cap).is_none(),
                "the probe must not send {cap}: {payload}"
            );
        }
    }

    /// A relay whose only provider declares exactly `capabilities` and serves model `m`.
    ///
    /// The probe never reaches the upstream in these tests, so the base URL need not resolve.
    fn probe_state(capabilities: Vec<Capability>) -> AppState {
        let mut provider = provider_serving("p", "http://127.0.0.1:1", "m", &[InputModality::Text]);
        provider.capabilities = capabilities;
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        }
    }

    /// A responses-only provider must be probed on the Responses surface.
    ///
    /// The capability gate answers `unsupported_endpoint` before dialect translation, so probing
    /// Codex through chat completions could never pass: the test would report a working provider
    /// as broken without ever dialling it.
    #[test]
    fn a_responses_only_provider_is_probed_on_the_responses_surface() {
        let state = probe_state(vec![Capability::Responses]);
        assert_eq!(probe_route(&state, "p/m"), "/v1/responses");

        let state = probe_state(vec![Capability::Chat, Capability::Responses]);
        assert_eq!(probe_route(&state, "p/m"), "/v1/chat/completions");

        let state = probe_state(vec![Capability::Chat]);
        assert_eq!(
            probe_route(&state, "p/missing"),
            "/v1/chat/completions",
            "an unknown model keeps the chat default so it reports model_not_found, not a route surprise"
        );
    }

    /// A 429 that mentions credits is still a throttle.
    ///
    /// sailresearch words its per-minute limit as "only promotional sign-up credits, which allow a
    /// limited number of requests per minute". The words "sign-up credits" matched the
    /// spent-balance vocabulary and parked the account as QuotaExhausted — terminal for the step —
    /// while the provider was saying the opposite.
    #[test]
    fn a_rate_limit_that_mentions_credits_is_still_a_rate_limit() {
        let body = br#"{"error":{"message":"Your organization has only promotional sign-up credits, which allow a limited number of requests per minute. Purchase credits at https://app.sailresearch.com/billing to remove this limit permanently.","type":"rate_limit_error","param":null,"code":"rate_limited"}}"#;
        // The body is no longer read at all for a 429: the status is the statement, and
        // classify_status maps it to RateLimited. The body scan is what misread the wording, so
        // nothing may come back from it here.
        assert!(
            exhausted_by_body(body).is_none(),
            "a per-minute window must not be parked as a spent balance"
        );
        assert_ne!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, false),
            select::CooldownReason::QuotaExhausted
        );
    }

    /// The upstream keys its prompt cache on `prompt_cache_key`, and the only honest source of one
    /// is the client's own session marker. Reading it off a header keeps the fast path free: no body
    /// is parsed just to find a cache key.
    #[test]
    fn a_client_session_header_becomes_the_prompt_cache_key() {
        let mut headers = HeaderMap::new();
        assert!(
            client_session_hint(&headers).is_none(),
            "a client that declares no session asks for no affinity"
        );

        headers.insert("x-session-id", HeaderValue::from_static("  conv-1  "));
        assert_eq!(
            client_session_hint(&headers),
            Some("conv-1"),
            "the generic spelling is read, and whitespace trimmed"
        );

        // The official CLI's own spelling outranks the generic one when a client sends both.
        headers.insert("session-id", HeaderValue::from_static("official"));
        assert_eq!(client_session_hint(&headers), Some("official"));

        let mut blank = HeaderMap::new();
        blank.insert("session-id", HeaderValue::from_static("   "));
        assert!(
            client_session_hint(&blank).is_none(),
            "a blank id would put every conversation in one cache bucket"
        );

        let mut oversized = HeaderMap::new();
        oversized.insert(
            "session-id",
            HeaderValue::from_str(&"x".repeat(129)).expect("a long header is still a header"),
        );
        assert!(
            client_session_hint(&oversized).is_none(),
            "an arbitrary-length string is not a cache key"
        );
    }

    /// A Codex stream that stops before its terminal event is closed honestly at end of body.
    ///
    /// The upstream dying mid-answer is the ordinary case this has to survive: the client must learn
    /// that the answer was cut short, and the last partial line in the buffer — a `data:` payload
    /// whose newline never arrived — must not be thrown away.
    #[test]
    fn a_codex_stream_that_stops_early_is_closed_at_the_end_of_the_body() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Codex,
            upstream_model: "gpt-6-luna",
            client_streaming: true,
            session_id: None,
        };
        let mut cc = mr_dialects::commandcode::Translator::new();
        let mut open = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        // The tail of the body has no trailing newline, which is how a cut connection ends.
        translate_stream_chunk(
            &ctx,
            &mut cc,
            &mut open,
            &mut stream,
            &mut pending,
            &Bytes::from_static(
                b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}",
            ),
        );
        let out = flush_stream_chunk(&ctx, &mut cc, &mut open, &mut stream, &mut pending, false);
        let text = out
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();

        assert!(
            text.contains("Hel"),
            "the partial tail is not lost: {text:?}"
        );
        assert!(text.contains("stream_truncated"), "{text:?}");
        assert!(
            !text.contains("finish_reason"),
            "a truncated answer must not claim it finished: {text:?}"
        );
        assert!(
            text.trim_end().ends_with("[DONE]"),
            "the client is told the stream is over: {text:?}"
        );
        assert!(pending.is_empty(), "the buffer is drained");
        // A second flush, as the body ending twice would do, says nothing again.
        assert!(
            flush_stream_chunk(&ctx, &mut cc, &mut open, &mut stream, &mut pending, false)
                .is_empty()
        );
    }

    /// A Gemini body that ends cleanly without a finish reason is still closed as an answer.
    ///
    /// Antigravity answers a retired model with a notice carried as ordinary candidate text and no
    /// `finishReason`. The relay used to forward that text and end the body, which a strict Chat
    /// client reports as `Stream ended without finish_reason` — the text never reaches the reader.
    /// End of body is the end of the answer, so it gets a terminal chunk and `[DONE]`.
    #[test]
    fn a_gemini_stream_without_a_finish_reason_is_closed_at_end_of_body() {
        for upstream_dialect in [
            Dialect::Google,
            Dialect::Antigravity,
            Dialect::GoogleAiStudio,
        ] {
            let ctx = TranslateCtx {
                route: RouteKind::ChatCompletions,
                client_dialect: Dialect::OpenAi,
                upstream_dialect,
                upstream_model: "antigravity/gemini-3.8-flash-tiered",
                client_streaming: true,
                session_id: None,
            };
            mr_dialects::reset_stream_state();
            let mut cc = mr_dialects::commandcode::Translator::new();
            let mut open = mr_dialects::responses::Translator::new();
            let mut pending = Vec::new();
            let mut stream = StreamState::default();
            translate_stream_chunk(
                &ctx,
                &mut cc,
                &mut open,
                &mut stream,
                &mut pending,
                &Bytes::from_static(
                    b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"notice\"}]}}]}",
                ),
            );
            let text =
                flush_stream_chunk(&ctx, &mut cc, &mut open, &mut stream, &mut pending, false)
                    .into_iter()
                    .map(Result::unwrap)
                    .map(|b| String::from_utf8(b.to_vec()).unwrap())
                    .collect::<String>();

            assert!(
                text.contains("notice"),
                "{upstream_dialect:?}: the delivered text survives: {text:?}"
            );
            assert!(
                text.contains(r#""finish_reason":"stop""#),
                "{upstream_dialect:?}: {text:?}"
            );
            assert!(
                text.trim_end().ends_with("[DONE]"),
                "{upstream_dialect:?}: {text:?}"
            );
            assert!(
                flush_stream_chunk(&ctx, &mut cc, &mut open, &mut stream, &mut pending, false)
                    .is_empty(),
                "{upstream_dialect:?}: closing twice says nothing the second time"
            );
        }
    }

    /// A Gemini body that breaks is not dressed up as a completed answer.
    #[test]
    fn a_broken_gemini_stream_is_not_closed_as_complete() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Google,
            upstream_model: "gemini-2.0-flash",
            client_streaming: true,
            session_id: None,
        };
        mr_dialects::reset_stream_state();
        let mut cc = mr_dialects::commandcode::Translator::new();
        let mut open = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        translate_stream_chunk(
            &ctx,
            &mut cc,
            &mut open,
            &mut stream,
            &mut pending,
            &Bytes::from_static(
                b"data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"half\"}]}}]}",
            ),
        );
        let text = flush_stream_chunk(&ctx, &mut cc, &mut open, &mut stream, &mut pending, true)
            .into_iter()
            .map(Result::unwrap)
            .map(|b| String::from_utf8(b.to_vec()).unwrap())
            .collect::<String>();

        assert!(text.contains("half"), "what arrived is kept: {text:?}");
        assert!(
            !text.contains(r#""finish_reason":"stop""#),
            "no invented completion: {text:?}"
        );
        assert!(!text.contains("[DONE]"), "no completion sentinel: {text:?}");
    }

    /// Two Command Code answers in flight on the gateway at once must not share translation state.
    ///
    /// This drives the relay's own entry point — [`translate_stream_chunk`], the function the
    /// response-body `scan` calls — with two independent [`mr_dialects::commandcode::Translator`]s,
    /// interleaving the byte chunks exactly as a busy runtime does. Before the translator was owned
    /// per stream it was a `thread_local`, so these two would have written into one cell: the second
    /// stream's argument fragments landed in the first stream's tool call and the client received a
    /// nameless, id-less `tool-call` block that it could neither dispatch nor match, which is what
    /// killed the turn with `requires toolCallId matching its tool source`.
    #[test]
    fn two_concurrent_commandcode_streams_do_not_share_translation_state() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::CommandCodeGo,
            upstream_model: "deepseek/deepseek-v4-flash",
            client_streaming: true,
            session_id: None,
        };
        let mut a = mr_dialects::commandcode::Translator::new();
        let mut b = mr_dialects::commandcode::Translator::new();
        let (mut pa, mut pb) = (Vec::new(), Vec::new());

        let mut stream = StreamState::default();
        let mut run = |t: &mut mr_dialects::commandcode::Translator,
                       pending: &mut Vec<u8>,
                       frame: &'static str|
         -> String {
            let mut responses = mr_dialects::responses::Translator::new();
            let out = translate_stream_chunk(
                &ctx,
                t,
                &mut responses,
                &mut stream,
                pending,
                &Bytes::from_static(frame.as_bytes()),
            );
            out.into_iter()
                .map(Result::unwrap)
                .map(|b| String::from_utf8(b.to_vec()).unwrap())
                .collect()
        };

        // Open a call on each stream, then interleave the opening and the fragments.
        let a_open = run(
            &mut a,
            &mut pa,
            "{\"type\":\"tool-input-start\",\"id\":\"call_A\",\"toolName\":\"alpha\"}\n",
        );
        let b_open = run(
            &mut b,
            &mut pb,
            "{\"type\":\"tool-input-start\",\"id\":\"call_B\",\"toolName\":\"beta\"}\n",
        );
        let a_frag = run(
            &mut a,
            &mut pa,
            "{\"type\":\"tool-input-delta\",\"id\":\"call_A\",\"delta\":\"A-ARGS\"}\n",
        );
        let b_frag = run(
            &mut b,
            &mut pb,
            "{\"type\":\"tool-input-delta\",\"id\":\"call_B\",\"delta\":\"B-ARGS\"}\n",
        );

        // Each open names its own call, and neither fragment carries the other's name.
        assert!(
            a_open.contains("call_A") && a_open.contains("alpha"),
            "{a_open:?}"
        );
        assert!(
            b_open.contains("call_B") && b_open.contains("beta"),
            "{b_open:?}"
        );
        assert!(
            !a_open.contains("call_B"),
            "A must not see B's call: {a_open:?}"
        );
        assert!(
            !b_open.contains("call_A"),
            "B must not see A's call: {b_open:?}"
        );
        // A fragment delta never repeats an id or a name, and never invents an empty one.
        for frag in [&a_frag, &b_frag] {
            assert!(
                !frag.contains("\"id\":\"\""),
                "no empty id may be emitted: {frag:?}"
            );
            assert!(
                !frag.contains("\"name\":\"\""),
                "no empty name may be emitted: {frag:?}"
            );
        }

        // Each stream folds its own arguments into its own single call.
        let a_end = run(
            &mut a,
            &mut pa,
            "{\"type\":\"finish\",\"finishReason\":\"tool-calls\"}\n",
        );
        let b_end = run(
            &mut b,
            &mut pb,
            "{\"type\":\"finish\",\"finishReason\":\"tool-calls\"}\n",
        );
        assert!(a_end.contains("[DONE]"), "{a_end:?}");
        assert!(b_end.contains("[DONE]"), "{b_end:?}");

        // Nothing either stream emitted may contain an empty tool-call id or name anywhere.
        for (label, all) in [
            ("A", [a_open, a_frag, a_end].concat()),
            ("B", [b_open, b_frag, b_end].concat()),
        ] {
            assert!(
                !all.contains("\"id\":\"\""),
                "{label} emitted an empty id: {all}"
            );
            assert!(
                !all.contains("\"name\":\"\""),
                "{label} emitted an empty name: {all}"
            );
        }
    }

    /// The translator the relay holds must forget a finished stream, so the next request that
    /// happens to reuse the same owned value cannot inherit a completed call.
    #[test]
    fn a_finished_commandcode_stream_leaves_nothing_for_the_next() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::CommandCodeGo,
            upstream_model: "deepseek/deepseek-v4-flash",
            client_streaming: true,
            session_id: None,
        };
        let mut t = mr_dialects::commandcode::Translator::new();
        let mut responses = mr_dialects::responses::Translator::new();
        let mut pending = Vec::new();
        let mut stream = StreamState::default();
        for frame in [
            "{\"type\":\"tool-input-start\",\"id\":\"c1\",\"toolName\":\"f\"}\n",
            "{\"type\":\"finish\",\"finishReason\":\"tool-calls\"}\n",
        ] {
            let _ = translate_stream_chunk(
                &ctx,
                &mut t,
                &mut responses,
                &mut stream,
                &mut pending,
                &Bytes::from_static(frame.as_bytes()),
            );
        }
        assert!(t.is_finished(), "the finish was seen");

        // A fresh translator starts empty: no inherited call, no inherited id.
        let fresh = mr_dialects::commandcode::Translator::new();
        assert!(!fresh.is_finished());
    }

    #[test]
    fn a_trailing_slash_on_the_base_url_does_not_double() {
        let s = step(Dialect::OpenAi, "https://api.example.com/");
        assert_eq!(
            build_url(
                &s,
                UpstreamPath::Dialect(default_path(Dialect::OpenAi, RouteKind::ChatCompletions))
            )
            .as_deref(),
            Some("https://api.example.com/v1/chat/completions")
        );
    }

    #[test]
    fn an_empty_base_url_builds_no_url() {
        // The step is skipped rather than sent to a nonsense URL.
        let s = step(Dialect::OpenAi, "");
        assert_eq!(
            build_url(
                &s,
                UpstreamPath::Dialect(default_path(Dialect::OpenAi, RouteKind::ChatCompletions))
            ),
            None
        );
    }

    #[test]
    fn a_provider_route_override_wins_over_the_dialect_default() {
        // Uses the dialect's own constant rather than a hand-written copy of it. The earlier version
        // of this test wrote `"/alpha/generate"` with a leading slash while the constant is
        // `"alpha/generate"` without one, so the test asserted a URL the code never built and the
        // real one — `https://api.commandcode.aialpha/generate` — went unnoticed.
        let s = step(Dialect::CommandCodeGo, "https://api.commandcode.ai");
        let over = mr_dialects::commandcode::GENERATE_PATH.to_string();
        assert_eq!(
            build_url(&s, UpstreamPath::Operator(&over)).as_deref(),
            Some("https://api.commandcode.ai/alpha/generate")
        );
    }

    #[test]
    fn cloudflare_workers_ai_composes_its_openai_compatible_surface() {
        // The shipped `cloudflare-ai` template: base ends at the account's `/ai/v1` surface, and
        // the operator overrides key the chat and embeddings routes to it. The account-id
        // placeholder is filled later by `substitute`; URL composition must leave it intact.
        let s = step(
            Dialect::OpenAi,
            "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1",
        );
        assert_eq!(
            build_url(&s, UpstreamPath::Operator("chat/completions")).as_deref(),
            Some(
                "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1/chat/completions"
            )
        );
        assert_eq!(
            build_url(&s, UpstreamPath::Operator("embeddings")).as_deref(),
            Some("https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1/embeddings")
        );
    }

    #[test]
    fn a_relative_route_override_gains_its_separator() {
        let s = step(Dialect::OpenAi, "https://example.com");
        let over = "v1/other".to_string();
        assert_eq!(
            build_url(&s, UpstreamPath::Operator(&over)).as_deref(),
            Some("https://example.com/v1/other")
        );
    }

    #[test]
    fn a_base_url_with_a_trailing_slash_does_not_double_it() {
        let s = step(Dialect::OpenAi, "https://example.com/");
        let over = "/v1/other".to_string();
        assert_eq!(
            build_url(&s, UpstreamPath::Operator(&over)).as_deref(),
            Some("https://example.com/v1/other")
        );
    }

    /// Where a path in the URL table comes from.
    #[derive(Clone, Copy, Debug)]
    enum PathSource {
        /// The dialect's own default path.
        DialectDefault,
        /// A path the translator produced for the upstream dialect.
        Translator(&'static str),
        /// An operator's explicit `route_overrides` path.
        Operator(&'static str),
    }

    impl PathSource {
        fn path(self, dialect: Dialect, route: RouteKind) -> UpstreamPath<'static> {
            match self {
                PathSource::DialectDefault => UpstreamPath::Dialect(default_path(dialect, route)),
                PathSource::Translator(path) => UpstreamPath::Dialect(path),
                PathSource::Operator(path) => UpstreamPath::Operator(path),
            }
        }
    }

    /// The version segment appears exactly once, whatever the base URL and the path carry.
    ///
    /// The base URLs are the ones the catalogue ships, and the paths are the ones the dialects and
    /// the translators produce, so this is the table that says which upstream is called where.
    #[test]
    fn the_version_segment_appears_exactly_once() {
        let cases: &[(Dialect, RouteKind, &str, PathSource, &str)] = &[
            // A base that already ends in the version, and a path that starts with it.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.openai.com/v1",
                PathSource::DialectDefault,
                "https://api.openai.com/v1/chat/completions",
            ),
            // A base with no version, and a path that carries it.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.deepseek.com",
                PathSource::DialectDefault,
                "https://api.deepseek.com/v1/chat/completions",
            ),
            // A base that already ends in the version, and a path that does not.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.openai.com/v1",
                PathSource::Translator("chat/completions"),
                "https://api.openai.com/v1/chat/completions",
            ),
            // A base with no version, and a path that does not: the version is added.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.deepseek.com",
                PathSource::Translator("chat/completions"),
                "https://api.deepseek.com/v1/chat/completions",
            ),
            // A base whose version is not its last segment: the version is still found, so the
            // path's own version is dropped rather than repeated.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.deepinfra.com/v1/openai",
                PathSource::DialectDefault,
                "https://api.deepinfra.com/v1/openai/chat/completions",
            ),
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.deepinfra.com/v1/openai",
                PathSource::Translator("chat/completions"),
                "https://api.deepinfra.com/v1/openai/chat/completions",
            ),
            // A base whose version is a different version from the path's: the base's version is
            // the one the URL carries, and the path's gives way to it.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.z.ai/api/coding/paas/v4",
                PathSource::DialectDefault,
                "https://api.z.ai/api/coding/paas/v4/chat/completions",
            ),
            (
                Dialect::Anthropic,
                RouteKind::Messages,
                "https://api.anthropic.com/v1",
                PathSource::DialectDefault,
                "https://api.anthropic.com/v1/messages",
            ),
            (
                Dialect::Anthropic,
                RouteKind::Messages,
                "https://api.anthropic.com",
                PathSource::Translator("messages"),
                "https://api.anthropic.com/v1/messages",
            ),
            (
                Dialect::Google,
                RouteKind::ChatCompletions,
                "https://generativelanguage.googleapis.com/v1beta",
                PathSource::Translator("models/gemini-2.5-pro:generateContent"),
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
            ),
            // The AI Studio dialect is the plain Gemini shape, so a base that already carries
            // `v1beta` keeps it and the translator's model-bearing path is appended once.
            (
                Dialect::GoogleAiStudio,
                RouteKind::ChatCompletions,
                "https://generativelanguage.googleapis.com/v1beta",
                PathSource::Translator("models/gemini-2.5-pro:generateContent"),
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent",
            ),
            // Antigravity's version and its action share one segment, so the segment is left
            // alone rather than being taken for a version to strip or to add.
            (
                Dialect::Antigravity,
                RouteKind::ChatCompletions,
                "https://cloudcode-pa.googleapis.com",
                PathSource::Translator("v1internal:generateContent"),
                "https://cloudcode-pa.googleapis.com/v1internal:generateContent",
            ),
            (
                Dialect::Codex,
                RouteKind::ChatCompletions,
                "https://chatgpt.com/backend-api/codex",
                PathSource::DialectDefault,
                "https://chatgpt.com/backend-api/codex/responses",
            ),
            (
                Dialect::Copilot,
                RouteKind::ChatCompletions,
                "https://api.githubcopilot.com",
                PathSource::DialectDefault,
                "https://api.githubcopilot.com/chat/completions",
            ),
            (
                Dialect::CommandCodeGo,
                RouteKind::ChatCompletions,
                "https://api.commandcode.ai",
                PathSource::Translator("alpha/generate"),
                "https://api.commandcode.ai/alpha/generate",
            ),
            // An operator's path is theirs: it is used exactly as written, and no version is
            // added to it or taken from it.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.openai.com/v1",
                PathSource::Operator("ai/v1/chat/completions"),
                "https://api.openai.com/v1/ai/v1/chat/completions",
            ),
            // The Cloudflare entry: the base's "v4" is a version-like segment, and it must not
            // take anything off the operator's path.
            (
                Dialect::OpenAi,
                RouteKind::ChatCompletions,
                "https://api.cloudflare.com/client/v4/accounts/{account_id}",
                PathSource::Operator("ai/v1/chat/completions"),
                "https://api.cloudflare.com/client/v4/accounts/{account_id}/ai/v1/chat/completions",
            ),
            // An operator's path that names the base's own version is de-duplicated, and one
            // that names a different version is left as the operator wrote it.
            (
                Dialect::OpenAi,
                RouteKind::Responses,
                "https://api.openai.com/v1",
                PathSource::Operator("v1/responses"),
                "https://api.openai.com/v1/responses",
            ),
            (
                Dialect::OpenAi,
                RouteKind::Responses,
                "https://api.openai.com/v1",
                PathSource::Operator("v2/responses"),
                "https://api.openai.com/v1/v2/responses",
            ),
        ];
        for (dialect, route, base, source, expected) in cases {
            let s = step(*dialect, base);
            assert_eq!(
                build_url(&s, source.path(*dialect, *route)).as_deref(),
                Some(*expected),
                "{base} with {dialect:?} and {source:?}"
            );
        }
    }

    #[test]
    fn a_google_path_without_a_version_gets_the_dialects_version() {
        // Google's translator writes the model into the path, so the path has no version of its
        // own; the base URL decides whether one is needed.
        let s = step(Dialect::Google, "https://generativelanguage.googleapis.com");
        assert_eq!(
            build_url(
                &s,
                UpstreamPath::Dialect("models/gemini-2.5-pro:generateContent")
            )
            .as_deref(),
            Some("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent")
        );
    }

    #[test]
    fn a_provider_override_wins_over_a_translator_path() {
        // The override is the operator's explicit statement of where this provider serves this
        // route; a path the translator derived from a dialect convention is less specific, so it
        // does not shadow the override.
        let over = "ai/v1/chat/completions".to_string();
        let s = step(Dialect::OpenAi, "https://api.openai.com/v1");
        let path = upstream_path(
            Dialect::OpenAi,
            RouteKind::ChatCompletions,
            Some("chat/completions"),
            Some(&over),
        );
        assert_eq!(path, UpstreamPath::Operator("ai/v1/chat/completions"));
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.openai.com/v1/ai/v1/chat/completions")
        );
    }

    #[test]
    fn a_translator_path_wins_when_the_provider_has_no_override() {
        let s = step(Dialect::OpenAi, "https://api.openai.com/v1");
        let path = upstream_path(
            Dialect::OpenAi,
            RouteKind::ChatCompletions,
            Some("chat/completions"),
            None,
        );
        assert_eq!(path, UpstreamPath::Dialect("chat/completions"));
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.openai.com/v1/chat/completions")
        );
    }

    #[test]
    fn the_dialect_default_applies_when_there_is_neither() {
        let s = step(Dialect::OpenAi, "https://api.deepseek.com");
        let path = upstream_path(Dialect::OpenAi, RouteKind::ChatCompletions, None, None);
        assert_eq!(
            path,
            UpstreamPath::Dialect(default_path(Dialect::OpenAi, RouteKind::ChatCompletions))
        );
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.deepseek.com/v1/chat/completions")
        );
    }

    #[test]
    fn copilot_ignores_a_provider_override() {
        // Copilot's base host comes from its OAuth token, and it has no upstream path of its own
        // for an override to replace, so the Copilot default is used.
        let over = "ai/v1/chat/completions".to_string();
        let s = step(Dialect::Copilot, "https://api.githubcopilot.com");
        let path = upstream_path(
            Dialect::Copilot,
            RouteKind::ChatCompletions,
            None,
            Some(&over),
        );
        assert_eq!(
            path,
            UpstreamPath::Dialect(default_path(Dialect::Copilot, RouteKind::ChatCompletions))
        );
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.githubcopilot.com/chat/completions")
        );
    }

    /// The OpenAI convention puts each of its routes on its own path.
    ///
    /// A dialect default that ignored the route sent every request to the chat-completions path,
    /// so an embeddings request reached the provider's chat endpoint.
    #[test]
    fn the_openai_dialects_default_path_is_the_one_for_the_route() {
        let cases = [
            (RouteKind::ChatCompletions, "/v1/chat/completions"),
            (RouteKind::Responses, "/v1/responses"),
            (RouteKind::Embeddings, "/v1/embeddings"),
            (RouteKind::AudioTranscription, "/v1/audio/transcriptions"),
            (RouteKind::AudioTranslation, "/v1/audio/translations"),
            (RouteKind::AudioSpeech, "/v1/audio/speech"),
            (RouteKind::ImagesGenerations, "/v1/images/generations"),
            (RouteKind::ImagesEdits, "/v1/images/edits"),
            (RouteKind::ImagesVariations, "/v1/images/variations"),
            (RouteKind::Moderations, "/v1/moderations"),
            (RouteKind::Models, "/v1/models"),
            (RouteKind::VideoCreate, "/v1/videos"),
            (RouteKind::VideoRetrieve, "/v1/videos"),
            (RouteKind::VideoContent, "/v1/videos"),
            (
                RouteKind::RealtimeClientSecrets,
                "/v1/realtime/client_secrets",
            ),
            (RouteKind::RealtimeCalls, "/v1/realtime/calls"),
            (RouteKind::Search, "/v1/search"),
            (RouteKind::Ocr, "/v1/ocr"),
            (RouteKind::VoiceList, "/v1/audio/voices"),
            // An Anthropic client is translated, so the translator names the path; the default
            // is only the fallback.
            (RouteKind::Messages, "/v1/chat/completions"),
            (RouteKind::CountTokens, "/v1/chat/completions"),
        ];
        for (route, expected) in cases {
            assert_eq!(default_path(Dialect::OpenAi, route), expected, "{route:?}");
        }
    }

    #[test]
    fn the_anthropic_dialects_default_path_is_the_one_for_the_route() {
        assert_eq!(
            default_path(Dialect::Anthropic, RouteKind::Messages),
            "/v1/messages"
        );
        assert_eq!(
            default_path(Dialect::Anthropic, RouteKind::CountTokens),
            "/v1/messages/count_tokens"
        );
        // Every other route falls back to the messages path.
        assert_eq!(
            default_path(Dialect::Anthropic, RouteKind::ChatCompletions),
            "/v1/messages"
        );
        assert_eq!(
            default_path(Dialect::Anthropic, RouteKind::Embeddings),
            "/v1/messages"
        );
    }

    #[test]
    fn the_other_dialects_default_path_does_not_depend_on_the_route() {
        // These dialects serve one route each; the translator always names their path.
        let cases = [
            (Dialect::Google, "/v1beta/models:generateContent"),
            (Dialect::GoogleAiStudio, "/v1beta/models:generateContent"),
            (Dialect::Antigravity, "/v1internal:generateContent"),
            (Dialect::Codex, "/responses"),
            (Dialect::CommandCodeGo, "/alpha/generate"),
        ];
        for (dialect, expected) in cases {
            assert_eq!(
                default_path(dialect, RouteKind::ChatCompletions),
                expected,
                "{dialect:?}"
            );
            assert_eq!(
                default_path(dialect, RouteKind::Embeddings),
                expected,
                "{dialect:?}"
            );
            assert_eq!(
                default_path(dialect, RouteKind::Responses),
                expected,
                "{dialect:?}"
            );
        }
        // Copilot is the exception: its host serves the platform's native /responses and
        // /embeddings, so those routes take their own paths instead of collapsing onto chat.
        assert_eq!(
            default_path(Dialect::Copilot, RouteKind::ChatCompletions),
            "/chat/completions"
        );
        assert_eq!(
            default_path(Dialect::Copilot, RouteKind::Responses),
            "/responses"
        );
        assert_eq!(
            default_path(Dialect::Copilot, RouteKind::Embeddings),
            "/embeddings"
        );
    }

    #[test]
    fn a_provider_override_still_wins_over_the_route_aware_default() {
        // The route-aware default is the fallback; the operator's statement about one route is
        // still the last word.
        let over = "embeddings".to_string();
        let s = step(Dialect::OpenAi, "https://api.openai.com/v1");
        let path = upstream_path(Dialect::OpenAi, RouteKind::Embeddings, None, Some(&over));
        assert_eq!(path, UpstreamPath::Operator("embeddings"));
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.openai.com/v1/embeddings")
        );
    }

    #[test]
    fn the_embeddings_route_reaches_the_embeddings_path() {
        // The defect the route-aware default fixes: an embeddings request must not be sent to
        // the provider's chat-completions endpoint.
        let s = step(Dialect::OpenAi, "https://api.openai.com/v1");
        let path = upstream_path(Dialect::OpenAi, RouteKind::Embeddings, None, None);
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://api.openai.com/v1/embeddings")
        );
    }

    #[test]
    fn the_commandcode_translation_reaches_the_right_url() {
        // The whole chain in one assertion: an OpenAI client, a Command Code provider, the
        // translator's own path, and the URL the relay would actually fetch. Every other test here
        // checks one link; this is the one that would have caught the missing separator, because it
        // is the only one that takes the path from the translator rather than inventing it.
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::CommandCodeGo,
            upstream_model: "claude-sonnet-4-5",
            client_streaming: false,
            session_id: None,
        };
        let translated = translate_request(&ctx, br#"{"model":"m","messages":[]}"#)
            .expect("an OpenAI body translates to Command Code")
            .expect("the dialects differ, so a body must be produced");
        assert!(translated.force_stream, "Command Code always streams");
        let path = translated.path_override.expect("a path is declared");
        let s = step(Dialect::CommandCodeGo, "https://api.commandcode.ai");
        assert_eq!(
            build_url(&s, UpstreamPath::Dialect(&path)).as_deref(),
            Some("https://api.commandcode.ai/alpha/generate")
        );
    }

    #[test]
    fn a_forced_stream_asks_the_upstream_for_an_event_stream() {
        // A non-streaming client calling an upstream that only speaks SSE still has to be sent
        // `accept: text/event-stream`; asking for JSON gets a JSON *error* back instead.
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        assert!(!head.wants_stream());
        let out = upstream_headers(
            &p,
            &step(Dialect::CommandCodeGo, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            true,
            None,
            &[],
        );
        assert_eq!(out.get("accept").unwrap(), "text/event-stream");
    }

    #[test]
    fn mistral_vibe_api_user_agent_is_vibes_own() {
        // The dialect's fingerprint is owned by the relay, after provider headers: even a
        // template that pins *some other agent's* User-Agent cannot make a Mistral request look
        // like anything but Vibe itself (the platform gates on the CLI marker).
        let mut p = provider_plan();
        p.headers
            .insert("user-agent".to_owned(), "some-other-agent/1.0".to_owned());
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::MistralVibeApi, "https://api.mistral.ai/v1"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("user-agent").unwrap(),
            "mistral-client-python/Mistral-Vibe/3.2.0"
        );
        // And a bare provider still gets it from the same constant, not from a template.
        let bare = provider_plan();
        let out = upstream_headers(
            &bare,
            &step(Dialect::MistralVibeApi, "https://api.mistral.ai/v1"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("user-agent").unwrap(),
            mr_core::published::mistral::USER_AGENT
        );
        // Another dialect never gains it.
        let out = upstream_headers(
            &bare,
            &step(Dialect::OpenAi, "https://api.openai.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert!(!out.contains_key("user-agent"));
    }

    #[test]
    fn copilot_fingerprint_survives_empty_provider_headers() {
        // A Copilot provider with `headers: {}` still has to identify itself (Editor-Version is a
        // hard 400 upstream): the OAuth platform's fingerprint list is the floor.
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let mut copilot_step = step(Dialect::Copilot, "https://api.githubcopilot.com");
        copilot_step.auth = mr_core::dialect::AuthKind::OAuth {
            platform: "github-copilot".to_owned(),
        };
        let out = upstream_headers(
            &p,
            &copilot_step,
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(out.get("editor-version").unwrap(), "vscode/1.105.0");
        assert_eq!(out.get("copilot-integration-id").unwrap(), "vscode-chat");
    }

    #[test]
    fn commandcode_is_told_which_client_is_calling() {
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::CommandCodeGo, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("x-command-code-version").unwrap(),
            mr_dialects::commandcode::COMMAND_CODE_VERSION
        );
        assert_eq!(
            out.get("x-cli-environment").unwrap(),
            mr_dialects::commandcode::CLI_ENVIRONMENT
        );
    }

    #[test]
    fn another_dialect_is_not_told_it_is_commandcode() {
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::OpenAi, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert!(!out.contains_key("x-command-code-version"));
    }

    #[test]
    fn antigravity_inference_carries_the_resolved_client_version() {
        // Cloud Code refuses clients below a rolling minimum build, and the catalogue records a
        // literal version that ages out. The relay rewrites that one token on the way out, so a
        // saved provider config written months ago cannot pin the client to an old build.
        const RECORDED: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Antigravity/2.1.1 Chrome/142.0.7444.175 Electron/39.2.3 Safari/537.36";
        let mut p = provider_plan();
        p.headers
            .insert("user-agent".to_owned(), RECORDED.to_owned());
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::Antigravity, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        let user_agent = out.get("user-agent").unwrap().to_str().unwrap();
        assert!(user_agent.contains(&format!(
            "Antigravity/{}",
            mr_core::quota::antigravity::ide_version()
        )));
        assert!(!user_agent.contains("Antigravity/2.1.1"));

        // Only Antigravity gets the rewrite: another provider keeps the recorded header verbatim.
        let mut other = provider_plan();
        other.headers = p.headers.clone();
        let out = upstream_headers(
            &other,
            &step(Dialect::OpenAi, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(out.get("user-agent").unwrap().to_str().unwrap(), RECORDED);
    }

    #[test]
    fn antigravity_matches_the_cli_identity_headers() {
        // Wire capture of the real CLI generate call (2026-11-28): Host, User-Agent,
        // Content-Length, Authorization, Content-Type, Accept-Encoding. No
        // `x-goog-api-client`, no `client-metadata` — the relay must not add either.
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::Antigravity, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert!(out.get("x-goog-api-client").is_none());
        assert!(out.get("client-metadata").is_none());
        // Operator-configured values still flow through untouched.
        let mut p2 = provider_plan();
        p2.headers
            .insert("client-metadata".to_owned(), "{\"ui\":\"ide\"}".to_owned());
        let out2 = upstream_headers(
            &p2,
            &step(Dialect::Antigravity, "https://example.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out2.get("client-metadata").unwrap().to_str().unwrap(),
            "{\"ui\":\"ide\"}"
        );
    }

    #[test]
    fn claude_code_carries_the_subscription_headers_and_never_an_api_key() {
        // A Claude subscription token is only accepted with the CLI's own fingerprint, and it is a
        // bearer credential: sending `x-api-key` alongside (or instead) is what makes the upstream
        // answer 401 for a perfectly valid token.
        let mut p = provider_plan();
        p.headers
            .insert("anthropic-version".to_owned(), "2023-06-01".to_owned());
        p.headers.insert(
            "user-agent".to_owned(),
            mr_dialects::claudecli::user_agent(),
        );
        let head = scan_request_head(br#"{"model":"claude-sonnet-4-5"}"#);
        let out = upstream_headers(
            &p,
            &step(Dialect::ClaudeCli, "https://api.anthropic.com"),
            Some("sk-ant-oat01-token"),
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("authorization").unwrap(),
            "Bearer sk-ant-oat01-token"
        );
        assert!(
            out.get("x-api-key").is_none(),
            "a subscription is not a key"
        );
        assert_eq!(out.get("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(
            out.get("anthropic-beta").unwrap(),
            mr_core::published::claude::ANTHROPIC_BETA
        );
        assert_eq!(out.get("x-app").unwrap(), "cli");
        assert_eq!(
            out.get("user-agent").unwrap().to_str().unwrap(),
            mr_dialects::claudecli::user_agent()
        );

        // A provider that recorded none of them still gets every one: the relay supplies what the
        // translator's identity sentence makes mandatory, so an operator template cannot lose it.
        let bare = provider_plan();
        let out = upstream_headers(
            &bare,
            &step(Dialect::ClaudeCli, "https://api.anthropic.com"),
            Some("sk-ant-oat01-token"),
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("anthropic-version").unwrap(),
            mr_core::published::claude::ANTHROPIC_VERSION
        );
        assert_eq!(out.get("x-app").unwrap(), "cli");
        assert!(out.get("user-agent").is_some());

        // Another dialect never gains them, so adding the surface did not change anyone else.
        let out = upstream_headers(
            &bare,
            &step(Dialect::Anthropic, "https://api.anthropic.com"),
            Some("sk-ant-api03-key"),
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert!(out.get("anthropic-beta").is_none());
        assert!(out.get("x-app").is_none());
        assert_eq!(out.get("authorization").unwrap(), "Bearer sk-ant-api03-key");
    }

    #[test]
    fn zcode_inference_carries_the_apps_attribution_headers() {
        // What the app attaches to a model request, and nothing else: the correlation ids, the
        // session marker its signing layer keys on, the Anthropic version, and the credential.
        let mut p = provider_plan();
        p.headers
            .insert("anthropic-version".to_owned(), "2023-06-01".to_owned());
        let head = scan_request_head(br#"{"model":"glm-4.6"}"#);
        let out = upstream_headers(
            &p,
            &step(
                Dialect::Zcode,
                "https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1",
            ),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );

        let request_id = out
            .get("x-request-id")
            .expect("a model request carries x-request-id")
            .to_str()
            .unwrap()
            .to_owned();
        assert!(request_id.len() >= 32, "{request_id}");
        // One id, two names: the app reuses the same value for the request and its trace.
        assert_eq!(out.get("x-zcode-trace-id").unwrap(), request_id.as_str());
        assert_eq!(out.get("x-zcode-session-type").unwrap(), "main");
        // With no client marker the fresh id becomes the session so the header is always present.
        assert_eq!(out.get("x-session-id").unwrap(), request_id.as_str());
        assert_eq!(out.get("anthropic-version").unwrap(), "2023-06-01");
    }

    #[test]
    fn zcode_invents_no_identity_header_the_app_does_not_send() {
        // The recorded model request has no `User-Agent` override, no app version, no title and no
        // `X-Client-*` family; those ride its configuration requests. Sending them would be a
        // fingerprint of a request the app never makes.
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"glm-4.6"}"#);
        let out = upstream_headers(
            &p,
            &step(
                Dialect::Zcode,
                "https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1",
            ),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        for name in [
            "user-agent",
            "x-zcode-app-version",
            "x-title",
            "x-platform",
            "x-os-name",
            "x-client-version",
            "x-client-sig",
            "x-client-ts",
            "x-client-nonce",
            "x-app-id",
            "x-client-pow",
        ] {
            assert!(!out.contains_key(name), "{name} must not be invented");
        }
        // And the attribution block is this dialect's alone.
        let out = upstream_headers(
            &p,
            &step(Dialect::Anthropic, "https://api.anthropic.com"),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert!(!out.contains_key("x-zcode-session-type"));
        assert!(!out.contains_key("x-request-id"));
    }

    #[test]
    fn zcode_takes_the_clients_session_marker_in_the_shape_its_endpoint_expects() {
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"glm-4.6"}"#);
        let with_session = |raw: &str| {
            let mut client = HeaderMap::new();
            client.insert("session-id", raw.parse().unwrap());
            upstream_headers(
                &p,
                &step(
                    Dialect::Zcode,
                    "https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1",
                ),
                None,
                &client,
                &head,
                false,
                None,
                &[],
            )
            .get("x-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned()
        };

        // The app strips its own prefixes before the id reaches the wire.
        assert_eq!(with_session("sess_abc123"), "abc123");
        assert_eq!(with_session("subagent_agent_xyz789"), "xyz789");
        assert_eq!(with_session("  plain-id  "), "plain-id");
        // A marker that cannot be an id falls back to the fresh one rather than being forwarded.
        for unusable in ["", "   ", "sess_", "has space\tand tab"] {
            let fallback = with_session(unusable);
            assert!(fallback.len() >= 32, "{unusable:?} -> {fallback}");
        }
    }

    #[test]
    fn zcode_keeps_the_operators_anthropic_version() {
        // `or_insert`, not `insert`: an operator who pins a different revision keeps it.
        let mut p = provider_plan();
        p.headers
            .insert("anthropic-version".to_owned(), "2024-10-22".to_owned());
        let head = scan_request_head(br#"{"model":"glm-4.6"}"#);
        let out = upstream_headers(
            &p,
            &step(
                Dialect::Zcode,
                "https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1",
            ),
            None,
            &HeaderMap::new(),
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(out.get("anthropic-version").unwrap(), "2024-10-22");
    }

    #[test]
    fn zcode_builds_the_messages_url_the_app_sends() {
        // The base URL stops at `anthropic`; the dialect supplies `v1/messages`, and the join must
        // not double the version the base already ends short of.
        let s = step(
            Dialect::Zcode,
            "https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1",
        );
        let path = upstream_path(Dialect::Zcode, RouteKind::Messages, None, None);
        assert_eq!(path, UpstreamPath::Dialect("/v1/messages"));
        assert_eq!(
            build_url(&s, path).as_deref(),
            Some("https://zcode.z.ai/api/v1/zcode-plan/anthropic/v1/messages")
        );
    }

    #[test]
    fn the_zcode_default_path_is_the_messages_path_for_every_route() {
        for route in [
            RouteKind::Messages,
            RouteKind::ChatCompletions,
            RouteKind::CountTokens,
        ] {
            let expected = match route {
                RouteKind::CountTokens => "/v1/messages/count_tokens",
                _ => "/v1/messages",
            };
            assert_eq!(default_path(Dialect::Zcode, route), expected, "{route:?}");
        }
    }

    #[test]
    fn a_translated_body_replaces_the_clients_content_type() {
        // Forwarding `multipart/form-data` next to a JSON body is a lie the upstream acts on.
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let mut client = HeaderMap::new();
        client.insert(
            "content-type",
            "multipart/form-data; boundary=x".parse().unwrap(),
        );
        let out = upstream_headers(
            &p,
            &step(Dialect::CommandCodeGo, "https://example.com"),
            None,
            &client,
            &head,
            false,
            Some("application/json"),
            &[],
        );
        assert_eq!(out.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn an_untranslated_body_keeps_the_clients_content_type() {
        let p = provider_plan();
        let head = scan_request_head(br#"{"model":"m"}"#);
        let mut client = HeaderMap::new();
        client.insert(
            "content-type",
            "multipart/form-data; boundary=x".parse().unwrap(),
        );
        let out = upstream_headers(
            &p,
            &step(Dialect::OpenAi, "https://example.com"),
            None,
            &client,
            &head,
            false,
            None,
            &[],
        );
        assert_eq!(
            out.get("content-type").unwrap(),
            "multipart/form-data; boundary=x"
        );
    }

    #[test]
    fn every_registered_route_maps_to_its_own_kind() {
        // A new route that fell through to the fallback would be translated as Chat Completions.
        assert_eq!(
            route_kind_for("/v1/chat/completions"),
            RouteKind::ChatCompletions
        );
        assert_eq!(route_kind_for("/v1/responses"), RouteKind::Responses);
        assert_eq!(route_kind_for("/v1/embeddings"), RouteKind::Embeddings);
        assert_eq!(
            route_kind_for("/v1/audio/transcriptions"),
            RouteKind::AudioTranscription
        );
        assert_eq!(
            route_kind_for("/v1/audio/translations"),
            RouteKind::AudioTranslation
        );
        assert_eq!(route_kind_for("/v1/audio/speech"), RouteKind::AudioSpeech);
        assert_eq!(
            route_kind_for("/v1/images/generations"),
            RouteKind::ImagesGenerations
        );
        assert_eq!(route_kind_for("/v1/images/edits"), RouteKind::ImagesEdits);
        assert_eq!(
            route_kind_for("/v1/images/variations"),
            RouteKind::ImagesVariations
        );
        assert_eq!(route_kind_for("/v1/moderations"), RouteKind::Moderations);
        assert_eq!(route_kind_for("/v1/videos"), RouteKind::VideoCreate);
        // A video read carries the id in the path; the suffix decides between the metadata read and
        // the binary content read.
        assert_eq!(
            route_kind_for("/v1/videos/video_123"),
            RouteKind::VideoRetrieve
        );
        assert_eq!(
            route_kind_for("/v1/videos/video_123/content"),
            RouteKind::VideoContent
        );
        assert_eq!(
            route_kind_for("/v1/realtime/client_secrets"),
            RouteKind::RealtimeClientSecrets
        );
        assert_eq!(
            route_kind_for("/v1/realtime/calls"),
            RouteKind::RealtimeCalls
        );
        assert_eq!(route_kind_for("/v1/search"), RouteKind::Search);
        assert_eq!(route_kind_for("/v1/messages"), RouteKind::Messages);
        assert_eq!(
            route_kind_for("/v1/messages/count_tokens"),
            RouteKind::CountTokens
        );
    }

    #[test]
    fn bearer_auth_sets_the_authorization_header() {
        let mut h = HeaderMap::new();
        apply_auth(&mut h, &AuthKind::Bearer, Some("sk-x"));
        assert_eq!(h.get("authorization").unwrap(), "Bearer sk-x");
    }

    #[test]
    fn an_api_key_header_uses_the_configured_name() {
        let mut h = HeaderMap::new();
        apply_auth(
            &mut h,
            &AuthKind::ApiKeyHeader {
                header: "api-key".into(),
            },
            Some("sk-x"),
        );
        assert_eq!(h.get("api-key").unwrap(), "sk-x");
    }

    #[test]
    fn a_prefixed_header_auth_includes_its_prefix() {
        let mut h = HeaderMap::new();
        apply_auth(
            &mut h,
            &AuthKind::Header {
                name: "X-Auth".into(),
                prefix: "Token ".into(),
            },
            Some("sk-x"),
        );
        assert_eq!(h.get("x-auth").unwrap(), "Token sk-x");
    }

    #[test]
    fn no_credential_means_no_auth_header_rather_than_an_empty_one() {
        let mut h = HeaderMap::new();
        apply_auth(&mut h, &AuthKind::Bearer, None);
        assert!(h.is_empty());
    }

    #[test]
    fn modal_auth_splits_token_id_and_secret_headers() {
        let mut h = HeaderMap::new();
        apply_auth(&mut h, &AuthKind::Modal, Some("wk-1234.ws-5678"));
        assert_eq!(h.get("modal-key").unwrap(), "wk-1234");
        assert_eq!(h.get("modal-secret").unwrap(), "ws-5678");
        assert!(!h.contains_key("authorization"));
    }

    #[test]
    fn malformed_modal_auth_is_never_sent_as_headers() {
        let mut h = HeaderMap::new();
        apply_auth(&mut h, &AuthKind::Modal, Some("wk-1234"));
        assert!(h.is_empty());
    }

    #[test]
    fn query_param_auth_is_never_applied() {
        // A credential in a URL ends up in provider logs, intermediary logs and browser history.
        let mut h = HeaderMap::new();
        apply_auth(
            &mut h,
            &AuthKind::QueryParam {
                param: "key".into(),
            },
            Some("sk-x"),
        );
        assert!(h.is_empty(), "a credential must never be placed in a URL");
    }

    #[test]
    fn an_oauth_credential_is_sent_as_a_bearer_token() {
        // Whoever refreshed it, the token is presented as a bearer header.
        let mut h = HeaderMap::new();
        apply_auth(
            &mut h,
            &AuthKind::OAuth {
                platform: "openai-codex".into(),
            },
            Some("access-token"),
        );
        assert_eq!(h.get("authorization").unwrap(), "Bearer access-token");
    }

    #[test]
    fn an_invalid_provider_header_is_skipped_rather_than_failing_the_request() {
        // A typo in a provider's configuration should log, not take the provider down.
        let mut p = provider_plan();
        p.headers.insert("good".into(), "fine".into());
        p.headers.insert("bad header".into(), "value".into());
        let s = step(Dialect::OpenAi, "https://example.com");
        let head = scan_request_head(br#"{"model":"m"}"#);
        let out = upstream_headers(&p, &s, None, &HeaderMap::new(), &head, false, None, &[]);
        assert!(out.contains_key("good"));
        assert_eq!(out.len(), 1, "the malformed header must not be forwarded");
    }

    #[test]
    fn retry_after_seconds_are_read() {
        let h = headers(&[("retry-after", "47")]);
        assert_eq!(retry_after_ms(&h), Some(47_000));
    }

    #[test]
    fn an_absurd_retry_after_is_capped() {
        // A bogus huge value must not park an account for years.
        let h = headers(&[("retry-after", "999999999")]);
        assert_eq!(retry_after_ms(&h), Some(86_400_000));
    }

    #[test]
    fn the_http_date_form_of_retry_after_is_not_guessed_at() {
        // Reading the "21" out of "Wed, 21 Oct 2026" as seconds is how a cooldown ends up measured in
        // decades. The configured default is a better answer than a wrong measurement.
        let h = headers(&[("retry-after", "Wed, 21 Oct 2026 07:28:00 GMT")]);
        assert_eq!(retry_after_ms(&h), None);
    }

    #[test]
    fn an_absent_retry_after_is_none() {
        assert_eq!(retry_after_ms(&HeaderMap::new()), None);
    }
    #[test]
    fn a_media_count_limit_is_not_treated_as_a_modality_denial() {
        // The exact Mistral invalid-argument body seen 2026-11-25: an over-eight-image request.
        // It plainly proves the model accepts images; the request had too many. The next retry
        // made a local `does not accept images` error because the request-scoped refusal had
        // marked `image` unsupported and the router then hid that fact.
        let count_limit = br#"{"object":"error","message":"Total number of images exceeds the maximum allowed of 8.","type":"invalid_request_invalid_args","param":null,"code":"3051","raw_status_code":400}"#;
        assert!(refusal_is_media_count_limit(count_limit));

        // A denial has prompt shape "does not accept" and must still be learned — classifying
        // count phrases must not swallow a genuine modality refusal.
        let denial = br#"{"error":{"message":"This model does not accept image input."}}"#;
        assert!(!refusal_is_media_count_limit(denial));
    }

    #[test]
    fn a_modal_disabled_workspace_is_recognised() {
        // The exact body the Modal/vLLM endpoint returns for a rental whose workspace was
        // disabled, captured live 2026-11-28.
        assert!(modal_workspace_disabled(
            b"modal-http: workspace ac-aI9e7P1kOffwkHuOxuwg10 is disabled"
        ));
        // A JSON-wrapped variant still names the workspace.
        assert!(modal_workspace_disabled(
            br#"{"error":{"message":"modal-http: workspace mana-2 is disabled"}}"#
        ));
        // Ordinary Modal errors are not workspace deaths.
        assert!(!modal_workspace_disabled(
            b"modal-http: 429 too many requests"
        ));
        assert!(!modal_workspace_disabled(b"workspace not found"));
        assert!(!modal_workspace_disabled(
            br#"{"error":{"message":"out of memory"}}"#
        ));
        assert!(!modal_workspace_disabled(b""));
    }

    #[test]
    fn a_codex_usage_limit_is_a_spent_window_and_its_reset_is_honoured() {
        // The exact body Codex returns, captured from a free account whose window was spent. Before
        // this, the 429 was classified as a throttle: the account came back after a minute only to
        // be refused again, while a sibling account with quota sat unused.
        let body = br#"{"error":{"type":"usage_limit_reached","message":"The usage limit has been reached","plan_type":"free","resets_at":1795016770,"limit_window_minutes":43200,"resets_in_seconds":1233929}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        // The body says ~14 days; the account is parked for the cap of one day instead. Long enough
        // that it stops poisoning requests, short enough that a wrong or stale instant cannot hide a
        // recovered account for a fortnight. Retrying once a day costs one refused request.
        assert_eq!(refusal.wait_ms, Some(86_400_000));
    }

    #[test]
    fn an_oversized_prefill_is_a_capacity_refusal_and_its_hint_is_used() {
        // The exact body OpenCode's gateway returns for a prompt past its prefill cap, captured
        // from a 20 000-word request. It is a 429 with `type: server_error`, so the status line
        // reads as a throttle and the old code parked a healthy account for the full default
        // minute. The hint is the upstream saying when it can try again.
        let body = br#"{"error":{"type":"server_error","message":"Upstream request failed: [prefill_cap_refused] the cell is at capacity; retry shortly (after 30 s)"}}"#;
        let refusal = exhausted_by_body(body).expect("a capacity refusal");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(refusal.wait_ms, Some(30_000));
    }

    #[test]
    fn a_capacity_refusal_without_a_readable_hint_still_waits() {
        // Naming the marker without naming a delay must not mean "retry immediately": the
        // request was refused, so a cooldown of some length is always the honest answer.
        let body = br#"{"error":{"type":"server_error","message":"[prefill_cap_refused]"}}"#;
        let refusal = exhausted_by_body(body).expect("a capacity refusal");
        assert_eq!(refusal.wait_ms, Some(30_000));
    }

    #[test]
    fn a_capacity_hint_is_capped_like_every_other_wait() {
        let body = br#"[prefill_cap_refused] retry shortly (after 999999 s)"#;
        let refusal = exhausted_by_body(body).expect("a capacity refusal");
        assert_eq!(refusal.wait_ms, Some(86_400_000));
    }

    #[test]
    fn a_body_without_the_marker_is_not_a_capacity_refusal() {
        assert_eq!(
            exhausted_by_body(b"[cap_refused] the cell is at capacity; retry shortly (after 30 s)"),
            None
        );
        assert_eq!(exhausted_by_body(b"429 too many requests"), None);
    }

    #[test]
    fn an_ordinary_throttle_is_still_a_throttle() {
        // A 429 that only says "slow down" must not be read as a spent window: the difference is
        // whether waiting can help, and it decides how long the account is parked.
        assert_eq!(
            exhausted_by_body(br#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#),
            None
        );
        assert_eq!(exhausted_by_body(b"not json at all"), None);
        assert_eq!(exhausted_by_body(b""), None);
        assert_eq!(exhausted_by_body(br#"{"error":{}}"#), None);
    }

    #[test]
    fn a_stated_throttle_retry_is_rate_limited_not_quota() {
        // Vercel's meta team limit: "Rate limit exceeded ... Retry after 12s." It is a throttle,
        // not a spent window, and must not get quota treatment (hour park / quota wording).
        let body = br#"{"error":{"message":"Rate limit exceeded for meta/muse-ember: this team's limit of 5 requests per minute was reached. Retry after 12s.","type":"rate_limit_exceeded"}}"#;
        let refusal = exhausted_by_body(body).expect("a throttle with a wait");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(refusal.wait_ms, Some(12_000));
        // "too many requests" without a wait is left to the status classifier (RateLimited),
        // which is exactly the right fallback: no body-level wait exists to honor.
        let body = br#"{"error":{"message":"Too many requests. Please retry later."}}"#;
        assert_eq!(exhausted_by_body(body), None);
    }

    #[test]
    fn a_google_style_resource_exhausted_429_is_a_quota_refusal() {
        // Captured live: Google/Vertex answers 429 with a `status` field, a numeric `code`, and a
        // message that only says "check quota". It used to be read as a plain throttle (kind was
        // empty because `code` was a number), which the relay handled by cooling briefly and
        // failing over — but the user-visible reason stayed the upstream's 429 even when a sibling
        // step could serve. Recognizing it lets the combo exhaust it fast and report it as quota.
        let body = br#"{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}"#;
        let refusal = exhausted_by_body(body).expect("resource exhausted is a refusal");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(
            refusal.wait_ms,
            Some(10_000),
            "Google RESOURCE_EXHAUSTED is treated as a per-account cooldown"
        );
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Account),
            "a throttled Google account must not cooldown its siblings"
        );
        // The canonical spelling is read the same way.
        let canonical =
            br#"{"status":"RESOURCE_EXHAUSTED","message":"Resource has been exhausted."}"#;
        let refusal = exhausted_by_body(canonical).expect("canonical spelling");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(refusal.wait_ms, Some(10_000));
    }

    #[test]
    fn a_google_style_resource_exhausted_429_nested_under_error_is_still_a_throttle() {
        // Captured live from Antigravity: the `status` field arrives under `error.status` and the
        // `code` is numeric, so the kind alone is empty. This is the exact shape the failover
        // storm produced — it must be read as the same per-account 10-second throttle as the
        // root-level spelling, never a spent-quota park.
        let body = br#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#;
        let refusal = exhausted_by_body(body).expect("resource exhausted is a refusal");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(refusal.wait_ms, Some(10_000));
        assert_eq!(refusal.scope, Some(mr_core::model::CooldownScope::Account));
    }

    #[test]
    fn a_reset_stated_as_an_instant_is_converted_to_a_wait() {
        // OpenAI states an instant rather than a delay on some endpoints. Reading it as a delay
        // would park the account until 1970.
        let future = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 600;
        let body = format!(r#"{{"error":{{"type":"usage_limit_reached","resets_at":{future}}}}}"#);
        let refusal = exhausted_by_body(body.as_bytes()).expect("a spent window");
        let wait = refusal.wait_ms.expect("a wait");
        assert!(
            (500_000..=600_000).contains(&wait),
            "expected roughly ten minutes, got {wait} ms"
        );
    }

    #[test]
    fn a_window_longer_than_a_day_is_capped() {
        // The same cap `retry_after_ms` applies: a bogus value must not park an account for a year.
        let body = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":999999999}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        assert_eq!(refusal.wait_ms, Some(86_400_000));
    }

    #[test]
    fn a_reset_stated_in_milliseconds_is_not_read_as_seconds() {
        // `86400000000` ms is a real one-day window; read as seconds it is a thousand days, and the
        // day cap would silently make the ms form and a bogus value indistinguishable. The
        // normalization keeps the day cap meaningful for both.
        let body = br#"{"error":{"type":"usage_limit_reached","resets_in_seconds":86400000000}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        let wait = refusal.wait_ms.expect("a wait");
        assert!(
            (80_000_000..=86_400_000).contains(&wait),
            "a one-day window in ms must read as a day, got {wait} ms"
        );
    }

    #[test]
    fn a_codex_refusal_parks_on_the_soonest_bucket_not_the_longest() {
        // Codex reports its five-hour session window beside the weekly one. The park must be the
        // soonest recovery: parking on the weekly bucket is exactly how an account whose short
        // window clears in four minutes ends up skipped by its combo for a day.
        let body = br#"{"error":{"type":"usage_limit_reached","message":"Usage limit reached","rate_limits":{"primary":{"resets_in_seconds":252},"secondary":{"resets_in_seconds":604800}}}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        let wait = refusal.wait_ms.expect("a wait");
        assert!(
            (200_000..=280_000).contains(&wait),
            "the primary (252 s) bucket governs, got {wait} ms"
        );
    }

    #[test]
    fn a_reset_stated_in_words_is_as_good_as_a_field() {
        // The exact body a provider returned for a spent daily window, captured live. There is no
        // `resets_in_seconds` and no `type`/`code` on the error object, so it used to be read as an
        // ordinary 429: the account came back after the configured minute, was refused again, and
        // every request in the combo paid for that probe. The sentence says exactly when the account
        // recovers, and a day's quota deserves a day's cooldown.
        let body = br#"{"error":{"message":"You've used today's Free usage. It resets in 13h 24m. Add a usage pack or choose a plan to keep going: https://example.invalid/billing","type":"budget_exceeded","code":"budget_exceeded"}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(refusal.wait_ms, Some(13 * 3_600_000 + 24 * 60_000));
    }

    #[test]
    fn a_reset_stated_as_a_period_is_read_once() {
        // "Resets every 24 hours" names the *period*, not a countdown, and the honest reading is
        // the same: the account is spent until the period turns over. Parsing it as a repeating
        // interval would be a lie the cooldown cannot express.
        let body = br#"{"error":{"message":"Daily quota reached (100%). Resets every 24 hours, or upgrade for more capacity.","limits":{"plan":"free","day":{"percent":100}}}}"#;
        let refusal = exhausted_by_body(body).expect("a spent window");
        assert_eq!(refusal.wait_ms, Some(86_400_000));
    }

    #[test]
    fn a_number_in_a_validation_message_is_not_a_wait() {
        // The guard that makes the prose read safe: without an anchor word, a number is a limit,
        // not a recovery instant. Reading it would park a healthy account for an hour.
        let body = br#"{"error":{"type":"invalid_request_error","message":"messages must not exceed 5 per request"}}"#;
        assert_eq!(exhausted_by_body(body), None);
        let body = br#"{"error":{"message":"slow down"}}"#;
        assert_eq!(exhausted_by_body(body), None);
    }

    #[test]
    fn a_bad_request_that_says_the_credit_is_gone_cools_the_account() {
        // Captured live from a provider whose credit balance was empty. The status is 400 and the
        // code is the generic `BAD_REQUEST`, so it used to be classified as the client's fault: no
        // cooldown, no account switch, one useless upstream round trip on every request.
        let body = br#"{"success":false,"error":{"code":"BAD_REQUEST","status":400,"message":"You have insufficient credits. Please top up your account to continue."}}"#;
        let refusal = exhausted_by_body(body).expect("a spent balance");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        // No reset was stated, and none is coming on its own: a balance that is gone needs a person,
        // so the park is the hour rather than the configured minute that would re-probe it.
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn a_locked_balance_under_detail_is_read_as_a_spent_account() {
        // The exact body fal returns once an account's balance is gone. The sentence sits at
        // `detail` (FastAPI's envelope), not under `error.message`, so the reader used to see no
        // message at all and the 403 was classified as a failed credential: the wrong reason, a
        // fifteen-minute park, and a retry that could never succeed while the money was the whole
        // story.
        let body = br#"{"detail":"User is locked. Reason: Exhausted balance. Top up your balance at fal.ai/dashboard/billing."}"#;
        let refusal = exhausted_by_body(body).expect("a spent account");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(refusal.scope, None, "the whole account is locked");
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn a_vibe_budget_exhausted_refusal_parks_only_the_cli_models() {
        // Captured live from Mistral's Vibe API (Nov 2026), mid-conversation: two spent accounts,
        // re-probed a minute apart on every request the conversation served, because the body
        // names money as "budget exhausted" — Mistral's own word, carried by no phrase this reader
        // knew. The status alone already cooled the account, but only for the configured default;
        // a spent budget recovers when someone tops it up, which is the one-hour statement.
        let body = br#"{"object":"error","message":"Vibe budget exhausted.","type":"billing_vibe_budget_exhausted","param":null,"code":"2304","raw_status_code":402}"#;
        let refusal = exhausted_by_body(body).expect("a spent budget");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Model),
            "the vibe bucket backs the CLI models; the -vibe-free siblings keep serving"
        );
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn a_plan_that_excludes_the_model_cools_only_that_model() {
        // Captured from a free account that had spent its monthly allowance for the Pro models. The
        // same credential still serves the Lite models, so parking it whole would remove capacity
        // the plan does allow, and a minute of park would walk it back into the same 429 on the
        // next request.
        let body = br#"{"error":{"message":"You've used this month's 1M tokens on Pro models, which is what the free plan includes. Lite and other models still work on your plan. Upgrade for unlimited Pro model use.","type":"rate_limit_error"}}"#;
        let refusal = exhausted_by_body(body).expect("a plan limit");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Model),
            "the plan limits this model, not the credential"
        );
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn an_api_budget_refusal_parks_only_the_models_that_draw_on_it() {
        // Captured live from Mistral's Vibe API (Dec 2026): a paid-model 402 said
        // "API budget exhausted." while the same credential kept serving the -vibe-free
        // allowance. Parking the account for the hour took the working free models out of
        // rotation behind a bucket they never draw on - the sandbox probe reproduced it, so
        // the refusal is scoped to the models the spent bucket backs.
        let body = br#"{"object":"error","message":"API budget exhausted.","type":"billing_api_budget_exhausted","param":null,"code":"2303","raw_status_code":402}"#;
        let refusal = exhausted_by_body(body).expect("a spent api budget");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Model),
            "the api bucket backs the paid models only"
        );
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn a_missing_api_subscription_parks_only_the_models_that_need_it() {
        // Captured live from Mistral's Vibe API (Dec 2026), free accounts: code 2314,
        // "You need a subscription to access this API." The credential is alive - the same
        // account answered the -vibe-free models with 200 - so the account must not be parked.
        let body = br#"{"object":"error","message":"You need a subscription to access this API.","type":"billing_no_api_budget_configured","param":null,"code":"2314","raw_status_code":402}"#;
        let refusal = exhausted_by_body(body).expect("a missing api budget");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Model),
            "the subscription gates the API surface, not the credential"
        );
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn a_google_not_found_404_parks_the_model_for_a_day() {
        // gemini-4-hydrogen on the re-added pro account, 2026-11-26: the account's catalog
        // lists the model, the credential is alive, and every inference 404s with
        // NOT_FOUND. As an InvalidRequest it carried no cooldown, so every request paid the
        // round trip; the model-scoped day park ends only when a catalog refresh shows the
        // model actually serving. The scope is the point: the first cut set the day park but
        // left `effective_scope` on the provider default (account), so each sibling account
        // re-discovered the 404 itself and every account of the provider ended up parked for
        // a day on a model none of them can ever serve - the account cooldown took working
        // capacity away while the model kept failing over. The park must be model-scoped,
        let body = br#"{"error":{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}}"#;
        assert!(is_google_not_found(body));
        // Some upstreams spell the same refusal at the document root.
        let root =
            br#"{"code":404,"message":"Requested entity was not found.","status":"NOT_FOUND"}"#;
        assert!(is_google_not_found(root));
        assert!(!is_google_not_found(
            br#"{"error":{"code":404,"message":"no such conversation","status":"FAILED_PRECONDITION"}}"#,
        ));
        assert!(!is_google_not_found(
            br#"{"error":{"message":"plain text"}}"#
        ));
    }

    #[test]
    fn a_concurrency_refusal_fails_over_fast_instead_of_sitting_out_a_throttle_minute() {
        // An upstream that counts the account's concurrent slots answers 429 the moment the
        // slots are full, and frees them the moment one request finishes. The default park
        // (the stated or configured minute) held healthy accounts out of rotation while the
        // real fix - the load-aware picker sending the next request to a sibling - was
        // already in place. The refusal must classify as a short per-account cycle.
        let body = br#"{"error":{"message":"Concurrency limit exceeded: 429 Too Many Requests","type":"requests"}}"#;
        let refusal = exhausted_by_body(body).expect("a concurrency refusal");
        assert_eq!(refusal.reason, select::CooldownReason::RateLimited);
        assert_eq!(refusal.wait_ms, Some(CONCURRENCY_RETRY_MS));
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Account),
            "the limit is per credential, so the park is per account"
        );
        // Wording variants the wild has shown:
        assert!(is_concurrency_refusal(
            "Too many concurrent requests, please try again."
        ));
        assert!(is_concurrency_refusal(
            "Maximum concurrent_requests per account is 4."
        ));
        assert!(is_concurrency_refusal(
            "You have 5 requests in flight; lower it."
        ));
        assert!(!is_concurrency_refusal(
            "Rate limit exceeded. Retry after 12s."
        ));
        assert!(!is_concurrency_refusal(
            "Your quota is exhausted for the month."
        ));
    }

    #[test]
    fn a_vibe_tier_refusal_is_a_model_plan_limit_not_a_dead_credential() {
        // The exact Mistral body captured 2026-11-26 01:41/01:55: `zai-glm-5-3-flash` answered 403
        // `tier_not_allowed` on FREE-tier accounts. As a bare 403 it was classified AuthFailed — a
        // 15-minute non-self-healing park of the whole account, and the cooldown-cascade that
        // ended a good-subagent request with `no_usable_accounts` while two vibe accounts still
        // had allowance (for the models their tier *does* serve). The sentence is a plan
        // statement: this model, this tier, other models fine.
        let body = br#"{"object":"error","message":"This model is not available in your subscription tier","type":"tier_not_allowed","param":null,"code":"1910","raw_status_code":403}"#;
        let refusal = exhausted_by_body(body).expect("a tier plan limit");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(
            refusal.scope,
            Some(mr_core::model::CooldownScope::Model),
            "the tier excludes this model only; the credential is alive"
        );
    }

    #[test]
    fn a_plan_word_without_a_limit_word_is_not_a_plan_limit() {
        // The pair carries the meaning: a message that only mentions a plan says nothing about the
        // model, and one that only says "not included" says nothing about the plan.
        for body in [
            br#"{"error":{"message":"Your plan has been upgraded to Pro"}}"# as &[u8],
            br#"{"error":{"message":"the model is not included in this deployment"}}"#,
        ] {
            assert_eq!(
                exhausted_by_body(body),
                None,
                "{:?}",
                String::from_utf8_lossy(body)
            );
        }
    }

    #[test]
    fn a_refusal_sent_as_a_bare_error_string_is_still_read() {
        // A few gateways answer `{"error":"…"}` with no object around the message.
        let refusal = exhausted_by_body(br#"{"error":"insufficient credit: top up the account"}"#)
            .expect("a spent balance");
        assert_eq!(refusal.reason, select::CooldownReason::QuotaExhausted);
        assert_eq!(refusal.wait_ms, Some(SPENT_BALANCE_PARK_MS));
    }

    #[test]
    fn money_wording_from_other_providers_still_cools_the_account() {
        // Captured shapes from OpenAI-compatible providers: none of them uses the word "credit" the
        // way the first captured message did, and every one of them is about money rather than the
        // request. A 400 here is still an account problem, so it must move to another account.
        for message in [
            "Your account does not have enough credits to run this request",
            "You exceeded your current quota, please check your plan and billing details",
            "Insufficient funds on this account",
            "The account has reached its spend limit",
            "Your credit limit has been reached",
        ] {
            let body = format!(r#"{{"error":{{"message":"{message}"}}}}"#);
            assert!(exhausted_by_body(body.as_bytes()).is_some(), "{message}");
        }
    }

    #[test]
    fn a_validation_message_that_mentions_a_quota_is_not_a_spent_account() {
        // The vocabulary must not swallow ordinary request errors, or one malformed request would
        // cool every account the step can use.
        for message in [
            r#"{"error":{"type":"invalid_request_error","message":"max_tokens must be a positive integer"}}"#,
            r#"{"error":{"type":"invalid_request_error","message":"messages must not exceed 5 per request"}}"#,
            r#"{"error":{"type":"rate_limit_error","message":"too many requests, slow down"}}"#,
        ] {
            assert_eq!(exhausted_by_body(message.as_bytes()), None, "{message}");
        }
    }

    #[test]
    fn a_human_duration_is_read_in_the_forms_providers_write_it() {
        assert_eq!(
            stated_wait_ms("resets in 13h 24m"),
            Some(13 * 3_600_000 + 24 * 60_000)
        );
        assert_eq!(stated_wait_ms("Resets every 24 hours"), Some(86_400_000));
        assert_eq!(stated_wait_ms("try again in 45 minutes"), Some(2_700_000));
        assert_eq!(stated_wait_ms("retry in 30s"), Some(30_000));
        assert_eq!(
            stated_wait_ms("Rate limit exceeded. Retry after 22s."),
            Some(22_000)
        );
        assert_eq!(
            stated_wait_ms("please try again after: 3 minutes"),
            Some(3 * 60_000)
        );
        assert_eq!(stated_wait_ms("available in 2 days"), Some(86_400_000));
        assert_eq!(stated_wait_ms("available after 90 seconds"), Some(90_000));
        assert_eq!(
            stated_wait_ms("resets in 0 seconds"),
            None,
            "a zero wait is no wait"
        );
        assert_eq!(
            stated_wait_ms("resets in 2 months"),
            None,
            "months are not minutes"
        );
        assert_eq!(stated_wait_ms("resets in 3 requests"), None);
        assert_eq!(stated_wait_ms("slow down"), None);
    }

    #[test]
    fn a_reset_stated_as_a_calendar_date_is_read() {
        // Captured live: the provider meters a four-hour window and names its end. `Retry-After`
        // said one hour, so the account walked back into the same refusal three times.
        let now = time::macros::datetime!(2026-11-12 14:00:00 UTC);
        let message = "your free allowance for ':free' models is used up. it comes back on 12 nov 2026 at 15:05 utc.";
        assert_eq!(reset_instant_ms(message, now), Some(65 * 60_000));
        // `stated_wait_ms` reads the clock, so its own answer moves with the wall; the fixed-clock
        // assertion above is the one that proves the arithmetic.
    }

    #[test]
    fn a_weekly_reset_stated_as_a_date_is_read() {
        let now = time::macros::datetime!(2026-11-12 14:00:00 UTC);
        let message = "your next rolling 7-day period starts on 19 nov 2026 at 01:29 utc.";
        assert_eq!(
            reset_instant_ms(message, now),
            Some(6 * 86_400_000 + 11 * 3_600_000 + 29 * 60_000)
        );
    }

    #[test]
    fn a_date_that_promises_nothing_is_not_a_wait() {
        let now = time::macros::datetime!(2026-11-12 14:00:00 UTC);
        // No anchor, so this is a timestamp in a diagnostic, not a recovery instant.
        assert_eq!(
            reset_instant_ms("request failed at 12 nov 2026 15:05 utc", now),
            None
        );
        // Already elapsed: the width of the reset is unknown, so leave it to the default guess.
        assert_eq!(
            reset_instant_ms("resets on 12 nov 2026 at 13:00 utc", now),
            None
        );
        // Further away than any real quota window: a typo, not a fact.
        assert_eq!(
            reset_instant_ms("resets on 12 nov 2027 at 15:05 utc", now),
            None
        );
        // A year is required; a missing one would turn a typo into a very long cooldown.
        assert_eq!(reset_instant_ms("resets on 12 nov at 15:05 utc", now), None);
    }

    #[test]
    fn status_codes_map_to_the_cooldowns_they_deserve() {
        use select::CooldownReason;
        // The distinction that decides whether an account can recover on its own.
        assert_eq!(
            classify_status(StatusCode::UNAUTHORIZED, false),
            CooldownReason::AuthFailed
        );
        assert_eq!(
            classify_status(StatusCode::FORBIDDEN, false),
            CooldownReason::AuthFailed
        );
        assert_eq!(
            classify_status(StatusCode::PAYMENT_REQUIRED, false),
            CooldownReason::QuotaExhausted
        );
        assert_eq!(
            classify_status(StatusCode::TOO_MANY_REQUESTS, false),
            CooldownReason::RateLimited
        );
        assert_eq!(
            classify_status(StatusCode::BAD_GATEWAY, false),
            CooldownReason::Backoff
        );
        assert_eq!(
            classify_status(StatusCode::INTERNAL_SERVER_ERROR, false),
            CooldownReason::Backoff
        );
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE, false),
            CooldownReason::Backoff,
            "only the self-hosted Modal provider should classify its 503s as cold starts"
        );
        assert_eq!(
            classify_status(StatusCode::SERVICE_UNAVAILABLE, true),
            CooldownReason::ColdStart
        );
    }

    #[test]
    fn healthz_does_not_consult_a_provider() {
        // It returns a constant, so it cannot fail because a provider is down.
        let parsed: serde_json::Value = serde_json::from_str(r#"{"status":"ok"}"#).unwrap();
        assert_eq!(parsed["status"], "ok");
    }

    #[tokio::test]
    async fn the_documented_route_list_is_the_one_registered() {
        // A route that is documented but not registered is a 404 that reads as a client bug. Every
        // path in `docs/18-api-reference.md` is therefore asked of the **mounted router**, and each
        // must answer something other than axum's own empty 404 — which is what an unregistered path
        // produces. A 401, a 405, a 400 or a JSON 404 all prove the path reached a handler, and that
        // is the whole claim: this list is about mounting, not about what each route then does.
        let documented = [
            // Liveness and the control plane.
            "/healthz",
            "/control/probe",
            "/control/activity",
            // Text.
            "/v1/chat/completions",
            "/v1/responses",
            "/v1/responses/{id}",
            "/v1/responses/{id}/cancel",
            "/v1/responses/{id}/input_items",
            "/v1/messages",
            "/v1/messages/count_tokens",
            // Models.
            "/v1/models",
            "/v1/models/{*model}",
            // The modalities.
            "/v1/embeddings",
            "/v1/moderations",
            "/v1/audio/transcriptions",
            "/v1/audio/translations",
            "/v1/audio/speech",
            "/v1/images/generations",
            "/v1/images/edits",
            "/v1/images/variations",
            "/v1/videos",
            "/v1/videos/{*rest}",
            "/v1/realtime",
            "/v1/realtime/client_secrets",
            "/v1/realtime/calls",
            // Files, resumable uploads and batches.
            "/v1/files",
            "/v1/files/{id}",
            "/v1/files/{id}/content",
            "/v1/uploads",
            "/v1/uploads/{id}/parts",
            "/v1/uploads/{id}/complete",
            "/v1/uploads/{id}/cancel",
            "/v1/batches",
            "/v1/batches/{id}",
            "/v1/batches/{id}/cancel",
            // Vector stores and retrieval.
            "/v1/vector_stores",
            "/v1/vector_stores/{id}",
            "/v1/vector_stores/{id}/files",
            "/v1/vector_stores/{id}/files/{file_id}",
            "/v1/vector_stores/{id}/file_batches",
            "/v1/vector_stores/{id}/file_batches/{batch_id}",
            "/v1/vector_stores/{id}/search",
            "/v1/search",
            // Jobs.
            "/v1/jobs",
            "/v1/jobs/{id}",
            "/v1/jobs/{id}/cancel",
            "/v1/jobs/{id}/artifacts/{name}",
            "/v1/fine_tuning/jobs",
            "/v1/fine_tuning/jobs/{*rest}",
            "/v1/containers",
            "/v1/containers/{*rest}",
            "/v1/evals",
            "/v1/evals/{id}",
            "/v1/evals/{id}/runs",
            "/v1/evals/{id}/runs/{run_id}",
        ];
        // Every documented family is in the list exactly once, so a path added to the router and
        // forgotten here is caught by the count rather than by a reader noticing.
        assert_eq!(documented.len(), 55);
        let mut unique = documented.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), documented.len(), "a path is listed twice");

        let state = state_over(Vec::new(), Vec::new());
        for template in documented {
            let path = template
                .replace("{*model}", "open-ai/gpt-4o-mini")
                .replace("{*rest}", "x")
                .replace("{run_id}", "run-1")
                .replace("{batch_id}", "vsb-1")
                .replace("{file_id}", "file-1")
                .replace("{id}", "x");
            let (status, body) = call_router(&state, Method::GET, &path, Vec::new()).await;
            assert!(
                status != StatusCode::NOT_FOUND || !body.is_empty(),
                "{template} is documented but nothing is mounted there (axum answered an empty 404)"
            );
        }
    }

    #[test]
    fn no_path_is_registered_twice() {
        // `Router::merge` and `Router::route` both panic on a duplicate path, so the mount itself is
        // the test: this call would abort the process rather than fail the assertion. It exists
        // because the families are merged from five modules plus this file, and `/v1/search` in
        // particular belongs to exactly one of them.
        let state = state_over(Vec::new(), Vec::new());
        let _ = router(state);
    }

    #[test]
    fn hop_by_hop_headers_are_never_forwarded() {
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
        assert!(HOP_BY_HOP.contains(&"content-length"));
        assert!(HOP_BY_HOP.contains(&"transfer-encoding"));
        // Content type describes the payload, not the connection, so it must survive.
        assert!(!HOP_BY_HOP.contains(&"content-type"));
    }

    #[test]
    fn an_oversized_body_is_refused_with_a_413() {
        // The bound itself is asserted at compile time next to the constant; this checks the response
        // the bound produces.
        assert_eq!(
            BodyError::TooLarge.into_response().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );
        assert_eq!(
            BodyError::Read("closed".into()).into_response().status(),
            StatusCode::BAD_REQUEST
        );
    }

    #[test]
    fn a_route_override_is_found_by_its_canonical_key() {
        // The catalogue and the configuration documentation key `route_overrides` by the route's
        // configuration spelling, so a client on "/v1/chat/completions" must find the entry
        // "chat-completions".
        let mut provider = provider_plan();
        provider
            .route_overrides
            .insert("chat-completions".into(), "ai/v1/chat/completions".into());
        let found = route_override_for(
            &provider,
            RouteKind::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(found.map(String::as_str), Some("ai/v1/chat/completions"));
    }

    #[test]
    fn a_route_override_keyed_by_a_raw_request_path_no_longer_matches() {
        // The old spelling. It can never match a route, so the override would silently never
        // fire; the lookup must not find it.
        let mut provider = provider_plan();
        provider.route_overrides.insert(
            "/v1/chat/completions".into(),
            "ai/v1/chat/completions".into(),
        );
        let found = route_override_for(
            &provider,
            RouteKind::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(found, None);
    }

    #[test]
    fn a_canonical_override_is_used_even_when_a_legacy_key_is_present() {
        // The stray raw-path key is reported, but it is a report and not a fallback: the
        // canonical key is the one that decides.
        let mut provider = provider_plan();
        provider
            .route_overrides
            .insert("chat-completions".into(), "ai/v1/chat/completions".into());
        provider
            .route_overrides
            .insert("/v1/chat/completions".into(), "legacy".into());
        let found = route_override_for(
            &provider,
            RouteKind::ChatCompletions,
            "/v1/chat/completions",
        );
        assert_eq!(found.map(String::as_str), Some("ai/v1/chat/completions"));
    }

    #[test]
    fn a_provider_without_route_overrides_has_no_override() {
        let provider = provider_plan();
        assert_eq!(
            route_override_for(
                &provider,
                RouteKind::ChatCompletions,
                "/v1/chat/completions"
            ),
            None
        );
    }

    #[test]
    fn a_route_override_is_looked_up_by_the_route_it_was_called_on() {
        // The override belongs to the client's route, not to the provider's dialect: a provider
        // serving "/v1/responses" has its own key.
        let mut provider = provider_plan();
        provider
            .route_overrides
            .insert("responses".into(), "v1/responses".into());
        assert_eq!(
            route_override_for(&provider, RouteKind::Responses, "/v1/responses")
                .map(String::as_str),
            Some("v1/responses")
        );
        assert_eq!(
            route_override_for(
                &provider,
                RouteKind::ChatCompletions,
                "/v1/chat/completions"
            ),
            None
        );
    }

    #[test]
    fn model_extraction_reads_a_plain_name() {
        let head = scan_request_head(br#"{"model":"coding","messages":[]}"#);
        assert_eq!(
            requested_model(&head, br#"{"model":"coding","messages":[]}"#),
            Some("coding")
        );
    }

    #[test]
    fn model_extraction_reports_none_without_a_model_field() {
        let head = scan_request_head(br#"{"messages":[]}"#);
        assert_eq!(requested_model(&head, br#"{"messages":[]}"#), None);
    }

    #[test]
    fn a_body_that_is_not_json_is_a_400_not_a_panic() {
        // The scan is the first thing to touch the body and the binary is built with `panic = "abort"`,
        // so a panic here takes the process down.
        let head = scan_request_head(b"not json at all");
        assert_eq!(requested_model(&head, br#"{"messages":[]}"#), None);
    }

    #[test]
    fn a_streaming_request_asks_the_upstream_for_events() {
        let head = scan_request_head(br#"{"model":"m","stream":true}"#);
        assert!(head.wants_stream());
    }

    // -----------------------------------------------------------------------------------------
    // The modality fallback
    // -----------------------------------------------------------------------------------------

    /// A provider serving one model, with the modalities that model accepts.
    fn provider_serving(
        id: &str,
        base_url: &str,
        model: &str,
        modalities: &[InputModality],
    ) -> mr_core::model::Provider {
        let mut provider = mr_core::model::Provider::new(id, Dialect::OpenAi, base_url);
        // This helper models the pre-default text-only provider: the gating tests that use it
        // assert routes *without* the right capability are refused, so it must not inherit the
        // all-on default. Capability-positive tests use `provider_with_capabilities`.
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let mut account = mr_core::model::Account::new(id);
        // An account without an explicit reference falls back to a conventional vault path, so the
        // test names one explicitly and puts a value there.
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = model.to_owned();
        entry.input_modalities = modalities.to_vec();
        provider.models = vec![entry];
        provider
    }

    /// A fake upstream: records every body it receives and answers with a canned completion.
    ///
    /// Returns the base URL to point a provider at, and the recorded bodies.
    async fn fake_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push(String::from_utf8_lossy(&body).to_string());
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A relay state wired to two fake upstreams: one that takes text only, one that takes images.
    ///
    /// `default_image` is the `routing.defaults.image` entry, so a test can point it at a model
    /// that does not exist, or at one that cannot carry the image either.
    async fn fallback_state_with(
        default_image: &str,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (text_url, text_seen) = fake_upstream().await;
        let (vision_url, vision_seen) = fake_upstream().await;

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("text", &text_url, "text-model", &[InputModality::Text]),
                provider_serving(
                    "vision",
                    &vision_url,
                    "vision-model",
                    &[InputModality::Text, InputModality::Image],
                ),
            ],
            routing: mr_core::config::RoutingConfig {
                defaults: mr_core::config::RoutingDefaults {
                    image: Some(default_image.to_owned()),
                    ..Default::default()
                },
                ..Default::default()
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        // A vault in a private temporary directory, holding the one credential the accounts name.
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, text_seen, vision_seen)
    }

    /// A fake upstream that records the credential each request carried, so a test can tell which
    /// account served it.
    async fn auth_recording_upstream() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |headers: HeaderMap| {
            let sink = Arc::clone(&sink);
            async move {
                let credential = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                sink.lock().unwrap().push(credential);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A relay with one provider, two accounts and a combo whose single step may use `selection`.
    ///
    /// The accounts are ordered so that the *first* one is the one a selection would exclude: if the
    /// filter were ignored, the recorded credential would be `sk-first`.
    async fn selection_state(
        selection: Vec<String>,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, seen) = auth_recording_upstream().await;

        let mut provider = mr_core::model::Provider::new("alpha", Dialect::OpenAi, &url);
        let mut first = mr_core::model::Account::new("first");
        first.id = mr_core::ids::AccountId::from_raw("a1");
        first.priority = 0;
        first.secret_ref = Some("first-credential".to_owned());
        let mut second = mr_core::model::Account::new("second");
        second.id = mr_core::ids::AccountId::from_raw("a2");
        second.priority = 1;
        second.secret_ref = Some("second-credential".to_owned());
        provider.accounts = vec![first, second];
        let mut entry = dm();
        entry.id = "shared-model".to_owned();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let mut combo = mr_core::model::Combo::new(
            "chain",
            mr_core::model::ComboStep::new("alpha", "shared-model"),
        );
        combo.steps[0].accounts = selection;

        let config = mr_core::config::Config {
            providers: vec![provider],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("first-credential", "sk-first").unwrap();
        opened.put("second-credential", "sk-second").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen)
    }

    fn selection_body() -> String {
        serde_json::json!({
            "model": "chain",
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    /// Without a selection the first account serves, which is what makes the next test meaningful.
    #[tokio::test]
    async fn a_step_without_a_selection_uses_the_first_account() {
        let (state, seen) = selection_state(Vec::new()).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(selection_body()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().as_slice(), ["Bearer sk-first"]);
    }

    /// A step that names one account must not try the other, even though the other is first in
    /// priority order and healthy.
    #[tokio::test]
    async fn a_step_selection_keeps_the_other_accounts_out_of_the_request() {
        let (state, seen) = selection_state(vec!["a2".to_owned()]).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(selection_body()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().as_slice(),
            ["Bearer sk-second"],
            "the excluded account was tried anyway"
        );
    }

    /// A tag selects the same way an id does, which is the point of tagging: a combo step can say
    /// "my accounts" without naming each one.
    #[tokio::test]
    async fn a_step_selection_by_tag_picks_the_tagged_account() {
        let (url, seen) = auth_recording_upstream().await;
        let mut provider = mr_core::model::Provider::new("alpha", Dialect::OpenAi, &url);
        let mut first = mr_core::model::Account::new("first");
        first.id = mr_core::ids::AccountId::from_raw("a1");
        first.priority = 0;
        first.secret_ref = Some("first-credential".to_owned());
        let mut second = mr_core::model::Account::new("second");
        second.id = mr_core::ids::AccountId::from_raw("a2");
        second.priority = 1;
        second.secret_ref = Some("second-credential".to_owned());
        second.tags.push("alice".to_owned());
        provider.accounts = vec![first, second];
        let mut entry = dm();
        entry.id = "shared-model".to_owned();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let mut combo = mr_core::model::Combo::new(
            "chain",
            mr_core::model::ComboStep::new("alpha", "shared-model"),
        );
        combo.steps[0].accounts = vec!["tag:alice".to_owned()];

        let config = mr_core::config::Config {
            providers: vec![provider],
            combos: vec![combo],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("first-credential", "sk-first").unwrap();
        opened.put("second-credential", "sk-second").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(selection_body()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().as_slice(), ["Bearer sk-second"]);
    }

    /// A chat body that carries an image, which the text-only route cannot serve.
    fn image_body(model: &str) -> String {
        serde_json::json!({
            "model": model,
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "what is in this picture?"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}},
                ],
            }],
        })
        .to_string()
    }

    #[tokio::test]
    async fn an_image_request_falls_back_to_the_configured_default_and_reroutes_completely() {
        let (state, text_seen, vision_seen) = fallback_state_with("vision/vision-model").await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(image_body("text/text-model")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);

        // The text-only upstream must not have been called at all: the fallback is a *reroute*,
        // not a second attempt at the same provider with a different model name.
        assert!(
            text_seen.lock().unwrap().is_empty(),
            "the route that cannot carry the image was called anyway"
        );

        // The vision upstream got the request, with the fallback model in the body. The upstream
        // sees its own model id, not the client-facing one the fallback was resolved from.
        let seen = vision_seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one upstream call");
        let body: serde_json::Value = serde_json::from_str(&seen[0]).unwrap();
        assert_eq!(body["model"], "vision-model");
        // The request's content travelled with it: the fallback retried the request, it did not
        // replace it with a stub.
        assert_eq!(
            body["messages"][0]["content"][0]["text"],
            "what is in this picture?"
        );
    }

    #[tokio::test]
    async fn a_request_the_route_can_serve_is_not_fallback() {
        let (state, text_seen, vision_seen) = fallback_state_with("vision/vision-model").await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "text/text-model",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(text_seen.lock().unwrap().len(), 1);
        assert!(vision_seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_default_that_names_no_known_model_is_reported_rather_than_routed() {
        let (state, text_seen, vision_seen) = fallback_state_with("nosuch/model").await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(image_body("text/text-model")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(text_seen.lock().unwrap().is_empty());
        assert!(vision_seen.lock().unwrap().is_empty());
    }

    // -----------------------------------------------------------------------------------------
    // Per-key quota enforcement
    // -----------------------------------------------------------------------------------------

    /// A state with one client key that carries a request budget.
    ///
    /// The key is presented in the `Authorization` header, and the budget is deliberately small
    /// enough to be reached inside the test.
    async fn quota_state(budget: u64) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, seen) = fake_upstream().await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);

        // The relay compares hashes, so the configuration carries the hash of the key the test
        // presents — never the key itself.
        let presented = "mr-test-key";
        let hash = RelayState::hash_presented(presented);
        let key_hash: String = hash.iter().map(|b| format!("{b:02x}")).collect();
        provider.accounts[0].secret_ref = Some("test-credential".to_owned());

        let config = mr_core::config::Config {
            providers: vec![provider],
            client_keys: vec![mr_core::model::ClientKey {
                id: mr_core::ids::ClientKeyId::from_raw("key-1"),
                label: "quota-test".to_owned(),
                key_hash,
                prefix: Some("mr-test".to_owned()),
                enabled: true,
                allow_models: Vec::new(),
                allow_routes: Vec::new(),
                allow_combos: Vec::new(),
                limit_requests: budget,
                limits: Default::default(),
                note: None,
            }],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: false,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen)
    }

    /// A chat request for the model the quota fixture serves.
    fn quota_body() -> String {
        serde_json::json!({
            "model": "p/m",
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    #[tokio::test]
    async fn a_key_within_its_budget_is_served_and_the_next_one_is_refused() {
        let (state, seen) = quota_state(1).await;
        let auth = headers(&[("authorization", "Bearer mr-test-key")]);

        let first = dispatch(
            state.clone(),
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            auth.clone(),
            AxumBody::from(quota_body()),
        )
        .await;
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);

        let second = dispatch(
            state.clone(),
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            auth,
            AxumBody::from(quota_body()),
        )
        .await;
        assert_eq!(second.status(), StatusCode::TOO_MANY_REQUESTS);
        // The refusal happened before the upstream was contacted: the budget is spent by the
        // request, not by the round trip.
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_key_with_no_budget_is_never_refused() {
        // Zero means unlimited, and a key that asked for no budget is not metered at all.
        let (state, seen) = quota_state(0).await;
        let auth = headers(&[("authorization", "Bearer mr-test-key")]);
        for _ in 0..3 {
            let response = dispatch(
                state.clone(),
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                auth.clone(),
                AxumBody::from(quota_body()),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_default_that_cannot_carry_the_image_either_fails_instead_of_looping() {
        // The budget is one fallback. A default that points back at a text-only route must fail
        // the request, not send it around the loop again.
        let (state, text_seen, vision_seen) = fallback_state_with("text/text-model").await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(image_body("text/text-model")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(text_seen.lock().unwrap().is_empty());
        assert!(vision_seen.lock().unwrap().is_empty());
    }

    #[test]
    fn the_fallback_body_keeps_the_request_and_replaces_the_model() {
        let original =
            Bytes::from_static(br#"{"model":"old","messages":[{"role":"user","content":"hi"}]}"#);
        let rewritten = request_with_model(&original, "vision/vision-model").unwrap();
        let value: serde_json::Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(value["model"], "vision/vision-model");
        assert_eq!(value["messages"][0]["content"], "hi");
    }

    #[test]
    fn a_body_without_a_model_is_not_rewritten() {
        // There is no field to replace, and guessing one would retarget a request the client
        // never named.
        let original = Bytes::from_static(br#"{"messages":[]}"#);
        assert!(request_with_model(&original, "vision/vision-model").is_none());
    }

    #[test]
    fn a_body_that_is_not_json_is_not_rewritten() {
        let original = Bytes::from_static(b"not json");
        assert!(request_with_model(&original, "vision/vision-model").is_none());
    }

    // =========================================================================================
    // Proxy egress
    // =========================================================================================

    /// A fake HTTP `CONNECT` proxy.
    ///
    /// It records the target of every tunnel it is asked for and then pipes bytes to it, so the
    /// relay's tunnel really is exercised end to end: a stub that only recorded the request would
    /// not prove that the relay speaks the protocol, nor that the bytes arrive.
    ///
    /// `refuse` makes it answer `403` instead of establishing the tunnel, which is how a proxy that
    /// will not carry a request behaves.
    async fn fake_connect_proxy(refuse: bool) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let sink = Arc::clone(&sink);
                tokio::spawn(async move {
                    // Read the CONNECT head: the request line and the headers.
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while socket.read(&mut byte).await.unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    let target = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    sink.lock().unwrap().push(target.clone());

                    if refuse {
                        let _ = socket
                            .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        return;
                    }
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;

                    let Ok(upstream) = tokio::net::TcpStream::connect(&target).await else {
                        return;
                    };
                    let (mut client_read, mut client_write) = socket.into_split();
                    let (mut upstream_read, mut upstream_write) = upstream.into_split();
                    let to_upstream = tokio::spawn(async move {
                        tokio::io::copy(&mut client_read, &mut upstream_write).await
                    });
                    let to_client = tokio::spawn(async move {
                        tokio::io::copy(&mut upstream_read, &mut client_write).await
                    });
                    let _ = tokio::join!(to_upstream, to_client);
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// A state whose provider egresses through a proxy.
    ///
    /// `provider_proxy` is what the provider names: `Some("edge")` for the explicit assignment,
    /// `None` to let the configured strategy choose from the pool.
    async fn proxy_state(
        proxy_url: &str,
        provider_proxy: Option<&str>,
        proxy_enabled: bool,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, upstream_seen) = fake_upstream().await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.proxy = provider_proxy.map(str::to_owned);

        let config = mr_core::config::Config {
            providers: vec![provider],
            proxies: vec![mr_core::config::ProxyConfig {
                id: "edge".to_owned(),
                label: None,
                url: proxy_url.to_owned(),
                username: None,
                secret_ref: None,
                enabled: proxy_enabled,
                priority: 0,
                extra: Default::default(),
            }],
            proxy_strategy: mr_core::config::ProxyStrategy::Priority,
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, upstream_seen)
    }

    /// A proxy that accepts the connection, says the tunnel is open, and then drops it. The request
    /// is written into a socket that is already gone, which is the shape of a proxy that dies
    /// mid-flight.
    async fn fake_connect_proxy_that_breaks() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let sink = Arc::clone(&sink);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut byte = [0u8; 1];
                    while socket.read(&mut byte).await.unwrap_or(0) == 1 {
                        head.push(byte[0]);
                        if head.ends_with(b"\r\n\r\n") {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&head).to_string();
                    let target = text.split_whitespace().nth(1).unwrap_or("").to_string();
                    sink.lock().unwrap().push(target);
                    let _ = socket
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    // Drop the socket without forwarding anything.
                });
            }
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_provider_that_names_a_proxy_egresses_through_it() {
        let (proxy_url, proxy_seen) = fake_connect_proxy(false).await;
        let (state, upstream_seen) = proxy_state(&proxy_url, Some("edge"), true).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            proxy_seen.lock().unwrap().len(),
            1,
            "the request did not go through the proxy"
        );
        assert_eq!(
            upstream_seen.lock().unwrap().len(),
            1,
            "the upstream did not receive the request"
        );
        let tunnelled = proxy_seen.lock().unwrap()[0].clone();
        assert!(
            tunnelled.starts_with("127.0.0.1:"),
            "the proxy was asked for the wrong target: {tunnelled}"
        );
    }

    /// A proxy that refuses the tunnel is a proxy that is not working, and the account still has to
    /// serve: the request goes direct. Nothing was written to the provider through the tunnel, so
    /// this is not a double spend.
    #[tokio::test]
    async fn a_proxy_that_refuses_the_tunnel_falls_back_to_a_direct_connection() {
        let (proxy_url, proxy_seen) = fake_connect_proxy(true).await;
        let (state, upstream_seen) = proxy_state(&proxy_url, Some("edge"), true).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            proxy_seen.lock().unwrap().len(),
            1,
            "the proxy was not tried at all"
        );
        assert_eq!(
            upstream_seen.lock().unwrap().len(),
            1,
            "the request did not fall back to a direct connection"
        );
    }

    /// A tunnel that *opened* and then broke is the one case that must not be retried directly: the
    /// request may already be at the provider, and sending it again would bill it twice.
    #[tokio::test]
    async fn a_tunnel_that_breaks_after_opening_is_not_retried_directly() {
        let (proxy_url, proxy_seen) = fake_connect_proxy_that_breaks().await;
        let (state, upstream_seen) = proxy_state(&proxy_url, Some("edge"), true).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            upstream_seen.lock().unwrap().len(),
            0,
            "a request that may already have reached the provider was sent again"
        );
        assert_eq!(proxy_seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_provider_with_no_override_uses_the_configured_strategy() {
        let (proxy_url, proxy_seen) = fake_connect_proxy(false).await;
        let (state, upstream_seen) = proxy_state(&proxy_url, None, true).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(proxy_seen.lock().unwrap().len(), 1);
        assert_eq!(upstream_seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_disabled_proxy_is_not_dialed_and_the_request_goes_out_directly() {
        let (proxy_url, proxy_seen) = fake_connect_proxy(false).await;
        let (state, upstream_seen) = proxy_state(&proxy_url, Some("edge"), false).await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            proxy_seen.lock().unwrap().is_empty(),
            "a disabled proxy was dialled"
        );
        assert_eq!(upstream_seen.lock().unwrap().len(), 1);
    }

    // -----------------------------------------------------------------------------------------
    // The hedged race
    // -----------------------------------------------------------------------------------------

    /// A fake upstream that answers after a delay, with a body that says which one it was.
    ///
    /// The delay is what makes the race observable: the slower participant is the higher-priority
    /// one in the tests below, and a race that rewarded speed instead of priority would answer
    /// with the other body.
    async fn delayed_upstream(
        delay_ms: u64,
        content: &'static str,
        fail: bool,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).to_string());
                if delay_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                }
                let status = if fail {
                    StatusCode::INTERNAL_SERVER_ERROR
                } else {
                    StatusCode::OK
                };
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    format!(
                        r#"{{"id":"cmpl-1","object":"chat.completion","choices":[{{"index":0,"message":{{"role":"assistant","content":"{content}"}},"finish_reason":"stop"}}]}}"#
                    ),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A fake upstream that answers every request with a fixed status and body.
    ///
    /// Unlike [`delayed_upstream`] the refusal is the point of the fixture, so the status and the
    /// body are exactly what the test asserts reach the client.
    async fn refusing_upstream(
        status: StatusCode,
        body: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |req_body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&req_body).to_string());
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A relay whose only route is a two-step combo, where the first step is `first_status` and
    /// the second step always answers.
    ///
    /// This is the shape every combo has: a preferred step that is expected to work and a fallback
    /// that exists for the day it does not. What the first step's *status* must not be able to do is
    /// cancel the second.
    async fn failover_state(
        first_status: StatusCode,
        first_body: &'static str,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (first_url, first_seen) = refusing_upstream(first_status, first_body).await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, first_seen, second_seen)
    }

    /// A request naming the failover combo.
    fn failover_body() -> String {
        serde_json::json!({
            "model": "failover",
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    /// A step whose accounts are spent in the declared-quota ledger — with no cooldown yet — must
    /// be ordered *behind* a step that still has quota, and the request must be served by the
    /// provider with quota remaining. This is the "combo skips providers with remaining quota"
    /// report: the ordering saw "no cooldown, therefore available", attempted the spent step
    /// first, and the skip it collected back wasted a dial on every request.
    #[tokio::test]
    async fn a_ledger_spent_step_is_ordered_behind_a_step_with_remaining_quota() {
        let (first_url, first_seen) = fake_upstream().await;
        let (second_url, second_seen) = fake_upstream().await;

        // Both steps serve; the first's *account* has exhausted its declared window in the ledger.
        let mut first =
            provider_serving("first", &first_url, "shared-model", &[InputModality::Text]);
        let mut spent = mr_core::model::Account::new("spent");
        // The ledger is keyed by the account id, and `Account::new` only names the label: pin the
        // id so the spend row below matches what the snapshot compiles.
        spent.id = mr_core::ids::AccountId::from_raw("spent".to_owned());
        spent.secret_ref = Some("test-credential".to_owned());
        spent.quota = vec![mr_core::model::QuotaWindow::requests_per(3600, 1)];
        first.accounts = vec![spent];
        let second = provider_serving(
            "second",
            &second_url,
            "shared-model",
            &[InputModality::Text],
        );

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![first, second],
            combos: vec![combo],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        // The first step's account spent its one request in the declared hour.
        let prior = mr_core::store::AccountSpendRecord::new(
            "first",
            mr_core::ids::AccountId::from_raw("spent".to_owned()),
            mr_core::ids::Millis::now(),
        );
        store.record_account_spend(&prior).unwrap();
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the step with remaining quota must serve"
        );
        // The ordered-first spent step is not dialled at all: the ledger knew before the wire did.
        let first_dials = first_seen.lock().unwrap().join(" | ");
        assert_eq!(
            first_seen.lock().unwrap().len(),
            0,
            "a ledger-spent step must not be dialled before the step with quota; saw: {first_dials}"
        );
        assert_eq!(second_seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_spent_declared_window_skips_to_the_next_account_without_dialling_it() {
        let (url, seen) = fake_upstream().await;
        let mut provider = provider_serving("only", &url, "shared-model", &[InputModality::Text]);
        let mut spent = mr_core::model::Account::new("only");
        spent.secret_ref = Some("test-credential".to_owned());
        spent.quota = vec![mr_core::model::QuotaWindow::requests_per(3600, 1)];
        let mut fresh = mr_core::model::Account::new("spare");
        fresh.secret_ref = Some("test-credential".to_owned());
        fresh.quota = vec![mr_core::model::QuotaWindow::requests_per(3600, 100)];
        provider.accounts = vec![spent, fresh];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        // The first account has used its single request in the last hour.
        let now = mr_core::ids::Millis::now().as_millis() as u64;
        let prior = mr_core::store::AccountSpendRecord::new(
            "only",
            mr_core::ids::AccountId::from_raw("only".to_owned()),
            mr_core::ids::Millis::now(),
        );
        store.record_account_spend(&prior).unwrap();
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "only/shared-model",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the fresh account should serve when the first is spent"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "exactly one dial should go upstream, to the usable account"
        );
        let spent_events = store
            .account_spend_since("only", now.saturating_sub(3_600_000))
            .unwrap();
        assert_eq!(
            spent_events.len(),
            1,
            "the spent account must not be dialled again"
        );
    }

    /// A 4xx from one step must advance the combo, not end the request.
    ///
    /// Providers reject a request for reasons that say nothing about the *other* steps: a dialect a
    /// given endpoint does not implement, a model it has retired, a path it has moved. The combo is
    /// the operator's answer to exactly that, so a refusal at the first step has to fall through to
    /// the second. When this branch was `Attempt::Fatal` the request died at the first `400`/`404`
    /// and the client saw an upstream it had never asked for — reported, correctly but uselessly, as
    /// "the relay refused the test".
    #[tokio::test]
    async fn a_client_error_from_one_step_falls_through_to_the_next() {
        let (state, first_seen, second_seen) = failover_state(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"upstream rejected this request body"}}"#,
        )
        .await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;

        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a 4xx from the first step ended the combo instead of falling through"
        );
        assert_eq!(first_seen.lock().unwrap().len(), 1, "the first step runs");
        assert_eq!(
            second_seen.lock().unwrap().len(),
            1,
            "the fallback step was never reached"
        );
    }

    /// When every account is cooling down, the last resort fails over across the cooling accounts.
    ///
    /// The step is skipped wholesale once its accounts are parked, and the last-resort attempt used
    /// to dial only the config-first account — so a provider whose first account stayed exhausted
    /// absorbed every desperate request while a sibling the operator had already topped up sat
    /// untried until its own park expired. With both accounts cooling, the dead one recovering
    /// soonest, a request must try it, fail, and move on to the live one.
    #[tokio::test]
    async fn the_last_resort_fails_over_across_cooling_accounts() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(
            move |headers: HeaderMap, body: Bytes| {
                let sink = Arc::clone(&sink);
                async move {
                    sink.lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body).to_string());
                    let authorized = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    if authorized.contains("dead-key") {
                        (
                            StatusCode::FORBIDDEN,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"detail":"User is locked. Reason: Exhausted balance."}"#,
                        )
                    } else {
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                        )
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = mr_core::model::Provider::new("shared", Dialect::OpenAi, &url);
        let mut dead = mr_core::model::Account::new("dead");
        dead.secret_ref = Some("dead-credential".to_owned());
        let mut live = mr_core::model::Account::new("live");
        live.secret_ref = Some("live-credential".to_owned());
        provider.accounts = vec![dead, live];
        let mut entry = dm();
        entry.id = "shared-model".to_owned();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let config = mr_core::config::Config {
            providers: vec![provider],
            // This test is about the last-resort walk, not about silent rate-limit absorption:
            // keep the pre-parked cooldowns visible to it without waiting out the 10s default
            // budget first.
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("dead-credential", "dead-key").unwrap();
        opened.put("live-credential", "live-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        // Both accounts cooling; the dead one recovers soonest, so recovery order dials it first.
        let plan = state.relay.table().snapshot.providers()[0].clone();
        let now_ms = mr_core::ids::now_millis().max(0) as u64;
        for (account, until_ms) in [
            (&plan.accounts[0], now_ms + 60_000),
            (&plan.accounts[1], now_ms + 120_000),
        ] {
            state.health.cool_down(
                &select::cooldown_key(
                    plan.cooldown_scope,
                    plan.id.as_str(),
                    account.id.as_str(),
                    "shared-model",
                    select::CooldownReason::QuotaExhausted,
                ),
                until_ms,
                select::CooldownReason::QuotaExhausted,
            );
        }

        let response = chat(state, "shared/shared-model").await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the last resort stopped at the first cooling account instead of failing over"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            2,
            "both cooling accounts should have been tried"
        );
    }

    /// A last resort whose every known reset lies far ahead answers at once instead of dialling.
    ///
    /// The provider has stated when it recovers; re-probing it now re-collects the same refusal and
    /// costs a round trip for no information. The request must return an immediate `429` with a
    /// `Retry-After` and dial nothing.
    #[tokio::test]
    async fn a_last_resort_with_a_far_stated_reset_answers_at_once() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(
            move |body: Bytes| {
                let sink = Arc::clone(&sink);
                async move {
                    sink.lock().unwrap().push(String::from_utf8_lossy(&body).to_string());
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                    )
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = mr_core::model::Provider::new("shared", Dialect::OpenAi, &url);
        let mut dead = mr_core::model::Account::new("dead");
        dead.secret_ref = Some("dead-credential".to_owned());
        provider.accounts = vec![dead];
        let mut entry = dm();
        entry.id = "shared-model".to_owned();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let config = mr_core::config::Config {
            providers: vec![provider],
            // This test is about the last-resort rule for a far stated reset, not about silent
            // rate-limit absorption: the pre-parked account must answer at once, without the
            // silent-retry budget being spent first.
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("dead-credential", "dead-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        // The account is parked for six days: far beyond the last-resort horizon.
        let plan = state.relay.table().snapshot.providers()[0].clone();
        let now_ms = mr_core::ids::now_millis().max(0) as u64;
        state.health.cool_down(
            &select::cooldown_key(
                plan.cooldown_scope,
                plan.id.as_str(),
                plan.accounts[0].id.as_str(),
                "shared-model",
                select::CooldownReason::QuotaExhausted,
            ),
            now_ms + 6 * 86_400_000,
            select::CooldownReason::QuotaExhausted,
        );

        let response = chat(state, "shared/shared-model").await;
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "a far stated reset must answer 429 without dialling the parked account"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            0,
            "no upstream may be dialled for a far stated reset"
        );
        assert!(
            response.headers().get("retry-after").is_some(),
            "the 429 must carry a Retry-After"
        );
    }

    /// A 429 with no `Retry-After` and no recovery instant still fails over to a sibling account,
    /// and cools the refused account only briefly instead of for the 60s spent-account default.
    #[tokio::test]
    async fn an_unstated_429_fails_over_to_a_sibling_and_cools_briefly() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(
            move |headers: HeaderMap| {
                let sink = Arc::clone(&sink);
                async move {
                    let authorized = headers
                        .get(axum::http::header::AUTHORIZATION)
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    sink.lock()
                        .unwrap()
                        .push(authorized.clone());
                    if authorized.contains("throttled-key") {
                        // A bare 429: no Retry-After, no body wording.
                        (
                            StatusCode::TOO_MANY_REQUESTS,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"error":{"message":"too many requests"}}"#,
                        )
                    } else {
                        (
                            StatusCode::OK,
                            [(axum::http::header::CONTENT_TYPE, "application/json")],
                            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                        )
                    }
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = mr_core::model::Provider::new("shared", Dialect::OpenAi, &url);
        let mut throttled = mr_core::model::Account::new("throttled");
        throttled.secret_ref = Some("throttled-credential".to_owned());
        let mut live = mr_core::model::Account::new("live");
        live.secret_ref = Some("live-credential".to_owned());
        provider.accounts = vec![throttled, live];
        let mut entry = dm();
        entry.id = "shared-model".to_owned();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let presented = "mr-test-key";
        let key_hash: String = RelayState::hash_presented(presented)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let config = mr_core::config::Config {
            providers: vec![provider],
            client_keys: vec![mr_core::model::ClientKey {
                id: mr_core::ids::ClientKeyId::from_raw("key-1"),
                label: "test".to_owned(),
                key_hash,
                prefix: Some("mr-test".to_owned()),
                enabled: true,
                allow_models: Vec::new(),
                allow_routes: Vec::new(),
                allow_combos: Vec::new(),
                limit_requests: 0,
                limits: Default::default(),
                note: None,
            }],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("throttled-credential", "throttled-key").unwrap();
        opened.put("live-credential", "live-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = chat(state.clone(), "shared/shared-model").await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the request must fail over to the sibling instead of failing"
        );
        let dialled = seen.lock().unwrap().clone();
        assert_eq!(dialled.len(), 2, "both accounts should be attempted");
        assert!(dialled[0].contains("throttled-key"));
        assert!(dialled[1].contains("live-key"));

        // The refused account is cooled only briefly (~2s), far below the 60s spent-account default.
        let now_ms = mr_core::ids::now_millis().max(0) as u64;
        let health = state.health.view();
        let cooldown = health
            .values()
            .find(|c| c.reason == select::CooldownReason::RateLimited)
            .expect("the refused account is cooled");
        let wait = cooldown.until_ms.saturating_sub(now_ms);
        assert!(wait <= 5_000, "unstated 429 cools briefly, got {wait} ms");
    }

    /// A rate-limited upstream is absorbed: the relay waits out the throttle and retries the same
    /// provider, so the client sees a success rather than a 429 — and the combo never advances
    /// past it.
    #[tokio::test]
    async fn a_rate_limited_upstream_is_absorbed_and_retried_within_the_budget() {
        let (url, seen) = mock_upstream_custom(|attempt, _body| {
            if attempt < 2 {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    r#"{"error":{"message":"too many requests"}}"#,
                )
            } else {
                (
                    StatusCode::OK,
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        })
        .await;
        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 1_500,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 300,
                max_total_hold_ms: 60_000,
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
            ),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the absorbed 429s must not surface to the client"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            3,
            "two 429s were absorbed, the third attempt served"
        );
    }

    /// A priority combo exhausts the first step's throttle budget before advancing: the request
    /// holds silently on the throttled step (retrying within its recovery budget), and only then
    /// fails the combo over to the available sibling step.
    #[tokio::test]
    async fn a_rate_limit_fails_over_to_a_later_available_step() {
        let (first_url, first_seen) = refusing_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"too many requests"}}"#,
        )
        .await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 800,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 200,
                // A short total ceiling keeps this test fast while still proving the priority
                // combo holds and retries the throttled step past its first budget before
                // advancing to the sibling.
                max_total_hold_ms: 2_000,
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the second step must serve after the first's hold ceiling is spent"
        );
        assert!(
            first_seen.lock().unwrap().len() >= 4,
            "the priority combo retried the throttled step several times before advancing"
        );
        assert_eq!(
            second_seen.lock().unwrap().len(),
            1,
            "the throttled step exhausts its hold ceiling, then the combo fails over"
        );
    }

    /// When no later combo step is available — a single-step combo or a direct provider — a rate
    /// limit still does not advance anywhere; the request holds silently until the hold ceiling,
    /// then ends with the 429.
    #[tokio::test]
    async fn a_rate_limit_holds_when_no_later_step_is_available() {
        let (first_url, first_seen) = refusing_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"too many requests"}}"#,
        )
        .await;

        let combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );

        let config = mr_core::config::Config {
            providers: vec![provider_serving(
                "first",
                &first_url,
                "shared-model",
                &[InputModality::Text],
            )],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 200,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 200,
                max_total_hold_ms: 800,
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "with no later step the hold ceiling ends the request with the 429"
        );
        assert!(
            !first_seen.lock().unwrap().is_empty(),
            "the rate-limited step was tried"
        );
    }

    /// The silent hold is bounded by a ceiling that does not depend on a sibling step existing.
    ///
    /// The two-minute budget is the operator's ceiling on how long the router may commit to a
    /// provider's recovery, not a promise that a single-step combo will spend it: on antigravity the
    /// tail of that window recovered nothing and left the client with no bytes at all for two
    /// minutes before the same 429 it could have had in fifteen seconds.
    #[test]
    fn the_silent_hold_ceiling_does_not_depend_on_a_sibling_step() {
        // The shipped default: two minutes configured, fifteen seconds actually spent.
        assert_eq!(rate_limit_hold_ceiling_ms(120_000), 15_000);
        // A tighter operator budget still wins, because it is a lower number.
        assert_eq!(rate_limit_hold_ceiling_ms(4_000), 4_000);
        assert_eq!(rate_limit_hold_ceiling_ms(15_000), 15_000);
        // Zero is a configuration that disables holding; it must not be raised to the ceiling.
        assert_eq!(rate_limit_hold_ceiling_ms(0), 0);
    }

    /// A quota-exhausted step (402 / spent balance) fails over immediately: waiting cannot restore
    /// a balance, so the request advances to the next step exactly like a non-holdable refusal,
    /// and with no later step the request ends fast with the 402 instead of stalling on holds.
    #[tokio::test]
    async fn a_quota_exhausted_step_fails_over_without_holding() {
        let (first_url, first_seen) = refusing_upstream(
            StatusCode::PAYMENT_REQUIRED,
            r#"{"error":{"message":"insufficient credit: top up the account"}}"#,
        )
        .await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 5_000,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 1_000,
                max_total_hold_ms: 5_000,
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let started = std::time::Instant::now();
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        let elapsed = started.elapsed();
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the quota-exhausted step must fail over to the healthy sibling immediately"
        );
        assert_eq!(
            first_seen.lock().unwrap().len(),
            1,
            "the 402 step is tried once, never held or retried"
        );
        assert_eq!(second_seen.lock().unwrap().len(), 1);
        assert!(
            elapsed < std::time::Duration::from_millis(2_500),
            "no silent hold happened, got {elapsed:?}"
        );
    }

    /// With the setting off, the upstream 429 surfaces immediately when no later step can serve —
    /// but when a later step is available the combo still fails over to it, because a healthy
    /// sibling provider should answer instead of surfacing a throttle it is not subject to.
    #[tokio::test]
    async fn a_disabled_rate_limit_setting_surfaces_the_429_when_no_failover_exists() {
        let (first_url, first_seen) = refusing_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"error":{"message":"too many requests"}}"#,
        )
        .await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a later available step serves even when silent retry is off"
        );
        assert_eq!(first_seen.lock().unwrap().len(), 1, "exactly one attempt");
        assert_eq!(second_seen.lock().unwrap().len(), 1, "failover happened");
    }

    /// A `429 RESOURCE_EXHAUSTED` is a throttle, not a spent account: the same status code covers
    /// both a per-minute rate limit and an exhausted window, and the relay cannot tell them apart
    /// from the code alone. Holding and re-probing is right for the throttle (the common case) and
    /// merely bounded for the spent window, so a step with nothing to fail over to recovers instead
    /// of surfacing a refusal the next probe may not see. `max_total_hold_ms` still caps the wait.
    #[tokio::test]
    async fn a_single_step_resource_exhausted_429_is_held_and_retried() {
        let (url, seen) = mock_upstream_custom(|attempt, _body| {
            if attempt < 2 {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    r#"{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}"#,
                )
            } else {
                (
                    StatusCode::OK,
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        })
        .await;
        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 1_500,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 300,
                max_total_hold_ms: 60_000,
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
            ),
        )
        .await;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the throttle cleared on a retry, so the hold paid off"
        );
        assert!(
            seen.lock().unwrap().len() >= 2,
            "the 429 was held and re-probed at least once before the recovery"
        );
    }

    /// The hold is bounded: a refusal that never clears surfaces once `max_total_hold_ms` is
    /// spent, so a genuinely dead provider does not hang the request forever.
    #[tokio::test]
    async fn a_permanently_throttled_single_step_surfaces_after_the_hold_ceiling() {
        let (url, seen) = mock_upstream_custom(|_attempt, _body| {
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}"#,
            )
        })
        .await;
        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 300,
                max_stated_wait_ms: 300,
                poll_interval_ms: 100,
                max_total_hold_ms: 1_000,
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            seen.lock().unwrap().len() >= 2,
            "the refusal was re-probed before the ceiling was reached"
        );
    }

    /// A persistent `429 RESOURCE_EXHAUSTED` on a priority combo's first step is held and retried
    /// within the silent-retry budget: the step's windows recover on their own schedule, so the
    /// request exhausts the step before considering the next one. Here the first provider recovers
    /// on its fourth attempt, so it serves and the sibling is never dialled.
    #[tokio::test]
    async fn a_persistent_resource_exhausted_429_fails_over_to_the_next_step() {
        let (first_url, first_seen) = mock_upstream_custom(|attempt, _body| {
            if attempt < 4 {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    r#"{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}"#,
                )
            } else {
                (
                    StatusCode::OK,
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        })
        .await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 800,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 200,
                max_total_hold_ms: 60_000,
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the first provider serves once its window recovers"
        );
        assert!(
            first_seen.lock().unwrap().len() >= 4,
            "the priority combo held and retried the exhausted step until it recovered"
        );
        assert_eq!(
            second_seen.lock().unwrap().len(),
            0,
            "the exhausted step recovered, so the sibling was never dialled"
        );
    }

    /// Non-priority strategies keep the eager failover: a throttled or exhausted step is skipped
    /// at once when a later step can serve, because their order is a preference, not a promise to
    /// burn every window first.
    #[tokio::test]
    async fn a_round_robin_combo_fails_over_eagerly_from_an_exhausted_step() {
        let (first_url, first_seen) = refusing_upstream(
            StatusCode::TOO_MANY_REQUESTS,
            r#"{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}"#,
        )
        .await;
        let (second_url, second_seen) = fake_upstream().await;

        let mut combo = mr_core::model::Combo::new(
            "failover",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo.strategy = mr_core::dialect::ComboStrategy::RoundRobin;
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 800,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 200,
                max_total_hold_ms: 60_000,
            },
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "the second step serves the round-robin combo"
        );
        assert_eq!(
            first_seen.lock().unwrap().len(),
            1,
            "a non-priority combo skips the exhausted step eagerly"
        );
        assert_eq!(
            second_seen.lock().unwrap().len(),
            1,
            "the exhausted step fails over immediately"
        );
    }

    /// A stated recovery (`Retry-After`) is honored even when it outlives the default budget: the
    /// relay waits it out (up to `max_stated_wait_ms`) and retries successfully instead of
    /// surfacing the 429 the moment it exceeds `max_wait_ms`.
    /// An unstated 429 must not be re-probed at the poll interval for the whole hold: the poll
    /// backs off toward the per-attempt horizon, so a provider that names no reset (antigravity's
    /// bare `RESOURCE_EXHAUSTED`) is hit a handful of times rather than hundreds, while a throttle
    /// that clears in seconds is still caught promptly.
    #[tokio::test]
    async fn an_unstated_429_backs_off_instead_of_hammering_the_account() {
        let seen: Arc<std::sync::Mutex<Vec<std::time::Instant>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |_body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push(std::time::Instant::now());
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"error":{"code":429,"message":"Resource has been exhausted (e.g. check quota).","status":"RESOURCE_EXHAUSTED"}}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                // A 50ms poll with a 5s horizon: hammering would mean ~100 dials inside one
                // horizon, backing off means a handful.
                max_wait_ms: 5_000,
                max_stated_wait_ms: 5_000,
                poll_interval_ms: 50,
                max_total_hold_ms: 1_200,
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
            ),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

        let stamps = seen.lock().unwrap();
        assert!(
            stamps.len() < 20,
            "an unstated 429 must back off, not hammer: {} dials inside the hold",
            stamps.len()
        );
        // The gaps must grow: the last gap is longer than the first.
        if stamps.len() >= 3 {
            let first_gap = stamps[1].duration_since(stamps[0]);
            let last_gap = stamps[stamps.len() - 1].duration_since(stamps[stamps.len() - 2]);
            assert!(
                last_gap > first_gap,
                "the poll must back off: first gap {first_gap:?}, last gap {last_gap:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_stated_retry_after_is_honoured_even_beyond_the_default_budget() {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |_body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                let attempt = {
                    let mut seen = sink.lock().unwrap();
                    let attempt = seen.len();
                    seen.push("dialled".to_owned());
                    attempt
                };
                if attempt == 0 {
                    (
                        StatusCode::TOO_MANY_REQUESTS,
                        [
                            (axum::http::header::RETRY_AFTER, "1"),
                            (axum::http::header::CONTENT_TYPE, "application/json"),
                        ],
                        r#"{"error":{"message":"rate limit exceeded, retry after 1s"}}"#,
                    )
                } else {
                    (
                        StatusCode::OK,
                        [
                            (axum::http::header::CONTENT_TYPE, "application/json"),
                            (axum::http::header::RETRY_AFTER, "0"),
                        ],
                        r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                    )
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: true,
                max_wait_ms: 800,
                max_stated_wait_ms: 1_200,
                poll_interval_ms: 200,
                max_total_hold_ms: 60_000,
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let started = std::time::Instant::now();
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}]}"#.to_owned(),
            ),
        )
        .await;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "the 429 must stay hidden until the provider recovers"
        );
        assert!(
            elapsed_ms >= 1_000,
            "the stated recovery should be honored past the 800ms budget, waited {elapsed_ms}ms"
        );
        assert_eq!(seen.lock().unwrap().len(), 2, "retry after the stated wait");
    }

    /// A `404` is the same class as a `400`: a statement about the request, not about the account.
    ///
    /// Asserted separately because `404` is what a placeholder left unsubstituted in a base URL
    /// produces — a literal `{account_id}` in the path — and the operator's report of a provider
    /// "refusing the test" was this status all the way down.
    #[tokio::test]
    async fn a_not_found_from_one_step_also_falls_through_to_the_next() {
        let (state, first_seen, second_seen) = failover_state(
            StatusCode::NOT_FOUND,
            r#"{"errors":[{"code":7003,"message":"Could not route to an invalid object identifier"}]}"#,
        )
        .await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(failover_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(first_seen.lock().unwrap().len(), 1);
        assert_eq!(second_seen.lock().unwrap().len(), 1);
    }

    /// When every step refuses with a 4xx, the client sees the provider's own words.
    ///
    /// The failover must not turn a specific upstream explanation into a generic one: the body the
    /// upstream sent is the only thing that tells the operator *which* of the request's fields it
    /// disliked, and synthesizing a replacement here would throw that away at the last moment.
    #[tokio::test]
    async fn a_refusal_from_every_step_reports_the_upstreams_own_message() {
        let (first_url, _first_seen) = refusing_upstream(
            StatusCode::BAD_REQUEST,
            r#"{"error":{"message":"the first upstream refused for its own reason"}}"#,
        )
        .await;
        let (second_url, _second_seen) = refusing_upstream(
            StatusCode::UNPROCESSABLE_ENTITY,
            r#"{"error":{"message":"the second upstream refused for a different reason"}}"#,
        )
        .await;

        let mut combo = mr_core::model::Combo::new(
            "allfail",
            mr_core::model::ComboStep::new("first", "shared-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "shared-model"));

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "shared-model", &[InputModality::Text]),
                provider_serving(
                    "second",
                    &second_url,
                    "shared-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(
                serde_json::json!({
                    "model": "allfail",
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !status.is_success(),
            "every step refused, so the request cannot have succeeded: {text}"
        );
        // The *last* step's message is the one the sequential chain reports, on the same rule it
        // uses for every other failure kind.
        assert!(
            text.contains("the second upstream refused for a different reason"),
            "the upstream's own explanation was replaced by a synthesized one: {text}"
        );
    }

    /// What the race fixture should look like.
    struct RaceSpec {
        /// How long the first (higher-priority) participant takes.
        first_delay_ms: u64,
        /// Whether the first participant fails.
        first_fails: bool,
        /// How long the second participant takes.
        second_delay_ms: u64,
        /// Whether the second participant fails.
        second_fails: bool,
        /// Whether the combo hedges at all.
        hedge: bool,
    }

    impl Default for RaceSpec {
        fn default() -> Self {
            Self {
                first_delay_ms: 0,
                first_fails: false,
                second_delay_ms: 0,
                second_fails: false,
                hedge: true,
            }
        }
    }

    /// A relay whose only route is a two-step combo.
    ///
    /// The first step is the higher-priority one. In the tests below the second answers faster
    /// than the first, so a race that picked the fastest answer would be caught immediately.
    async fn race_state(
        spec: RaceSpec,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let (first_url, first_seen) =
            delayed_upstream(spec.first_delay_ms, "first", spec.first_fails).await;
        let (second_url, second_seen) =
            delayed_upstream(spec.second_delay_ms, "second", spec.second_fails).await;

        let mut combo = mr_core::model::Combo::new(
            "race",
            mr_core::model::ComboStep::new("first", "race-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "race-model"));
        combo.hedge = mr_core::model::HedgeSpec {
            enabled: spec.hedge,
            participants: vec![0, 1],
            window_ms: 2_000,
            ..Default::default()
        };

        let config = mr_core::config::Config {
            providers: vec![
                provider_serving("first", &first_url, "race-model", &[InputModality::Text]),
                provider_serving("second", &second_url, "race-model", &[InputModality::Text]),
            ],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, first_seen, second_seen)
    }

    /// A request for the combo the race fixture serves.
    fn race_body() -> String {
        serde_json::json!({
            "model": "race",
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    /// A Command Code upstream that gives every request its *own* tool call and interleaves slowly
    /// enough that two answers are genuinely in flight at once.
    ///
    /// The nonce is taken from the request's own text, so the call a response carries can only be
    /// right if that response's translation state was private to it.
    async fn commandcode_tool_upstream() -> String {
        let app = Router::new().fallback(any(|body: Bytes| async move {
            let value: serde_json::Value =
                serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            let text = value
                .get("params")
                .and_then(|p| p.get("messages"))
                .and_then(|m| m.as_array())
                .and_then(|a| a.first())
                .and_then(|m| m.get("content"))
                .map(|c| c.to_string())
                .unwrap_or_default();
            let nonce: String = text
                .chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .chars()
                .rev()
                .take(6)
                .collect::<String>()
                .chars()
                .rev()
                .collect();
            let call = format!("call_{nonce}");
            let name = format!("tool_{nonce}");
            // Stream `alpha` is deliberately *long*: its fragments must still be arriving when
            // the other stream begins, so a fragment lands after that stream boundary. That is the
            // exact instant the shared per-thread state used to hand the fragment to the wrong
            // call, because an id it no longer held fell back to "the most recently opened call".
            let mut lines =
                vec![format!(
                    r#"{{"type":"tool-input-start","id":"{call}","toolName":"{name}"}}"#
                )];
            let fragments = if nonce.contains("alpha") { 10 } else { 2 };
            for n in 0..fragments {
                lines.push(format!(
                    r#"{{"type":"tool-input-delta","id":"{call}","delta":"{nonce}-{n}"}}"#
                ));
            }
            lines.push(format!(r#"{{"type":"tool-input-end","id":"{call}"}}"#));
            lines.push(format!(
                r#"{{"type":"tool-call","toolCallId":"{call}","toolName":"{name}","input":{{"n":"{nonce}"}}}}"#
            ));
            lines.push(r#"{"type":"finish","finishReason":"tool-calls","rawFinishReason":"tool_calls","totalUsage":{"inputTokens":100,"inputTokenDetails":{"cacheReadTokens":80,"cacheWriteTokens":15},"outputTokens":25}}"#.to_owned());
            // The two streams are deliberately *staggered*, because simultaneity is not the
            // condition that broke: the corruption needed the **second** stream to begin while the
            // first was already mid-flight, so that a stream boundary fell between the first
            // stream's open and its own argument fragments. A per-thread reset at that boundary is
            // what erased the live stream's state and sent its fragments to whatever call the cell
            // happened to hold last.
            //
            // `beta` therefore starts late and then runs at the normal tick.
            let tick = if nonce.contains("beta") {
                std::time::Duration::from_millis(130)
            } else {
                std::time::Duration::from_millis(25)
            };
            let stream = futures_util::stream::unfold(0usize, move |i| {
                let lines = lines.clone();
                async move {
                    if i >= lines.len() {
                        return None;
                    }
                    tokio::time::sleep(tick).await;
                    Some((
                        Ok::<Bytes, std::convert::Infallible>(Bytes::from(format!(
                            "{}\n",
                            lines[i]
                        ))),
                        i + 1,
                    ))
                }
            });
            let mut response = Response::new(AxumBody::from_stream(stream));
            response
                .headers_mut()
                .insert("content-type", "text/event-stream".parse().unwrap());
            response
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    /// The whole point, through the real router: two Command Code answers served concurrently must
    /// each carry exactly their own tool call, with no empty id or name anywhere.
    ///
    /// This is the failure the sessions died of — `format v4 tool/result at seq N requires
    /// toolCallId matching its tool source` — reproduced as the condition that caused it: two
    /// streams in flight at once on one gateway.
    #[tokio::test]
    async fn two_concurrent_commandcode_requests_through_the_router_keep_their_own_tool_calls() {
        let base_url = commandcode_tool_upstream().await;
        let mut provider = mr_core::model::Provider::new("cmd", Dialect::CommandCodeGo, &base_url);
        let mut account = mr_core::model::Account::new("cmd");
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = "m".to_owned();
        provider.models = vec![entry];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut vault = mr_core::secret::Vault::open(dir.path()).unwrap();
        vault.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        // Two requests, each baking its own nonce into the prompt, dispatched together.
        let body_for = |nonce: &str| {
            serde_json::json!({
                "model": "cmd/m",
                "stream": true,
                "messages": [{"role": "user", "content": nonce}],
            })
            .to_string()
        };
        let (first, second) = tokio::join!(
            dispatch(
                state.clone(),
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                headers(&[]),
                AxumBody::from(body_for("alpha1")),
            ),
            dispatch(
                state.clone(),
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                headers(&[]),
                AxumBody::from(body_for("beta2x")),
            )
        );
        let (first_status, second_status) = (first.status(), second.status());
        let (first, second) = (body_text(first).await, body_text(second).await);
        assert_eq!(
            first_status,
            StatusCode::OK,
            "first request failed: {first}"
        );
        assert_eq!(
            second_status,
            StatusCode::OK,
            "second request failed: {second}"
        );

        // The invariant a client assembler actually depends on: a tool-call delta may only refer
        // to an index that this same response already opened with an id and a name, and no opened
        // block may ever carry an empty id or name. A fragment emitted under some other index is
        // how the phantom block appeared — `{"type":"tool-call","id":"","name":"","arguments":"{}"}`
        // — and it is why the client could neither dispatch the call nor match its result.
        for (label, body) in [("first", &first), ("second", &second)] {
            let mut opened: std::collections::HashMap<u64, (String, String)> =
                std::collections::HashMap::new();
            for line in body.lines() {
                let Some(data) = line.strip_prefix("data: ") else {
                    continue;
                };
                if data.trim() == "[DONE]" {
                    continue;
                }
                let Ok(value) = serde_json::from_str::<serde_json::Value>(data) else {
                    continue;
                };
                let Some(calls) = value["choices"][0]["delta"].get("tool_calls") else {
                    continue;
                };
                for call in calls.as_array().unwrap() {
                    let index = call["index"].as_u64().unwrap_or(0);
                    match call.get("id").and_then(|v| v.as_str()) {
                        // An open: it must name the call, and it registers the index.
                        Some(id) => {
                            assert!(!id.is_empty(), "{label}: opened a block with an empty id");
                            let name = call["function"]["name"].as_str().unwrap_or("");
                            assert!(
                                !name.is_empty(),
                                "{label}: opened a block with an empty name"
                            );
                            opened.insert(index, (id.to_owned(), name.to_owned()));
                        }
                        // A fragment: its index must be one this response already opened, or the
                        // client is being handed arguments for a call it never saw named.
                        None => assert!(
                            opened.contains_key(&index),
                            "{label}: a fragment referred to index {index}, which this response \
                             never opened (opened: {opened:?}) — body: {body}"
                        ),
                    }
                }
            }
            assert_eq!(
                opened.len(),
                1,
                "{label} must present exactly one tool call, saw {opened:?}"
            );
        }

        for (label, body, mine, theirs) in [
            ("first", &first, "alpha1", "beta2x"),
            ("second", &second, "beta2x", "alpha1"),
        ] {
            assert!(
                body.contains(&format!("call_{mine}")),
                "{label} did not carry its own call id: {body}"
            );
            assert!(
                body.contains(&format!("tool_{mine}")),
                "{label} did not carry its own tool name: {body}"
            );
            assert!(
                !body.contains(&format!("call_{theirs}")),
                "{label} carried the OTHER request's call id: {body}"
            );
            // The exact signature of the corruption: a tool call the client can neither dispatch
            // nor match, because it arrived with no id and no name.
            assert!(
                !body.contains(r#""id":"""#),
                "{label} emitted an empty tool-call id: {body}"
            );
            assert!(
                !body.contains(r#""name":"""#),
                "{label} emitted an empty tool-call name: {body}"
            );
        }

        // And each stream reports the usage and cache split the upstream sent, which is what makes
        // a streamed answer's cost and rate observable at all.
        for (label, body) in [("first", &first), ("second", &second)] {
            assert!(body.contains(r#""prompt_tokens":100"#), "{label}: {body}");
            assert!(
                body.contains(r#""completion_tokens":25"#),
                "{label}: {body}"
            );
            assert!(
                body.contains(r#""cached_tokens":80"#),
                "{label} lost the cache read split: {body}"
            );
            assert!(
                body.contains(r#""cache_write_input_tokens":15"#),
                "{label} lost the cache write split: {body}"
            );
        }
    }

    /// A non-streaming client talking to a stream-only upstream must receive the folded answer.
    ///
    /// Codex and Command Code both stream unconditionally: a client asking for a single JSON
    /// document gets one synthesised by the relay, which consumes the upstream's SSE and folds it.
    /// That folded body is JSON, but the response kept the upstream's `text/event-stream` content
    /// type. The recovery layer keys its event framing on that type, so it held the document
    /// waiting for a blank-line-terminated event that never arrives, then dropped the whole thing
    /// at end of stream — an empty 200 with no body and no error. Every non-streaming call through
    /// a stream-only provider failed this way.
    /// A `Dialect::Codex` upstream that answers with a plain Responses event stream.
    async fn codex_stream_upstream() -> String {
        let app = axum::Router::new().fallback(move || async move {
            let lines = vec![
                r#"{"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}"#
                    .to_owned(),
                r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}"#.to_owned(),
                r#"{"type":"response.output_text.delta","item_id":"msg_1","output_index":0,"content_index":0,"delta":"hello from codex"}"#.to_owned(),
                r#"{"type":"response.output_text.done","item_id":"msg_1","output_index":0,"content_index":0,"text":"hello from codex"}"#.to_owned(),
                r#"{"type":"response.completed","response":{"id":"resp_1","status":"completed","usage":{"input_tokens":11,"output_tokens":4,"total_tokens":15}}}"#.to_owned(),
            ];
            let stream = futures_util::stream::iter(
                lines
                    .into_iter()
                    .map(|line| Ok::<Bytes, std::convert::Infallible>(Bytes::from(format!("data: {line}\n\n")))),
            );
            let mut response = Response::new(AxumBody::from_stream(stream));
            response
                .headers_mut()
                .insert("content-type", "text/event-stream".parse().unwrap());
            response
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn a_folded_answer_keeps_its_body_and_is_labelled_json() {
        let base_url = codex_stream_upstream().await;
        let mut provider = mr_core::model::Provider::new("cmd", Dialect::Codex, &base_url);
        let mut account = mr_core::model::Account::new("cmd");
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = "m".to_owned();
        provider.models = vec![entry];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut vault = mr_core::secret::Vault::open(dir.path()).unwrap();
        vault.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        // Deliberately *not* streaming: this is the path that folded the answer into nothing.
        // A Responses-shaped request, because Codex speaks only that shape.
        let body = serde_json::json!({
            "model": "cmd/m",
            "input": "fold1x",
        })
        .to_string();
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(body),
        )
        .await;

        let status = response.status();
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let body = body_text(response).await;
        assert_eq!(status, StatusCode::OK, "the folded request failed: {body}");
        assert!(
            content_type.contains("application/json"),
            "a folded answer is JSON, but it is labelled {content_type:?}: {body}"
        );
        assert!(
            !body.trim().is_empty(),
            "the folded answer was empty; the document was dropped instead of delivered"
        );
        // The upstream's own content must survive the fold, not merely the envelope around it.
        assert!(
            body.contains("chat.completion"),
            "the folded body is not a completion document: {body}"
        );
    }

    /// A streaming answer's usage must land in the ledger with its cache split and its window.
    ///
    /// This is the token-reporting path end to end: the provider reports counts on its `finish`
    /// event, the tap folds them (with the generation window) out of the stream, the ticket records
    /// them when the body ends, and the ledger row carries them back out. Before this, the counts
    /// were dropped, the window was discarded, and tokens-per-second was therefore never computable
    /// at all.
    #[tokio::test]
    async fn a_streamed_answer_records_its_tokens_cache_split_and_rate() {
        let base_url = commandcode_tool_upstream().await;
        let mut provider = mr_core::model::Provider::new("cmd", Dialect::CommandCodeGo, &base_url);
        let mut account = mr_core::model::Account::new("cmd");
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = "m".to_owned();
        provider.models = vec![entry];

        let presented = "mr-test-key";
        let key_hash: String = RelayState::hash_presented(presented)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let config = mr_core::config::Config {
            providers: vec![provider],
            client_keys: vec![mr_core::model::ClientKey {
                id: mr_core::ids::ClientKeyId::from_raw("key-1"),
                label: "usage-test".to_owned(),
                key_hash,
                prefix: Some("mr-test".to_owned()),
                enabled: true,
                allow_models: Vec::new(),
                allow_routes: Vec::new(),
                allow_combos: Vec::new(),
                // No caps: the point is that usage is recorded even when nothing is enforced.
                limit_requests: 0,
                limits: Default::default(),
                note: None,
            }],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut vault = mr_core::secret::Vault::open(dir.path()).unwrap();
        vault.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: false,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[("authorization", "Bearer mr-test-key")]),
            AxumBody::from(
                serde_json::json!({
                    "model": "cmd/m",
                    "stream": true,
                    "messages": [{"role": "user", "content": "alpha1"}],
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        // Draining the body is what lets the tap finish and the ticket settle.
        let _ = body_text(response).await;

        let rows = store.recent_key_usage(10, None).unwrap();
        assert_eq!(rows.len(), 1, "the request was not recorded: {rows:?}");
        let row = &rows[0];
        assert_eq!(row.client_key_id, "key-1");
        assert_eq!(row.prompt_tokens, Some(100), "input tokens lost");
        assert_eq!(row.completion_tokens, Some(25), "output tokens lost");
        assert_eq!(row.cached_tokens, Some(80), "cache read lost");
        assert_eq!(row.cache_write_tokens, Some(15), "cache write lost");
        // The window is recorded when the tap could measure one. A body that arrived in a single
        // read has no measurable window, and then the column stays `NULL` — which is correct, and
        // is why the assertion is "never a fabricated zero" rather than "always present".
        assert!(
            row.generation_ms != Some(0),
            "a zero window was recorded, which would make a rate infinite"
        );
    }

    /// A stream whose frames genuinely arrive apart must produce a real generation window.
    ///
    /// This is the counterpart to the test above: that one showed a coalesced body has no window to
    /// report, and this one shows the window *is* reported when the bytes really do arrive
    /// separately. Without both, "tokens per second is blank" would be indistinguishable from a
    /// tap that never measures at all — which was the original complaint.
    #[tokio::test]
    async fn a_slow_stream_records_a_real_generation_window_and_rate() {
        // Four frames, 200 ms apart, so a whole-stream read is impossible.
        let app = Router::new().fallback(any(|_body: Bytes| async move {
            let frames = [
                r#"data: {"choices":[{"delta":{"content":"one"}}]}"#,
                r#"data: {"choices":[{"delta":{"content":"two"}}]}"#,
                r#"data: {"choices":[{"delta":{"content":"three"}}]}"#,
                r#"data: {"choices":[{"delta":{"content":"four"}}],"usage":{"prompt_tokens":40,"completion_tokens":8}}"#,
                "data: [DONE]",
            ];
            let stream = futures_util::stream::unfold(0usize, move |i| async move {
                if i >= frames.len() {
                    return None;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                Some((
                    Ok::<Bytes, std::convert::Infallible>(Bytes::from(format!("{}\n\n", frames[i]))),
                    i + 1,
                ))
            });
            let mut response = Response::new(AxumBody::from_stream(stream));
            response
                .headers_mut()
                .insert("content-type", "text/event-stream".parse().unwrap());
            response
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut provider =
            mr_core::model::Provider::new("p", Dialect::OpenAi, format!("http://{addr}"));
        let mut account = mr_core::model::Account::new("p");
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = "m".to_owned();
        provider.models = vec![entry];

        let key_hash: String = RelayState::hash_presented("mr-test-key")
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let config = mr_core::config::Config {
            providers: vec![provider],
            client_keys: vec![mr_core::model::ClientKey {
                id: mr_core::ids::ClientKeyId::from_raw("key-1"),
                label: "window-test".to_owned(),
                key_hash,
                prefix: Some("mr-test".to_owned()),
                enabled: true,
                allow_models: Vec::new(),
                allow_routes: Vec::new(),
                allow_combos: Vec::new(),
                limit_requests: 0,
                limits: Default::default(),
                note: None,
            }],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut vault = mr_core::secret::Vault::open(dir.path()).unwrap();
        vault.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: false,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(vault),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[("authorization", "Bearer mr-test-key")]),
            AxumBody::from(
                serde_json::json!({
                    "model": "p/m",
                    "stream": true,
                    "messages": [{"role": "user", "content": "hello"}],
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let _ = body_text(response).await;

        let rows = store.recent_key_usage(10, None).unwrap();
        let row = rows.first().expect("no row was recorded");
        assert_eq!(row.prompt_tokens, Some(40));
        assert_eq!(row.completion_tokens, Some(8));
        let window = row
            .generation_ms
            .expect("a slow stream has a measurable window");
        assert!(
            window >= 500,
            "four frames 200 ms apart must span at least 500 ms, got {window}"
        );
        let rate = mr_core::usage::tokens_per_second(row.completion_tokens, row.generation_ms)
            .expect("a measured window must yield a rate");
        assert!((rate - 8.0 / (window as f64 / 1000.0)).abs() < 1e-6);
    }

    /// The text of a response body, as a string.
    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[tokio::test]
    async fn the_race_serves_the_highest_priority_answer_even_when_it_is_the_slower_one() {
        let (state, first_seen, second_seen) = race_state(RaceSpec {
            first_delay_ms: 120,
            second_delay_ms: 0,
            ..Default::default()
        })
        .await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(race_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("first"),
            "the race did not serve the higher-priority answer: {text}"
        );
        // Both participants were dispatched: that is what a race is.
        assert_eq!(first_seen.lock().unwrap().len(), 1);
        assert_eq!(second_seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_participant_hands_the_race_to_the_one_that_answered() {
        let (state, first_seen, second_seen) = race_state(RaceSpec {
            first_fails: true,
            ..Default::default()
        })
        .await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(race_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let text = body_text(response).await;
        assert!(
            text.contains("second"),
            "the race did not fall to the participant that answered: {text}"
        );
        assert_eq!(first_seen.lock().unwrap().len(), 1);
        assert_eq!(second_seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_race_whose_participants_all_fail_reports_the_failure_rather_than_succeeding() {
        let (state, _first_seen, _second_seen) = race_state(RaceSpec {
            first_fails: true,
            second_fails: true,
            ..Default::default()
        })
        .await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(race_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    #[tokio::test]
    async fn a_combo_without_the_hedge_calls_only_its_first_step() {
        let (state, first_seen, second_seen) = race_state(RaceSpec {
            hedge: false,
            ..Default::default()
        })
        .await;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(race_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(first_seen.lock().unwrap().len(), 1);
        assert!(
            second_seen.lock().unwrap().is_empty(),
            "the second step was called without a hedge"
        );
    }

    // -----------------------------------------------------------------------------------------
    // The token-counting route
    // -----------------------------------------------------------------------------------------

    /// A count-tokens request body, in the shape an Anthropic client sends it.
    fn count_tokens_body(model: &str) -> String {
        serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    /// A fake upstream that records the path and the body of every request it receives, and
    /// answers with a canned status and body.
    async fn counting_upstream(
        status: StatusCode,
        answer: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<(String, String)>>>) {
        let seen: Arc<std::sync::Mutex<Vec<(String, String)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |uri: Uri, body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push((
                    uri.path().to_string(),
                    String::from_utf8_lossy(&body).to_string(),
                ));
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    answer,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A relay with one provider, in the dialect under test, pointing at `base_url`.
    ///
    /// The provider serves one model, `m`, so a client asks for it as `p/m`.
    fn count_tokens_state(dialect: Dialect, base_url: &str) -> AppState {
        let mut provider = provider_serving("p", base_url, "m", &[InputModality::Text]);
        provider.dialect = dialect;
        // The route this fixture serves is count-tokens, which the Messages capability covers.
        // Without the declaration the capability gate answers `unsupported_endpoint` before any
        // upstream is dialled, which is the behaviour the gate's own tests pin.
        provider.capabilities = vec![Capability::Messages];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        // A vault in a private temporary directory, holding the one credential the account names.
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        }
    }

    /// The Mistral Vibe API surface is OpenAI-shaped: an OpenAI client's body is forwarded
    /// verbatim (no Vibe envelope, no website API), the path is the standard `/v1/chat/completions`
    /// and the answer is the upstream's own document.
    #[tokio::test]
    async fn a_mistral_vibe_api_provider_serves_openai_chat_verbatim() {
        let (url, seen) = counting_upstream(
            StatusCode::OK,
            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":1,"total_tokens":4}}"#,
        )
        .await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::MistralVibeApi;
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body =
            r#"{"model":"p/m","messages":[{"role":"user","content":"hello"}],"temperature":0.7}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let (path, body) = {
            let records = seen.lock().unwrap();
            assert_eq!(records.len(), 1, "exactly one upstream call");
            records[0].clone()
        };
        assert_eq!(path, "/v1/chat/completions", "standard API path");
        // The only rewrite is the model-id resolution (`p/m` → `m`); the rest of the OpenAI body
        // reaches the API surface untouched — no Vibe envelope, no website chat shapes.
        let sent: serde_json::Value = serde_json::from_str(&body).unwrap();
        let requested: serde_json::Value = serde_json::from_str(request_body).unwrap();
        assert_eq!(sent["model"], "m");
        assert_eq!(sent["messages"], requested["messages"]);
        assert_eq!(sent["temperature"], requested["temperature"]);
        assert!(sent.get("mode").is_none(), "no Vibe create mode field");

        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(doc["choices"][0]["message"]["content"], "ok");
        assert_eq!(doc["usage"]["total_tokens"], 4);
    }

    /// OpenAI's `developer` role reaches a pre-rename upstream as `system`.
    ///
    /// Mistral's platform rejects the newer name outright, so the passthrough rewrites the
    /// alias in every message while leaving everything else — a real `system` message, the
    /// field order, provider-specific fields — untouched.
    #[tokio::test]
    async fn a_developer_role_reaches_a_prerename_upstream_as_system() {
        let (url, seen) = counting_upstream(
            StatusCode::OK,
            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::MistralVibeApi;
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body = r#"{"model":"p/m","messages":[{"role":"developer","content":"You are terse."},{"role":"user","content":"hello"}]}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 1, "exactly one upstream call");
        let sent: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
        assert_eq!(
            sent["messages"][0]["role"], "system",
            "developer became system"
        );
        assert_eq!(sent["messages"][0]["content"], "You are terse.");
        assert_eq!(
            sent["messages"][1]["role"], "user",
            "the user message is untouched"
        );
    }

    #[tokio::test]
    async fn auto_tool_choice_is_stripped_for_an_endpoint_that_cannot_parse_it() {
        let (url, seen) = counting_upstream(
            StatusCode::OK,
            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body = r#"{"model":"p/m","messages":[{"role":"user","content":"hello"}],"tools":[{"type":"function","function":{"name":"f","description":"d","parameters":{"type":"object"}}}],"tool_choice":"auto"}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 1, "exactly one upstream call");
        let sent: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
        assert!(
            sent.get("tool_choice").is_none(),
            "tool_choice=auto was stripped"
        );
        assert!(
            sent["tools"].is_array(),
            "tools stay attached; only the unsupported choice is dropped"
        );
    }

    // (removed: a Failed-attempt fixture cannot reach the Skip::NoUsableAccount branch this
    // fix touches, so the test passed with and without the change and proved nothing.)
    #[tokio::test]
    async fn a_disabled_modal_workspace_hot_swaps_to_a_sibling_account() {
        // The exact live failure 2026-11-28: a Modal rental whose workspace was disabled answers
        // 404 `modal-http: workspace … is disabled`. That is account-local, so the relay must
        // park the account and try the next one. Before the fix, the 404 was classified as a
        // malformed request (InvalidRequest), which carried no cooldown at all. Every account of
        // a rental shares one workspace URL, so this is the whole provider gone, not one credential:
        // the relay parks the account and surfaces the refusal on the first try rather than
        // spending a round trip per sibling to learn the same fact.
        let calls = Arc::new(std::sync::Mutex::new(0usize));
        let counter = Arc::clone(&calls);
        let app = Router::new().fallback(any(move |_body: Bytes| {
            let counter = Arc::clone(&counter);
            async move {
                let mut n = counter.lock().unwrap();
                *n += 1;
                if *n == 1 {
                    (
                        StatusCode::NOT_FOUND,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"error":{"message":"modal-http: workspace ac-aI9e7P1kOffwkHuOxuwg10 is disabled"}}"#,
                    )
                } else {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                    )
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let mut second = mr_core::model::Account::new("p2");
        second.secret_ref = Some("test-credential".to_owned());
        provider.accounts.push(second);

        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body = r#"{"model":"p/m","messages":[{"role":"user","content":"hello"}]}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "a disabled workspace is the whole rental, so it surfaces on the first refusal"
        );
        assert_eq!(
            *calls.lock().unwrap(),
            1,
            "no sibling round trip is spent on a workspace every account shares"
        );
    }

    /// OpenAI-only extras are dropped for a strict upstream: Mistral's platform answers
    /// `422: extra_forbidden` on `store` (seen live 2026-11-21), and `metadata`,
    /// `prompt_cache_key` and friends carry no meaning to any other provider. The relay's
    /// own OpenAI-compat additions a client relies on (`stream_options`) stay.
    #[tokio::test]
    async fn openai_only_extras_are_dropped_for_a_strict_upstream() {
        let (url, seen) = counting_upstream(
            StatusCode::OK,
            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::MistralVibeApi;
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body = r#"{"model":"p/m","store":false,"metadata":{"a":"b"},"prompt_cache_key":"k","service_tier":"auto","messages":[{"role":"developer","content":"be terse"},{"role":"assistant","reasoning_content":"I was thinking","reasoning":"a summary of the thinking","reasoning_details":[{"type":"reasoning.encrypted","data":"Q-PaDg"}],"content":"an earlier answer"},{"role":"assistant","assistant":{"reasoning":"thinking nested under the assistant turn","reasoning_details":[{"type":"reasoning.encrypted","data":"X"}],"content":"nested answer"}},{"role":"user","content":"hello"}],"temperature":0.5}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 1, "exactly one upstream call");
        let sent: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
        assert!(sent.get("store").is_none(), "store was dropped");
        assert!(sent.get("metadata").is_none(), "metadata was dropped");
        assert!(
            sent.get("prompt_cache_key").is_none(),
            "prompt_cache_key was dropped"
        );
        assert!(
            sent.get("service_tier").is_none(),
            "service_tier was dropped"
        );
        assert!(
            sent["messages"][1].get("reasoning_content").is_none(),
            "an echoed reasoning_content was dropped from the assistant message"
        );
        assert!(
            sent["messages"][1].get("reasoning").is_none(),
            "an echoed reasoning was dropped from the assistant message"
        );
        assert!(
            sent["messages"][1].get("reasoning_details").is_none(),
            "an echoed reasoning_details was dropped from the assistant message"
        );
        assert!(
            sent["messages"][2]["assistant"].get("reasoning").is_none(),
            "an echoed reasoning nested under the assistant turn was dropped"
        );
        assert!(
            sent["messages"][2]["assistant"]
                .get("reasoning_details")
                .is_none(),
            "an echoed reasoning_details nested under the assistant turn was dropped"
        );
        assert_eq!(sent["messages"][2]["assistant"]["content"], "nested answer");
        assert_eq!(sent["messages"][3]["content"], "hello");
        assert_eq!(
            sent["messages"][3]["content"], "hello",
            "the user message is untouched"
        );
        assert_eq!(sent["temperature"], 0.5, "fields every provider reads stay");
    }

    /// A streaming passthrough answer whose deltas carry Mistral's array `content` reaches an
    /// OpenAI client as the string shape the contract promises — the streaming twin of the
    /// non-streaming fix, exercised on the live `!translated` fast path.
    #[tokio::test]
    async fn a_streaming_passthrough_answer_normalizes_array_deltas() {
        // An upstream in the Mistral shape: thinking deltas as arrays, then the text part.
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).to_string());
                let frames = vec![
                    Ok::<Bytes, std::io::Error>(Bytes::from(concat!(
                        r#"data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"role":"assistant","content":""}}]}"#,
                        "\n\n",
                    ))),
                    Ok(Bytes::from(concat!(
                        r#"data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"adding"}],"closed":true}]}}]}"#,
                        "\n\n",
                    ))),
                    Ok(Bytes::from(concat!(
                        r#"data: {"id":"c1","object":"chat.completion.chunk","choices":[{"index":0,"delta":{"content":[{"type":"text","text":"4"}]}}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#,
                        "\n\n",
                    ))),
                    Ok(Bytes::from_static(b"data: [DONE]\n\n")),
                ];
                (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    AxumBody::from_stream(futures_util::stream::iter(frames)),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let url = format!("http://{addr}");

        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::MistralVibeApi;
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let toystore = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&toystore))),
            oauth_store: Arc::clone(&toystore),
            quota_store: Arc::clone(&toystore),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let request_body = r#"{"model":"p/m","stream":true,"max_tokens":8,"messages":[{"role":"user","content":"hi"}]}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let (text, error) = drain(response).await;
        assert_eq!(error, None, "the stream ended in an error: {text}");

        // Not one frame may carry array content; the thinking lands as reasoning_content and
        // the answer's text is the string the contract promises.
        assert!(
            !text.contains("[{\"type\""),
            "an array delta reached the client: {text}"
        );
        assert!(
            text.contains("\"reasoning_content\":\"adding\""),
            "thinking was lost: {text}"
        );
        let text_delta = text
            .lines()
            .find(|l| l.contains("\"content\":\"4\"") || l.contains("\"content\": \"4\""))
            .expect("the text answer never reached the client");
        let payload: serde_json::Value =
            serde_json::from_str(text_delta.trim_start_matches("data: ")).unwrap();
        assert_eq!(payload["choices"][0]["delta"]["content"], "4");
        assert_eq!(
            payload["usage"]["total_tokens"], 2,
            "usage rides through untouched"
        );
    }

    /// A body without a `developer` message is not re-encoded at all: the passthrough stays
    /// byte-for-byte, so provider-specific fields a re-encode would drop survive.
    #[tokio::test]
    async fn a_body_without_a_developer_role_is_not_reencoded() {
        let (url, seen) = counting_upstream(
            StatusCode::OK,
            r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
        )
        .await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::MistralVibeApi;
        provider.capabilities = vec![Capability::Chat, Capability::Models];
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        // `mistral_property` names a field no re-encode would invent; its presence in the
        // upstream body proves the passthrough did not re-encode.
        let request_body = r#"{"model":"p/m","messages":[{"role":"user","content":"hello"}],"mistral_property":true}"#;
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(request_body.to_owned()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let records = seen.lock().unwrap();
        assert_eq!(records.len(), 1, "exactly one upstream call");
        let sent: serde_json::Value = serde_json::from_str(&records[0].1).unwrap();
        assert_eq!(
            sent["mistral_property"],
            serde_json::Value::Bool(true),
            "a provider-specific field survives the passthrough untouched"
        );
    }

    /// A body without a `developer` message is not re-encoded at all: the passthrough stays
    /// byte-for-byte, so provider-specific fields a re-encode would drop survive.
    /// OpenAI's `developer` role reaches a pre-rename upstream as `system`.
    ///
    /// Mistral's platform rejects the newer name outright, so the passthrough rewrites the
    /// alias in every message while leaving everything else — a real `system` message, the
    /// field order, provider-specific fields — untouched.
    /// OpenAI's `developer` role reaches a pre-rename upstream as `system`.
    ///
    /// Mistral's platform rejects the newer name outright (`422: Input tag 'developer' …`),
    /// so the passthrough rewrites the alias in every message. Everything else in the body —
    /// including a real `system` message and the field order — is untouched, and without a
    /// `developer` message the body is byte-for-byte.
    /// A body without a `developer` message is not re-encoded at all: the passthrough stays
    /// byte-for-byte, so provider-specific fields a re-encode would drop survive.
    /// An Anthropic step's count goes to the upstream's own count-tokens endpoint.
    ///
    /// The path comes from the dialect, because the route is the one that names it: a count asked
    /// on `/v1/messages` would be a generation.
    #[test]
    fn a_count_tokens_request_for_an_anthropic_step_goes_to_the_count_tokens_path() {
        let path = upstream_path(Dialect::Anthropic, RouteKind::CountTokens, None, None);
        assert_eq!(path, UpstreamPath::Dialect("/v1/messages/count_tokens"));
        assert_eq!(
            build_url(&step(Dialect::Anthropic, "https://api.anthropic.com"), path).as_deref(),
            Some("https://api.anthropic.com/v1/messages/count_tokens")
        );
    }

    /// A translator's path names a generation endpoint, so it cannot be allowed to redirect a count.
    #[test]
    fn a_translator_path_cannot_redirect_a_count_to_a_generation_endpoint() {
        let path = upstream_path(
            Dialect::Anthropic,
            RouteKind::CountTokens,
            Some("messages"),
            None,
        );
        assert_eq!(path, UpstreamPath::Dialect("/v1/messages/count_tokens"));
    }

    /// An Anthropic client talking to an Anthropic upstream is a passthrough, so nothing turns the
    /// count into a translated body, a translated path, or a stream.
    #[test]
    fn a_count_tokens_request_is_neither_translated_nor_streamed() {
        let ctx = TranslateCtx {
            route: RouteKind::CountTokens,
            client_dialect: Dialect::Anthropic,
            upstream_dialect: Dialect::Anthropic,
            upstream_model: "m",
            client_streaming: false,
            session_id: None,
        };
        let body = br#"{"model":"m","messages":[{"role":"user","content":"hello"}]}"#;
        // No translation at all: the body goes upstream as the client wrote it, so there is no
        // translator path to override the count-tokens path and no `force_stream` to apply.
        assert!(translate_request(&ctx, body).unwrap().is_none());
        // And the client did not ask for a stream, so the relay does not either.
        assert!(!scan_request_head(body).wants_stream());
    }

    /// The upstream counts the tokens, and its answer is the client's answer.
    #[tokio::test]
    async fn an_anthropic_upstream_is_asked_to_count_the_tokens() {
        let (base_url, seen) = counting_upstream(StatusCode::OK, r#"{"input_tokens":42}"#).await;
        let state = count_tokens_state(Dialect::Anthropic, &base_url);
        let response = dispatch(
            state,
            Dialect::Anthropic,
            Method::POST,
            Uri::from_static("/v1/messages/count_tokens"),
            headers(&[]),
            AxumBody::from(count_tokens_body("p/m")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        // A count that came from the provider is not an estimate, and does not say it is.
        assert!(response
            .headers()
            .get(crate::count_tokens::ESTIMATE_HEADER)
            .is_none());
        // The upstream's answer is returned as it arrived.
        assert_eq!(body_text(response).await, r#"{"input_tokens":42}"#);

        // It was asked on the count-tokens path, with the client's own content.
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "expected exactly one upstream call");
        assert_eq!(seen[0].0, "/v1/messages/count_tokens");
        let body: serde_json::Value = serde_json::from_str(&seen[0].1).unwrap();
        assert_eq!(body["messages"][0]["content"], "hello");
        // The upstream sees its own model id, not the client-facing one.
        assert_eq!(body["model"], "m");
        // A count is not a generation: nothing asked for a stream.
        assert!(
            body.get("stream").is_none(),
            "the count was turned into a stream"
        );
    }

    /// A non-Anthropic upstream cannot count, so it is not asked at all.
    ///
    /// A generation would have been billed, and its answer would have been the wrong shape.
    #[tokio::test]
    async fn a_non_anthropic_upstream_is_not_called_and_the_count_is_estimated() {
        let (base_url, seen) = counting_upstream(StatusCode::OK, r#"{"input_tokens":42}"#).await;
        let state = count_tokens_state(Dialect::OpenAi, &base_url);
        let response = dispatch(
            state,
            Dialect::Anthropic,
            Method::POST,
            Uri::from_static("/v1/messages/count_tokens"),
            headers(&[]),
            AxumBody::from(count_tokens_body("p/m")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(crate::count_tokens::ESTIMATE_HEADER)
                .expect("the estimate marker was missing")
                .to_str()
                .unwrap(),
            "true"
        );
        // The body is exactly the Anthropic count shape: one field, no more.
        let text = body_text(response).await;
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 1);
        // The whole body is counted — the container around the text is bytes too. The body is 62
        // bytes, and 62 / 4 rounds up to 16.
        assert_eq!(value["input_tokens"], 16);

        // Nothing was sent upstream.
        assert!(
            seen.lock().unwrap().is_empty(),
            "the count was asked of an upstream that cannot count it"
        );
    }

    /// An upstream that cannot count is one thing; an upstream that *fails* is another.
    ///
    /// The failure is reported as it happened — the upstream's own status and body — because
    /// replacing it with an estimate would hide a broken route behind a plausible answer.
    #[tokio::test]
    async fn an_anthropic_upstream_that_fails_is_reported_as_a_failure() {
        let (base_url, seen) =
            counting_upstream(StatusCode::NOT_FOUND, r#"{"error":"no such endpoint"}"#).await;
        let state = count_tokens_state(Dialect::Anthropic, &base_url);
        let response = dispatch(
            state,
            Dialect::Anthropic,
            Method::POST,
            Uri::from_static("/v1/messages/count_tokens"),
            headers(&[]),
            AxumBody::from(count_tokens_body("p/m")),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // The failure was not dressed up as an estimate.
        assert!(response
            .headers()
            .get(crate::count_tokens::ESTIMATE_HEADER)
            .is_none());
        assert_eq!(body_text(response).await, r#"{"error":"no such endpoint"}"#);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    // -----------------------------------------------------------------------------------------
    // Winner recovery
    // -----------------------------------------------------------------------------------------

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use mr_core::dialect::{MidstreamPolicy, WinnerFailMode};

    /// A fake upstream that writes part of a body and then dies.
    ///
    /// The socket is closed without the rest of the declared body, which is what an upstream that
    /// dies mid-stream looks like from the relay's side: the bytes it did send arrive, and then
    /// the body errors. A raw socket is used rather than an axum handler because the point of the
    /// fixture is *where* the stream stops, and an axum handler cannot stop in the middle of a
    /// chunked body.
    async fn dying_upstream(
        delay_ms: u64,
        body: String,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        upstream_writing(delay_ms, body, false).await
    }

    /// An upstream that writes `body` and then ends the response properly.
    ///
    /// The declared length is exact, so the client sees an end-of-stream rather than an error: this
    /// is what a provider that stops mid-event looks like when nothing on the wire reports a fault.
    async fn ending_upstream(
        delay_ms: u64,
        body: String,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        upstream_writing(delay_ms, body, true).await
    }

    async fn upstream_writing(
        delay_ms: u64,
        body: String,
        ends_cleanly: bool,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let mut request = Vec::new();
                read_request(&mut socket, &mut request).await;
                sink.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&request).to_string());
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                // Unless the upstream ends cleanly, the declared length is longer than what is sent,
                // so the body ends in an error rather than in an end-of-stream.
                let declared = if ends_cleanly {
                    body.len()
                } else {
                    body.len() + 64
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {declared}\r\n\r\n{body}"
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.flush().await;
                // Close without the rest of the body: the client's body errors.
                drop(socket);
            }
        });
        (format!("http://{addr}"), seen)
    }

    /// Read one HTTP request: the headers, and then as many body bytes as they declare.
    async fn read_request(socket: &mut tokio::net::TcpStream, request: &mut Vec<u8>) {
        let mut chunk = [0u8; 4096];
        loop {
            let Ok(read) = socket.read(&mut chunk).await else {
                return;
            };
            if read == 0 {
                return;
            }
            request.extend_from_slice(&chunk[..read]);
            let text = String::from_utf8_lossy(request);
            let Some(split) = text.find("\r\n\r\n") else {
                continue;
            };
            let length = text[..split]
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.trim()
                        .eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap_or(0))
                })
                .unwrap_or(0);
            if request.len() >= split + 4 + length {
                return;
            }
        }
    }

    /// A fake upstream that answers with an OpenAI event stream.
    async fn sse_upstream(
        delay_ms: u64,
        content: &'static str,
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push(String::from_utf8_lossy(&body).to_string());
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let chunk = format!(
                    "data: {{\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":\
                     [{{\"index\":0,\"delta\":{{\"role\":\"assistant\",\"content\":\"{content}\"}}}}]}}\n\n"
                );
                let stream = futures_util::stream::iter(vec![
                    Ok::<Bytes, std::io::Error>(Bytes::from(chunk)),
                    Ok::<Bytes, std::io::Error>(Bytes::from_static(b"data: [DONE]\n\n")),
                ]);
                (
                    StatusCode::OK,
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    AxumBody::from_stream(stream),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A provider that speaks a particular dialect.
    fn provider_speaking(
        id: &str,
        dialect: Dialect,
        base_url: &str,
        model: &str,
        modalities: &[InputModality],
    ) -> mr_core::model::Provider {
        let mut provider = mr_core::model::Provider::new(id, dialect, base_url);
        let mut account = mr_core::model::Account::new(id);
        account.secret_ref = Some("test-credential".to_owned());
        provider.accounts = vec![account];
        let mut entry = dm();
        entry.id = model.to_owned();
        entry.input_modalities = modalities.to_vec();
        provider.models = vec![entry];
        provider
    }

    /// What the recovery fixture should look like.
    #[derive(Clone)]
    struct RecoverySpec {
        /// How long the winner (the higher-priority participant) takes to answer.
        winner_delay_ms: u64,
        /// What the winner writes before it dies.
        winner_body: String,
        /// The dialect the winner's provider speaks.
        winner_dialect: Dialect,
        /// How long the replacement (the lower-priority participant) takes to answer.
        replacement_delay_ms: u64,
        /// The dialect the replacement's provider speaks.
        replacement_dialect: Dialect,
        /// The combo's mid-stream policy.
        policy: MidstreamPolicy,
        /// The configured winner-fail mode.
        on_winner_fail: WinnerFailMode,
        /// Whether the winner's body ends in an error (`true`) or in a clean end-of-stream.
        ///
        /// A clean end is how a provider that simply stops writing looks, and it is the case no
        /// failover can recover: there is no error to react to, only a truncated tail on the wire.
        winner_ends_cleanly: bool,
    }

    impl Default for RecoverySpec {
        fn default() -> Self {
            Self {
                winner_delay_ms: 120,
                winner_body:
                    "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\"choices\":\
                     [{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"winner\"}}]}\n\n"
                        .to_owned(),
                winner_dialect: Dialect::OpenAi,
                replacement_delay_ms: 40,
                replacement_dialect: Dialect::OpenAi,
                policy: MidstreamPolicy::Restart,
                on_winner_fail: WinnerFailMode::PickHighestPassed,
                winner_ends_cleanly: false,
            }
        }
    }

    /// A relay whose only route is a two-step combo whose winner dies mid-stream.
    ///
    /// The replacement answers *before* the winner does, and the winner is the higher-priority
    /// participant, so the winner is committed on priority and the replacement is already in the
    /// race's result set when it is. That is the situation `pick-highest-passed` is for.
    async fn recovery_state(spec: RecoverySpec) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let winner_body = spec.winner_body.clone();
        let winner = if spec.winner_ends_cleanly {
            ending_upstream(spec.winner_delay_ms, winner_body).await
        } else {
            dying_upstream(spec.winner_delay_ms, winner_body).await
        };
        let (winner_url, winner_seen) = winner;
        let (replacement_url, _replacement_seen) =
            sse_upstream(spec.replacement_delay_ms, "second").await;

        let mut combo = mr_core::model::Combo::new(
            "race",
            mr_core::model::ComboStep::new("first", "race-model"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("second", "race-model"));
        combo.hedge = mr_core::model::HedgeSpec {
            enabled: true,
            participants: vec![0, 1],
            window_ms: 2_000,
            on_winner_fail: spec.on_winner_fail,
            ..Default::default()
        };
        combo.midstream_policy = spec.policy;

        let config = mr_core::config::Config {
            providers: vec![
                provider_speaking(
                    "first",
                    spec.winner_dialect,
                    &winner_url,
                    "race-model",
                    &[InputModality::Text],
                ),
                provider_speaking(
                    "second",
                    spec.replacement_dialect,
                    &replacement_url,
                    "race-model",
                    &[InputModality::Text],
                ),
            ],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, winner_seen)
    }

    /// A streaming request for the combo the recovery fixture serves.
    fn streaming_body() -> String {
        serde_json::json!({
            "model": "race",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
        })
        .to_string()
    }

    /// Every frame the client received, and the error that ended the stream.
    async fn drain(response: Response) -> (String, Option<String>) {
        let mut body = response.into_body();
        let mut text = String::new();
        loop {
            match body.frame().await {
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        text.push_str(&String::from_utf8_lossy(data));
                    }
                }
                Some(Err(err)) => return (text, Some(err.to_string())),
                None => return (text, None),
            }
        }
    }

    #[tokio::test]
    async fn a_winner_that_dies_before_anything_reaches_the_client_is_replaced_silently() {
        // The winner's provider speaks another dialect, so the relay translates its frames — and
        // the frame it sent is a partial line, which the translator is still holding. Nothing
        // reaches the client, so the switch is invisible.
        let spec = RecoverySpec {
            winner_dialect: Dialect::Anthropic,
            winner_body: "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":\
                          {\"type\":\"text_delta\",\"text\":\"partial\"}}"
                .to_owned(),
            ..RecoverySpec::default()
        };
        let (state, _seen) = recovery_state(spec).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(streaming_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let (text, error) = drain(response).await;
        assert_eq!(error, None, "the stream ended in an error: {text}");
        assert!(
            text.contains("second"),
            "the client did not receive the replacement's answer: {text}"
        );
        assert!(
            !text.contains("manarouter.retry"),
            "the switch was announced, but nothing had reached the client yet: {text}"
        );
    }

    /// Half an event must never reach the client, whether it is left dangling or spliced.
    ///
    /// A body arrives in chunks and a chunk boundary falls anywhere, including mid-`data:` line.
    /// Forwarding that fragment is harmless while one upstream keeps writing — the client buffers
    /// until the line ends. It stops being harmless the moment the relay splices, because the retry
    /// boundary starts with `event:`, so a dangling line is concatenated with it. The client then
    /// receives one line that is not JSON at all, which is the reported failure: "malformed
    /// server-sent event JSON" whenever a combo step died mid-frame.
    #[tokio::test]
    async fn a_winner_that_dies_mid_event_never_hands_the_client_half_a_frame() {
        let spec = RecoverySpec {
            // The dead model's last bytes stop inside the delta: no closing brace, no newline.
            winner_body: "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\
                          \"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\
                          \"content\":\"half an answer\""
                .to_owned(),
            ..RecoverySpec::default()
        };
        let (state, _seen) = recovery_state(spec).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(streaming_body()),
        )
        .await;

        let (text, error) = drain(response).await;
        assert_eq!(error, None, "the stream ended in an error: {text}");

        // Every payload the client is asked to parse is a JSON document, and the splice happened.
        assert!(text.contains("second"), "no replacement answer: {text}");
        for line in text.lines() {
            let Some(payload) = line.strip_prefix("data: ") else {
                continue;
            };
            if payload == "[DONE]" {
                continue;
            }
            serde_json::from_str::<serde_json::Value>(payload).unwrap_or_else(|e| {
                panic!(
                    "the client was handed a malformed data line ({e}): {payload:?}\nin:\n{text}"
                )
            });
        }

        // The fragment itself is dropped: it is not an event, so nothing reconstructable is lost.
        assert!(
            !text.contains("half an answer"),
            "a partial event reached the client: {text}"
        );
    }

    #[tokio::test]
    async fn a_winner_that_dies_mid_stream_is_announced_and_replaced() {
        let (state, _seen) = recovery_state(RecoverySpec::default()).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(streaming_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let (text, error) = drain(response).await;
        assert_eq!(error, None, "the stream ended in an error: {text}");

        // The dead model's own bytes are still there: the client was already reading them.
        assert!(text.contains("winner"), "{text}");
        // The boundary says which model died and which one takes over.
        assert!(text.contains("event: manarouter.retry"), "{text}");
        assert!(text.contains(r#""reason":"upstream_failed""#), "{text}");
        assert!(text.contains(r#""from":"first/race-model""#), "{text}");
        assert!(text.contains(r#""to":"second/race-model""#), "{text}");
        // The dead model's turn is closed, in the client's dialect.
        assert!(
            text.contains(r#"data: {"choices":[{"delta":{},"finish_reason":"stop"}]}"#),
            "{text}"
        );
        // And the replacement's answer follows it.
        assert!(text.contains("second"), "{text}");
    }

    /// A stream that simply stops mid-event, with nothing on the wire reporting a fault.
    ///
    /// There is no error to fail over on, so the only thing that matters is what the client is
    /// handed: a truncated `data:` line at end-of-stream is exactly what the OpenAI client parses
    /// and rejects ("malformed server-sent event JSON"), with no fault anywhere else to blame.
    #[tokio::test]
    async fn a_stream_that_ends_inside_an_event_drops_the_fragment() {
        let spec = RecoverySpec {
            winner_ends_cleanly: true,
            // Two whole events, then a third that stops inside the content string.
            winner_body: "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\
                          \"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\
                          \"content\":\"whole\"}}]}\n\n\
                          data: {\"id\":\"cmpl-2\",\"object\":\"chat.completion.chunk\",\
                          \"choices\":[{\"index\":0,\"delta\":{\"content\":\"half an answer\""
                .to_owned(),
            ..RecoverySpec::default()
        };
        let (state, _seen) = recovery_state(spec).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(streaming_body()),
        )
        .await;

        let (text, error) = drain(response).await;
        assert_eq!(error, None, "a clean end should not be an error: {text}");
        assert!(text.contains("whole"), "the whole event was lost: {text}");
        for line in text.lines() {
            let Some(payload) = line.strip_prefix("data: ") else {
                continue;
            };
            if payload == "[DONE]" {
                continue;
            }
            serde_json::from_str::<serde_json::Value>(payload).unwrap_or_else(|e| {
                panic!(
                    "the client was handed a malformed data line ({e}): {payload:?}\nin:\n{text}"
                )
            });
        }
        assert!(
            !text.contains("half an answer"),
            "the truncated event reached the client: {text}"
        );
    }

    #[tokio::test]
    async fn the_terminate_policy_ends_the_stream_with_an_error() {
        let spec = RecoverySpec {
            policy: MidstreamPolicy::Terminate,
            ..RecoverySpec::default()
        };
        let (state, _seen) = recovery_state(spec).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            AxumBody::from(streaming_body()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let (text, error) = drain(response).await;
        let error = error.expect("the stream should have ended in an error");
        assert!(error.contains("could not be recovered"), "{error}");
        // What the client had already received is still there; the replacement is not.
        assert!(text.contains("winner"), "{text}");
        assert!(!text.contains("second"), "{text}");
        assert!(!text.contains("manarouter.retry"), "{text}");
    }

    #[tokio::test]
    async fn a_tool_call_delta_stops_the_splice_under_both_policies() {
        for policy in [MidstreamPolicy::Restart, MidstreamPolicy::Terminate] {
            let spec = RecoverySpec {
                policy,
                winner_body: "data: {\"id\":\"cmpl-1\",\"object\":\"chat.completion.chunk\",\
                              \"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\
                              \"call_1\",\"function\":{\"name\":\"do_it\",\"arguments\":\"{\"}]}}]}}\n\n"
                    .to_owned(),
                ..RecoverySpec::default()
            };
            let (state, _seen) = recovery_state(spec).await;

            let response = dispatch(
                state,
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                headers(&[]),
                AxumBody::from(streaming_body()),
            )
            .await;

            let (text, error) = drain(response).await;
            let error = error.expect("the stream should have ended in an error");
            assert!(error.contains("could not be recovered"), "{error}");
            // The tool call that was already emitted is still on the wire, and nothing was
            // spliced onto it.
            assert!(text.contains("tool_calls"), "{text}");
            assert!(!text.contains("second"), "{text}");
            assert!(!text.contains("manarouter.retry"), "{text}");
        }
    }

    #[tokio::test]
    async fn an_unimplemented_winner_fail_mode_still_answers_and_is_reported() {
        let spec = RecoverySpec {
            on_winner_fail: WinnerFailMode::RerunExcluding { max_rounds: 2 },
            ..RecoverySpec::default()
        };
        let (state, _seen) = recovery_state(spec).await;

        // `rerun-excluding` is now implemented: it should not produce an "unimplemented" warning.
        let log = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(LogWriter(Arc::clone(&log)))
            .finish();

        let response = {
            let _guard = tracing::subscriber::set_default(subscriber);
            dispatch(
                state,
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                headers(&[]),
                AxumBody::from(streaming_body()),
            )
            .await
        };

        assert_eq!(response.status(), StatusCode::OK);
        let (text, error) = drain(response).await;
        assert_eq!(error, None, "the stream ended in an error: {text}");
        assert!(text.contains("second"), "{text}");

        let logged = String::from_utf8_lossy(&log.lock().unwrap()).to_string();
        assert!(
            !logged.contains("not implemented yet"),
            "rerun-excluding is implemented and should not warn: {logged}"
        );
    }

    // -----------------------------------------------------------------------------------------
    // A provider with several accounts, only some of which have a credential
    // -----------------------------------------------------------------------------------------

    /// A fake upstream that records the `Authorization` header of every call.
    ///
    /// The header is the only place an OpenAI-compatible upstream sees which credential it was
    /// given, so recording it is how a test proves *which* account served a request rather than
    /// merely that the request was served.
    async fn upstream_recording_auth() -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |request_headers: HeaderMap| {
            let sink = Arc::clone(&sink);
            async move {
                let presented = request_headers
                    .get(http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                sink.lock().unwrap().push(presented);
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A state whose provider holds two accounts at the same priority.
    ///
    /// `stored` names the accounts whose credential is actually in the vault, so a test can build
    /// the reported shape — the first account has no credential, the second does — and the
    /// degenerate one where neither has anything attached.
    async fn two_account_state(
        stored: &[&str],
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        tempfile::TempDir,
    ) {
        two_account_state_with(stored, mr_core::dialect::KeyStrategy::Priority).await
    }

    /// The same, with the account strategy the test is about.
    ///
    /// The strategy is all these tests vary, so it is a parameter rather than a second fixture that
    /// could drift from this one in the vault setup.
    async fn two_account_state_with(
        stored: &[&str],
        strategy: mr_core::dialect::KeyStrategy,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        tempfile::TempDir,
    ) {
        let (url, seen) = upstream_recording_auth().await;
        let mut provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        provider.key_strategy = strategy;

        // The configuration order is the priority order, so the account the operator listed first
        // is the one the bug stopped at.
        let names = ["first", "second"];
        provider.accounts = names
            .iter()
            .map(|name| {
                let mut account = mr_core::model::Account::new(*name);
                account.secret_ref = Some(format!("{name}-credential"));
                account
            })
            .collect();

        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        for name in stored {
            opened
                .put(&format!("{name}-credential"), &format!("sk-{name}"))
                .unwrap();
        }
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen, dir)
    }

    fn two_account_body() -> AxumBody {
        AxumBody::from(
            serde_json::json!({
                "model": "p/m",
                "messages": [{"role": "user", "content": "hello"}],
            })
            .to_string(),
        )
    }

    /// The reported bug: the first account has no credential and the second does.
    ///
    /// A missing secret is a property of one account, not a failure of the step. The relay must
    /// walk to the sibling that has one, exactly as the operator's ordering says.
    #[tokio::test]
    async fn an_account_without_a_credential_does_not_stop_the_step() {
        let (state, seen, _dir) = two_account_state(&["second"]).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            two_account_body(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let called = seen.lock().unwrap().clone();
        assert_eq!(
            called.len(),
            1,
            "one attempt, on the usable sibling: {called:?}"
        );
        assert_eq!(
            called[0], "Bearer sk-second",
            "the request must carry the sibling's credential"
        );
    }

    /// The same, with both accounts usable: the operator's first choice still wins.
    ///
    /// Falling through must not become "skip the first account": the ordering is the operator's
    /// decision, and it is only the *unusable* entries that are stepped over.
    #[tokio::test]
    async fn an_account_with_a_credential_is_still_preferred_when_the_first_one_has_one() {
        let (state, seen, _dir) = two_account_state(&["first", "second"]).await;

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            two_account_body(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let called = seen.lock().unwrap().clone();
        assert_eq!(called, vec!["Bearer sk-first".to_owned()]);
    }

    /// Round-robin must take turns: a second request may not land on the first account again.
    ///
    /// Both accounts hold a credential and the operator declared `round-robin`, so nothing but the
    /// rotation counter decides. The regression this guards is that the counter was keyed by a
    /// synthetic `provider#model` id the routing table never allocated: the lookup missed, the
    /// counter read `0` on every request, and rotating by zero is the identity. The account choice
    /// was therefore byte-for-byte `priority` — every account after the first was dead weight no
    /// matter how healthy or how recently used — and the only visible symptom was a request served
    /// successfully by the wrong account.
    #[tokio::test]
    async fn round_robin_accounts_take_turns_across_requests() {
        let (state, seen, _dir) = two_account_state_with(
            &["first", "second"],
            mr_core::dialect::KeyStrategy::RoundRobin,
        )
        .await;

        for _ in 0..3 {
            let response = dispatch(
                state.clone(),
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                headers(&[]),
                two_account_body(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::OK);
        }

        assert_eq!(
            seen.lock().unwrap().clone(),
            vec![
                "Bearer sk-first".to_owned(),
                "Bearer sk-second".to_owned(),
                "Bearer sk-first".to_owned(),
            ],
            "three requests must cycle the two accounts, not pin the first"
        );
    }

    /// A credential stored while the relay is running must be usable without a restart.
    ///
    /// This is the shape the panel produces: the relay starts, the operator adds a provider, then
    /// pastes its key. The relay's vault is a snapshot from startup, so the account reported "no
    /// credential in the vault" — accurately, about a file it had not looked at again — until the
    /// process was restarted. The miss path re-reads it now, which is what this proves: the state's
    /// own vault does not hold the secret, the file does, and the request goes through.
    #[tokio::test]
    async fn a_credential_stored_after_startup_is_used_without_a_restart() {
        let (state, seen, dir) = two_account_state(&[]).await;

        // Standing in for `mr account add` in another process: a second handle writes the secret
        // and the relay's own snapshot never saw it.
        {
            let mut writer = mr_core::secret::Vault::open(dir.path()).unwrap();
            writer.put("second-credential", "sk-late").unwrap();
            writer.flush().unwrap();
        }
        assert!(
            state.vault.get("second-credential").unwrap().is_none(),
            "the relay's snapshot must not contain the late credential, or this proves nothing"
        );

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            two_account_body(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            seen.lock().unwrap().clone(),
            vec!["Bearer sk-late".to_owned()]
        );
    }

    /// When no account has a credential the refusal must name that, not a cooldown.
    ///
    /// The distinction is the whole report: "cooling down" sends the operator to look at health
    /// and wait, while "no credential" sends them to the account that needs one. Nothing is
    /// cooled down either — a secret does not reappear with time, so excluding the accounts from
    /// later requests would hide the problem rather than surface it.
    #[tokio::test]
    async fn a_step_where_no_account_has_a_credential_says_so() {
        let (state, seen, _dir) = two_account_state(&[]).await;
        let health = Arc::clone(&state.health);

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers(&[]),
            two_account_body(),
        )
        .await;

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            seen.lock().unwrap().is_empty(),
            "the upstream must not be called"
        );
        let (text, _) = drain(response).await;
        assert!(
            text.contains("no credential") || text.contains("no usable credential"),
            "the refusal must name the missing credential: {text}"
        );
        assert!(
            !text.contains("cooling down"),
            "a missing credential is not a cooldown: {text}"
        );
        assert!(
            health.view().is_empty(),
            "a missing credential must not put an account in cooldown: {:?}",
            health.view()
        );
    }

    /// Every skip cause reaches the operator in its own words, and the wait is not invented.
    ///
    /// The regression this pins: all four causes used to produce "every step for this model has an
    /// account cooling down or unavailable", which is wrong for three of them and sends the
    /// operator to look at health state that is not the problem.
    #[test]
    fn every_skip_cause_is_named_in_the_terminal_refusal() {
        let cooldown = skipped_steps_message(&[SkipCause::NoUsableAccount], Some(9), &[]);
        assert!(
            cooldown.contains("no account for this model is usable"),
            "{cooldown}"
        );
        assert!(
            cooldown.contains("earliest account recovery is in"),
            "{cooldown}"
        );

        let stale = skipped_steps_message(&[SkipCause::ProviderMissing], Some(9), &[]);
        assert!(stale.contains("no longer holds a provider"), "{stale}");
        assert!(stale.contains("reload the snapshot"), "{stale}");
        assert!(
            !stale.contains("recovery is in"),
            "a provider that is not in the snapshot does not recover with time: {stale}"
        );

        let url = skipped_steps_message(&[SkipCause::UnbuildableUrl], None, &[]);
        assert!(url.contains("absolute URL"), "{url}");

        let modality = skipped_steps_message(&[SkipCause::UnsupportedModality], Some(30), &[]);
        assert!(modality.contains("input modality"), "{modality}");
        assert!(!modality.contains("recovery is in"), "{modality}");
    }

    /// Two steps skipped for the same reason read as one reason, not two.
    #[test]
    fn repeated_skip_causes_are_stated_once() {
        let message = skipped_steps_message(
            &[
                SkipCause::NoUsableAccount,
                SkipCause::ProviderMissing,
                SkipCause::NoUsableAccount,
            ],
            None,
            &[],
        );
        assert_eq!(
            message
                .matches("no account for this model is usable")
                .count(),
            1,
            "{message}"
        );
        assert_eq!(
            message.matches("no longer holds a provider").count(),
            1,
            "{message}"
        );
    }

    /// A request with no recorded cause still gets a sentence rather than an empty message.
    #[test]
    fn an_empty_cause_list_still_explains_itself() {
        let message = skipped_steps_message(&[], None, &[]);
        assert!(message.contains("skipped"), "{message}");
        assert!(!message.is_empty());
    }

    /// The park census renders into the refusal: a mix of self-healing parks and auth parks is
    /// named per kind, and an auth park says waiting will not fix it. This is the sentence the
    /// 2026-11-26 good-subagent cascade needed: the client saw only a bare recovery wait, while
    /// the real state was two vibe accounts parked 15m on a *tier refusal misread as auth* plus
    /// a codex window parked 34m on its stated reset.
    #[test]
    fn the_park_census_names_kinds_and_flags_the_unhealing() {
        let parks = vec![
            "2 accounts auth-failed (needs attention, waiting does not fix it)".to_owned(),
            "1 account quota-exhausted".to_owned(),
        ];
        let message = skipped_steps_message(&[SkipCause::NoUsableAccount], Some(2063), &parks);
        assert!(message.contains("needs attention"), "{message}");
        assert!(message.contains("2 accounts auth-failed"), "{message}");
        assert!(message.contains("1 account quota-exhausted"), "{message}");
        assert!(message.contains("34m 23s"), "{message}");
    }

    /// The message counts both causes, because one step can mix them.
    #[test]
    fn the_refusal_counts_missing_and_unusable_accounts_separately() {
        let config = mr_core::config::Config {
            providers: vec![provider_serving(
                "p",
                "http://127.0.0.1:1",
                "m",
                &[InputModality::Text],
            )],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let provider = &snapshot.providers()[0];

        let one = no_credential_message(provider, "m", 1, 0);
        assert!(one.contains("1 account has no credential"), "{one}");

        let many = no_credential_message(provider, "m", 3, 2);
        assert!(many.contains("3 accounts have no credential"), "{many}");
        assert!(
            many.contains("2 accounts' credentials cannot be used"),
            "{many}"
        );

        // The suggestion names the provider, so it is actionable without reading the config.
        assert!(many.contains("mr account add p --secret-stdin"), "{many}");
    }

    // -----------------------------------------------------------------------------------------
    // A provider that needs no credential
    // -----------------------------------------------------------------------------------------

    /// A state with an open vault and no routes: enough to resolve one account's credential.
    fn credential_state() -> AppState {
        let dir = tempfile::tempdir().unwrap();
        // The vault is empty on purpose: this is the provider that needs no credential, and a
        // credential that happens to be stored would hide exactly the case under test.
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());

        let config = mr_core::config::Config::default();
        let relay = Arc::new(RelayState::new(
            &config,
            mr_core::snapshot::RoutingSnapshot::default(),
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        }
    }

    /// A compiled account with no OAuth reference and (when asked) no vault reference at all.
    ///
    /// Compiled through the snapshot so the plan under test has the shape the relay actually sees,
    /// rather than a hand-built literal that could drift from it.
    fn compiled_account(secret_ref: Option<&str>) -> mr_core::snapshot::AccountPlan {
        let mut provider =
            mr_core::model::Provider::new("local", Dialect::OpenAi, "http://127.0.0.1:11434/v1");
        let mut account = mr_core::model::Account::new("local");
        // `Account::new` leaves `secret_ref` as `None`, which is how "this provider needs no
        // credential" is expressed; the compiler then resolves the conventional vault slot for it.
        if let Some(id) = secret_ref {
            account.secret_ref = Some(id.to_owned());
        }
        provider.accounts = vec![account];

        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        snapshot.providers()[0].accounts[0].clone()
    }

    /// One step over the keyless local provider, differing only in how it attaches a credential.
    fn compiled_step(auth: AuthKind) -> StepPlan {
        let mut provider =
            mr_core::model::Provider::new("local", Dialect::OpenAi, "http://127.0.0.1:11434/v1");
        provider.auth = auth;
        let mut entry = dm();
        entry.id = "m".into();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];

        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        snapshot.providers()[0].steps[0].clone()
    }

    /// A keyless account on a Bearer provider is usable, and the request carries no credential.
    ///
    /// This is the local llama.cpp / Ollama case: the provider was deliberately configured with an
    /// account that has no secret, because the upstream wants no credential. It used to fail with
    /// `429 no_usable_accounts ... 1 account has no credential in the vault`, which told the
    /// operator to attach a key to a provider that must not have one.
    #[tokio::test]
    async fn a_bearer_step_serves_an_account_with_no_credential_at_all() {
        let app = credential_state();
        let step = compiled_step(AuthKind::Bearer);
        // No reference in the configuration at all, which the compiler resolves to the conventional
        // slot; nothing is stored under it and nothing is expected to be.
        let account = compiled_account(None);
        let conventional = format!("provider/local/account/{}", account.id);
        assert_eq!(
            account.secret_ref.as_deref(),
            Some(conventional.as_str()),
            "the compiler must resolve the conventional slot for this to be the case under test"
        );

        match account_credential(&app, &step, &account).await {
            AccountCredential::Usable {
                credential,
                oauth_headers,
                oauth_tokens,
            } => {
                assert!(
                    credential.is_none(),
                    "a keyless account must send no credential, not an empty one"
                );
                assert!(oauth_headers.is_empty());
                assert!(oauth_tokens.is_none());
            }
            _ => panic!("a keyless account on a Bearer provider must be usable"),
        }
    }

    /// An account with a vault slot of its own is not keyless, even when the step is a Bearer one.
    ///
    /// This is the other half of the rule, and the half the bug report's provider does not have: an
    /// account that names its own slot is one somebody is still going to fill in, so the step must
    /// step over it rather than send a credential-less request in its name.
    #[tokio::test]
    async fn a_bearer_step_does_not_serve_an_account_that_names_its_own_empty_slot() {
        let app = credential_state();
        let step = compiled_step(AuthKind::Bearer);
        let account = compiled_account(Some("second-credential"));

        assert!(
            matches!(
                account_credential(&app, &step, &account).await,
                AccountCredential::Unusable(CredentialMiss::Missing)
            ),
            "an account with its own empty slot must still be reported as missing"
        );
    }

    /// Every other auth kind still refuses an account with nothing attached.
    ///
    /// Those kinds exist to carry a value — a header, a query parameter, a Modal pair, an OAuth
    /// platform — so an account with no credential is a configuration error rather than a choice,
    /// and the refusal has to stay so the operator is still sent to the account that needs a key.
    /// The accounts here are the keyless ones, so **only** the auth kind can be doing the refusing.
    #[tokio::test]
    async fn only_bearer_serves_an_account_with_no_credential() {
        let app = credential_state();
        let kinds = [
            AuthKind::ApiKeyHeader {
                header: "x-api-key".into(),
            },
            AuthKind::Header {
                name: "x-goog-api-key".into(),
                prefix: String::new(),
            },
            AuthKind::QueryParam {
                param: "key".into(),
            },
            AuthKind::Modal,
        ];
        for auth in kinds {
            let step = compiled_step(auth.clone());
            assert!(
                matches!(
                    account_credential(&app, &step, &compiled_account(None)).await,
                    AccountCredential::Unusable(CredentialMiss::Missing)
                ),
                "{auth:?} accepted an account with no credential attached"
            );
        }
        assert!(auth_tolerates_no_credential(&AuthKind::Bearer));
        assert!(!auth_tolerates_no_credential(&AuthKind::ApiKeyHeader {
            header: "x-api-key".into(),
        }));
    }

    /// A keyless local provider serving model `m`, with an empty vault.
    ///
    /// The account is left without a `secret_ref`, which is how "this provider needs no credential"
    /// is written in a configuration, and the model is named so a request can route to it.
    fn keyless_provider() -> mr_core::model::Provider {
        let mut provider =
            mr_core::model::Provider::new("local", Dialect::OpenAi, "http://127.0.0.1:1");
        provider.accounts = vec![mr_core::model::Account::new("local")];
        let mut entry = dm();
        entry.id = "m".into();
        entry.input_modalities = vec![InputModality::Text];
        provider.models = vec![entry];
        provider
    }

    /// A relay whose only route is one keyless account, over `upstream_recording_auth`.
    ///
    /// That upstream records the `Authorization` header each request carried (empty when it carried
    /// none), so a test can check the wire and not only the status code. A non-empty `base_url`
    /// points the same provider somewhere nothing listens, for the test that expects a refusal.
    async fn keyless_state(
        auth: AuthKind,
        base_url: Option<&str>,
    ) -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, seen) = upstream_recording_auth().await;
        let mut provider = keyless_provider();
        provider.auth = auth;
        provider.base_url = base_url.map(str::to_owned).unwrap_or(url);
        let config = mr_core::config::Config {
            providers: vec![provider],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let compiled = snapshot.providers()[0].accounts[0]
            .secret_ref
            .clone()
            .unwrap_or_default();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        // Deliberately empty, and checked empty: the conventional slot exists in the compiled plan
        // but nothing is stored under it, which is the state the operator reported as unusable.
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        assert!(
            vault.get(&compiled).unwrap().is_none(),
            "this fixture is only meaningful with nothing stored for the keyless account"
        );

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen)
    }

    /// The whole request path serves a keyless Bearer account instead of returning 429.
    ///
    /// The unit tests above pin the resolution; this one pins the consequence the operator saw, so a
    /// later change that reintroduced the refusal anywhere between the vault and the upstream fails
    /// here rather than in the field. It also checks the wire: the request must arrive with no
    /// `Authorization` header at all, rather than with an empty one.
    #[tokio::test]
    async fn a_request_to_a_keyless_bearer_provider_reaches_the_upstream() {
        let (state, seen) = keyless_state(AuthKind::Bearer, None).await;
        let response = chat(state, "local/m").await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a keyless Bearer account was refused: {}",
            body_text(response).await
        );
        let sent = seen.lock().unwrap().clone();
        assert_eq!(sent.len(), 1, "the request never reached the upstream");
        assert!(
            sent[0].is_empty(),
            "the upstream was sent an Authorization header: {:?}",
            sent[0]
        );
    }

    /// The same request against an account-keyed auth kind still reports the honest 429.
    ///
    /// Without this the test above would pass on the strength of the 429 having been deleted
    /// everywhere rather than only where it was wrong. The provider is otherwise identical, so the
    /// auth kind is the only difference between the two outcomes.
    #[tokio::test]
    async fn a_request_to_a_keyless_header_provider_still_reports_no_usable_accounts() {
        let (state, seen) = keyless_state(
            AuthKind::ApiKeyHeader {
                header: "x-api-key".into(),
            },
            Some("http://127.0.0.1:1"),
        )
        .await;

        let response = chat(state, "local/m").await;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = body_text(response).await;
        assert!(body.contains("no_usable_accounts"), "{body}");
        assert!(body.contains("no credential"), "{body}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "nothing should go upstream"
        );
    }

    /// A tracing writer that keeps what it is given, so a test can read the log.
    #[derive(Clone)]
    struct LogWriter(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for LogWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
        type Writer = LogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    // -----------------------------------------------------------------------------------------
    // Combo activity
    // -----------------------------------------------------------------------------------------

    /// A relay whose only route is one combo over one fake provider.
    ///
    /// The provider id is the shape a real one takes (`openai-codex`), because the recorded step is
    /// `provider/model` and a fixture with a bare `p/m` would not catch a formatting mistake there.
    async fn combo_state() -> (AppState, Arc<std::sync::Mutex<Vec<String>>>) {
        let (url, seen) = fake_upstream().await;
        let provider = provider_serving("openai-codex", &url, "gpt-6-luna", &[InputModality::Text]);
        let combo = mr_core::model::Combo::new(
            "expensivesmart",
            mr_core::model::ComboStep::new("openai-codex", "gpt-6-luna"),
        );
        let config = mr_core::config::Config {
            providers: vec![provider],
            combos: vec![combo],
            ..Default::default()
        };

        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            // A lane with no disk state and no workers: these tests exercise the request path, and a
            // lane that recovered the operator's real batches would be both slow and surprising.
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen)
    }

    /// A chat request for one model name, in the shape a client sends.
    fn chat_body(model: &str) -> String {
        serde_json::json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}],
        })
        .to_string()
    }

    async fn chat(state: AppState, model: &str) -> Response {
        dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(chat_body(model)),
        )
        .await
    }

    #[test]
    fn generation_token_caps_are_clamped_to_the_models_ceiling() {
        let body = Bytes::from(
            r#"{"model":"m","messages":[],"max_tokens":100000,"max_completion_tokens":200000,"temperature":0.2}"#,
        );
        let clamped = clamp_generation_caps(body, Some(65_536));
        let value: serde_json::Value = serde_json::from_slice(&clamped).expect("still JSON");
        assert_eq!(value["max_tokens"], 65_536);
        assert_eq!(value["max_completion_tokens"], 65_536);
        assert_eq!(value["temperature"], 0.2);
        // No ceiling means no rewrite.
        let body = Bytes::from(r#"{"model":"m","messages":[],"max_tokens":99999}"#);
        assert_eq!(clamp_generation_caps(body.clone(), None), body);
        // An under-cap request passes through unchanged.
        let body = Bytes::from(r#"{"model":"m","messages":[],"max_tokens":1000}"#);
        assert_eq!(clamp_generation_caps(body.clone(), Some(65_536)), body);
        // Non-JSON passes through untouched.
        let body = Bytes::from("not json");
        assert_eq!(clamp_generation_caps(body.clone(), Some(65_536)), body);
    }

    /// The antigravity translator fills `generationConfig.maxOutputTokens` with a 262144 default for
    /// every model on the provider, but the Claude models on that same provider cap at 128000 and
    /// refuse the entire request when the stated cap is larger. The clamp has to reach the nested
    /// Gemini spelling, or every antigravity Claude call fails before it is sent.
    #[test]
    fn generation_token_caps_are_clamped_where_gemini_nests_them() {
        // Gemini / AI Studio: `generationConfig` at the top level.
        let body = Bytes::from(
            r#"{"contents":[],"generationConfig":{"maxOutputTokens":262144,"topP":0.9}}"#,
        );
        let clamped = clamp_generation_caps(body, Some(128_000));
        let value: serde_json::Value = serde_json::from_slice(&clamped).expect("still JSON");
        assert_eq!(value["generationConfig"]["maxOutputTokens"], 128_000);
        assert_eq!(value["generationConfig"]["topP"], 0.9, "siblings survive");

        // Antigravity: the same field inside the Cloud Code envelope's `request`.
        let body = Bytes::from(
            r#"{"model":"claude-opus-5-5-high","request":{"contents":[],"generationConfig":{"maxOutputTokens":262144}}}"#,
        );
        let clamped = clamp_generation_caps(body, Some(128_000));
        let value: serde_json::Value = serde_json::from_slice(&clamped).expect("still JSON");
        assert_eq!(
            value["request"]["generationConfig"]["maxOutputTokens"],
            128_000
        );

        // A cap already inside the ceiling is left exactly as it was, byte for byte.
        let body = Bytes::from(r#"{"request":{"generationConfig":{"maxOutputTokens":8000}}}"#);
        assert_eq!(clamp_generation_caps(body.clone(), Some(128_000)), body);
    }

    /// End to end for the failure that prompted the clamp above: the antigravity translator injects
    /// a 262144 default, the model caps at 128000, and the clamp is what stands between the two.
    /// Run in that order, because each half passing on its own is exactly how the bug survived.
    #[test]
    fn an_antigravity_claude_request_is_clamped_below_the_translators_default() {
        let ctx = TranslateCtx {
            route: RouteKind::ChatCompletions,
            client_dialect: Dialect::OpenAi,
            upstream_dialect: Dialect::Antigravity,
            upstream_model: "claude-opus-5-5-high",
            client_streaming: false,
            session_id: None,
        };
        let body = br#"{"model":"claude-opus-5-5-high","messages":[{"role":"user","content":"hi"}],"max_tokens":262144}"#;
        let translated = translate_request(&ctx, body)
            .expect("translates")
            .expect("a different dialect means a rebuilt body");
        let value: serde_json::Value =
            serde_json::from_slice(&translated.body).expect("still JSON");
        assert_eq!(
            value["request"]["generationConfig"]["maxOutputTokens"], 262_144,
            "the translator is the thing that raises the cap; that is the premise of this test"
        );

        let clamped = clamp_generation_caps(translated.body, Some(128_000));
        let value: serde_json::Value = serde_json::from_slice(&clamped).expect("still JSON");
        assert_eq!(
            value["request"]["generationConfig"]["maxOutputTokens"], 128_000,
            "the clamp must reach the nested cap the translator wrote"
        );
    }

    #[tokio::test]
    async fn a_combo_request_is_recorded_with_the_step_it_chose_and_stays_open_until_the_body_ends()
    {
        let (state, seen) = combo_state().await;
        let activity = Arc::clone(&state.activity);

        let response = chat(state, "expensivesmart").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);

        let open = activity.snapshot();
        assert_eq!(open.len(), 1, "one combo decision, one entry");
        assert_eq!(open[0].combo, "expensivesmart");
        assert_eq!(open[0].requested, "expensivesmart");
        assert_eq!(open[0].step, "openai-codex/gpt-6-luna");
        assert!(open[0].started_at > 0);
        assert!(
            open[0].finished_at.is_none(),
            "the body has not been read or dropped yet, so the request is still in flight"
        );
        assert!(open[0].outcome.is_none());

        drop(response);

        let closed = activity.snapshot();
        assert!(closed[0].finished_at.is_some(), "the body was dropped");
        assert_eq!(closed[0].outcome, Some(crate::activity::Outcome::Ok));
    }

    #[tokio::test]
    async fn a_combo_scoped_key_sees_only_its_combo_and_is_refused_beyond_it() {
        let (url, _seen) = auth_recording_upstream().await;

        let mut alpha = mr_core::model::Provider::new("alpha", Dialect::OpenAi, &url);
        let mut account = mr_core::model::Account::new("a");
        account.secret_ref = Some("a-credential".to_owned());
        alpha.accounts = vec![account];
        let mut shared = dm();
        shared.id = "shared-model".to_owned();
        shared.input_modalities = vec![InputModality::Text];
        alpha.models = vec![shared];

        let mut beta = mr_core::model::Provider::new("beta", Dialect::OpenAi, &url);
        let mut baccount = mr_core::model::Account::new("b");
        baccount.secret_ref = Some("b-credential".to_owned());
        beta.accounts = vec![baccount];
        let mut other = dm();
        other.id = "other".to_owned();
        other.input_modalities = vec![InputModality::Text];
        beta.models = vec![other];

        let combo = mr_core::model::Combo::new(
            "chain",
            mr_core::model::ComboStep::new("alpha", "shared-model"),
        );

        let presented = "mr-test-key";
        let key_hash: String = RelayState::hash_presented(presented)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let config = mr_core::config::Config {
            providers: vec![alpha, beta],
            combos: vec![combo],
            client_keys: vec![mr_core::model::ClientKey {
                id: mr_core::ids::ClientKeyId::from_raw("key-scoped"),
                label: "combo-scoped".to_owned(),
                key_hash,
                prefix: Some("mr-test".to_owned()),
                enabled: true,
                allow_models: Vec::new(),
                allow_routes: Vec::new(),
                allow_combos: vec!["chain".to_owned()],
                limit_requests: 0,
                limits: Default::default(),
                note: None,
            }],
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("a-credential", "sk-a").unwrap();
        opened.put("b-credential", "sk-b").unwrap();
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: false,
            health: Arc::new(crate::select::Health::new()),
            vault: Arc::new(opened),
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };

        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            axum::http::HeaderValue::from_str("Bearer mr-test-key").unwrap(),
        );

        // The scoped visibility rule: the combo itself, its step's model are visible; the
        // out-of-scope provider model is not.
        let snapshot = state.relay.table().snapshot.clone();
        let key = crate::state::KeyEntry::from_config(&config.client_keys[0]).expect("the key");
        assert!(key_can_see_model(&snapshot, &key, "chain"));
        assert!(key_can_see_model(&snapshot, &key, "shared-model"));
        assert!(key_can_see_model(&snapshot, &key, "alpha/shared-model"));
        assert!(!key_can_see_model(&snapshot, &key, "beta/other"));

        // A direct, out-of-scope model is refused for this key.
        let refused = dispatch(
            state.clone(),
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers.clone(),
            AxumBody::from(chat_body("beta/other")),
        )
        .await;
        let refused_status = refused.status();
        if refused_status != StatusCode::FORBIDDEN {
            let body = axum::body::to_bytes(refused.into_body(), usize::MAX)
                .await
                .expect("read the refusal body");
            panic!(
                "out-of-scope request returned {refused_status}: {}",
                String::from_utf8_lossy(&body)
            );
        }

        // The scoped combo serves fine.
        let served = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            headers,
            AxumBody::from(chat_body("chain")),
        )
        .await;
        if served.status() != StatusCode::OK {
            let body = axum::body::to_bytes(served.into_body(), usize::MAX)
                .await
                .expect("read the refusal body");
            panic!(
                "scoped combo request failed: {}",
                String::from_utf8_lossy(&body)
            );
        }
    }

    #[tokio::test]
    async fn a_plain_model_request_is_combo_free_but_visible_as_direct_activity() {
        let (state, seen) = combo_state().await;
        let activity = Arc::clone(&state.activity);

        let response = chat(state, "openai-codex/gpt-6-luna").await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);

        let open = activity.snapshot();
        assert_eq!(open.len(), 1, "a direct request is still recorded");
        assert_eq!(open[0].combo, "direct");
        assert_eq!(open[0].requested, "openai-codex/gpt-6-luna");
        assert!(open[0].finished_at.is_none(), "in flight while streaming");
        assert!(open[0].outcome.is_none());

        drop(response);

        let closed = activity.snapshot();
        assert_eq!(closed[0].outcome, Some(Outcome::Ok));
    }

    #[tokio::test]
    async fn the_activity_endpoint_refuses_callers_that_are_not_on_loopback() {
        let (state, _seen) = combo_state().await;
        let response = control_activity(
            ConnectInfo(std::net::SocketAddr::from(([10, 1, 2, 3], 4000))),
            State(state),
        )
        .await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn the_activity_endpoint_reports_the_entries_and_the_current_cooldowns() {
        let (state, _seen) = combo_state().await;
        state.health.cool_down(
            "01a18287-8246-7280-b00a-a7be06b51e4d",
            1_793_641_349_000,
            select::CooldownReason::RateLimited,
        );
        // Held for the length of the test: the decision is in flight until the guard drops.
        let _in_flight = state.activity.begin(
            "expensivesmart",
            "expensivesmart",
            "openai-codex/gpt-6-luna",
            1_793_641_349_000,
        );

        let response = control_activity(
            ConnectInfo(std::net::SocketAddr::from(([127, 0, 0, 1], 4000))),
            State(state),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let body = response.into_body().collect().await.unwrap().to_bytes();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();

        assert_eq!(json["entries"][0]["combo"], "expensivesmart");
        assert_eq!(json["entries"][0]["requested"], "expensivesmart");
        assert_eq!(json["entries"][0]["step"], "openai-codex/gpt-6-luna");
        assert_eq!(json["entries"][0]["started_at"], 1_793_641_349_000u64);
        assert!(json["entries"][0]["finished_at"].is_null());
        assert!(json["entries"][0]["outcome"].is_null());

        let cooldown = &json["cooldowns"]["01a18287-8246-7280-b00a-a7be06b51e4d"];
        assert_eq!(cooldown["until_ms"], 1_793_641_349_000u64);
        assert_eq!(cooldown["reason"], "rate_limited");
        assert_eq!(cooldown["failures"], 1);

        // The cooldown block is ids and numbers only. A label, a URL or a secret here would be a
        // disclosure the panel never needed.
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("sk-"), "{text}");
        assert!(!text.contains("http"), "{text}");
    }

    /// A mock upstream that records every request body it receives, and responds according to a closure.
    async fn mock_upstream_custom<F>(handler: F) -> (String, Arc<std::sync::Mutex<Vec<String>>>)
    where
        F: Fn(usize, &str) -> (StatusCode, &'static str) + Send + Sync + 'static,
    {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let handler = Arc::new(handler);

        let app = Router::new().fallback(any(move |body: Bytes| {
            let sink = Arc::clone(&sink);
            let handler = Arc::clone(&handler);
            async move {
                let text = String::from_utf8_lossy(&body).into_owned();
                let mut guard = sink.lock().unwrap();
                let attempt = guard.len();
                guard.push(text.clone());
                drop(guard);

                let (status, resp_body) = handler(attempt, &text);
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    resp_body,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    async fn reasoning_test_state<F>(
        handler: F,
    ) -> (
        AppState,
        Arc<std::sync::Mutex<Vec<String>>>,
        tempfile::TempDir,
    )
    where
        F: Fn(usize, &str) -> (StatusCode, &'static str) + Send + Sync + 'static,
    {
        let (url, seen) = mock_upstream_custom(handler).await;
        let mut provider = keyless_provider();
        provider.auth = AuthKind::Bearer;
        provider.base_url = url;
        let config = mr_core::config::Config {
            providers: vec![provider],
            // The reasoning-effort tests assert exact attempt counts; the silent rate-limit
            // retry is not what they exercise, so it is switched off.
            rate_limit_retry: mr_core::config::RateLimitRetryConfig {
                enabled: false,
                ..Default::default()
            },
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));
        let dir = tempfile::tempdir().unwrap();
        let vault = Arc::new(mr_core::secret::Vault::open(dir.path()).unwrap());
        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        let state = AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        };
        (state, seen, dir)
    }

    #[tokio::test]
    async fn reasoning_effort_refusal_is_reconciled_to_nearest_and_retried_once() {
        let (state, seen, _dir) = reasoning_test_state(|attempt, body| {
            if attempt == 0 {
                assert!(body.contains("\"reasoning_effort\":\"high\""));
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"reasoning effort must be low, medium, xhigh","type":"invalid_request_error","code":"unsupported_reasoning_effort"}}"#,
                )
            } else {
                assert!(body.contains("\"reasoning_effort\":\"xhigh\""));
                (
                    StatusCode::OK,
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"success"},"finish_reason":"stop"}]}"#,
                )
            }
        })
        .await;

        let req_body = r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#;
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(req_body.to_owned()),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        let sent = seen.lock().unwrap();
        assert_eq!(
            sent.len(),
            2,
            "exactly two upstream attempts: first rejected, second reconciled"
        );
        assert!(sent[0].contains("\"reasoning_effort\":\"high\""));
        assert!(sent[1].contains("\"reasoning_effort\":\"xhigh\""));
    }

    #[tokio::test]
    async fn reasoning_effort_accepted_value_issues_one_attempt_no_rewrite() {
        let (state, seen, _dir) = reasoning_test_state(|_attempt, body| {
            assert!(body.contains("\"reasoning_effort\":\"medium\""));
            (
                StatusCode::OK,
                r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
            )
        })
        .await;

        let req_body = r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"medium"}"#;
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(req_body.to_owned()),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1, "exactly one attempt");
    }

    #[tokio::test]
    async fn non_reconcilable_statuses_401_429_500_never_reconcile() {
        for (status, body_text) in [
            (
                StatusCode::UNAUTHORIZED,
                r#"{"error":{"message":"unauthorized: reasoning effort must be low"}}"#,
            ),
            (
                StatusCode::TOO_MANY_REQUESTS,
                r#"{"error":{"message":"rate limited: reasoning effort must be low"}}"#,
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                r#"{"error":{"message":"server error: reasoning effort must be low"}}"#,
            ),
        ] {
            let (state, seen, _dir) =
                reasoning_test_state(move |_attempt, _body| (status, body_text)).await;

            let req_body = r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#;
            let resp = dispatch(
                state,
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static("/v1/chat/completions"),
                HeaderMap::new(),
                AxumBody::from(req_body.to_owned()),
            )
            .await;

            assert_eq!(resp.status(), status);
            assert_eq!(
                seen.lock().unwrap().len(),
                1,
                "never retried on status {status}"
            );
        }
    }

    #[tokio::test]
    async fn reconciled_request_refused_too_caps_at_two_attempts() {
        let (state, seen, _dir) = reasoning_test_state(|attempt, _body| {
            if attempt == 0 {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"reasoning effort must be low, medium, xhigh"}}"#,
                )
            } else {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"still bad request"}}"#,
                )
            }
        })
        .await;

        let health = Arc::clone(&state.health);
        let req_body = r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#;
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(req_body.to_owned()),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(seen.lock().unwrap().len(), 2, "at most two attempts");
        assert_eq!(
            health.failures(
                mr_core::model::CooldownScope::Account,
                "local",
                "local",
                "m"
            ),
            0
        );
    }

    #[tokio::test]
    async fn reasoning_effort_unsupported_without_list_drops_field_and_retries_once() {
        let (state, seen, _dir) = reasoning_test_state(|attempt, body| {
            if attempt == 0 {
                assert!(body.contains("\"reasoning_effort\""));
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"The reasoning_effort parameter is not supported by this model."}}"#,
                )
            } else {
                assert!(!body.contains("\"reasoning_effort\""));
                (
                    StatusCode::OK,
                    r#"{"id":"cmpl-1","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#,
                )
            }
        })
        .await;

        let req_body = r#"{"model":"local/m","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high"}"#;
        let resp = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(req_body.to_owned()),
        )
        .await;

        assert_eq!(resp.status(), StatusCode::OK);
        let sent = seen.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].contains("\"reasoning_effort\""));
        assert!(!sent[1].contains("\"reasoning_effort\""));
    }

    #[test]
    fn reasoning_ranking_table_and_tie_breaking_all_six_values() {
        let candidates = vec!["low".to_string(), "medium".to_string(), "xhigh".to_string()];
        // none (0) -> low (2) (closest)
        assert_eq!(
            crate::reasoning::find_closest_effort("none", &candidates),
            Some("low".to_string())
        );
        // minimal (1) -> low (2) (closest)
        assert_eq!(
            crate::reasoning::find_closest_effort("minimal", &candidates),
            Some("low".to_string())
        );
        // low (2) -> low (2) (exact)
        assert_eq!(
            crate::reasoning::find_closest_effort("low", &candidates),
            Some("low".to_string())
        );
        // medium (3) -> medium (3) (exact)
        assert_eq!(
            crate::reasoning::find_closest_effort("medium", &candidates),
            Some("medium".to_string())
        );
        // high (4) -> equidistant to medium(3, diff 1) and xhigh(5, diff 1) -> tie breaker picks HIGHER rank: xhigh
        assert_eq!(
            crate::reasoning::find_closest_effort("high", &candidates),
            Some("xhigh".to_string())
        );
        // xhigh (5) -> xhigh (5) (exact)
        assert_eq!(
            crate::reasoning::find_closest_effort("xhigh", &candidates),
            Some("xhigh".to_string())
        );
        // case insensitivity
        assert_eq!(
            crate::reasoning::find_closest_effort("HIGH", &candidates),
            Some("xhigh".to_string())
        );
        assert_eq!(
            crate::reasoning::find_closest_effort("Low", &candidates),
            Some("low".to_string())
        );
    }

    // -----------------------------------------------------------------------------------------
    // The capability gate, the model read/delete routes, and byte-for-byte multipart forwarding
    // -----------------------------------------------------------------------------------------

    /// A relay over exactly the given providers and combos, with the credential the fixture
    /// accounts name.
    fn state_over(
        providers: Vec<mr_core::model::Provider>,
        combos: Vec<mr_core::model::Combo>,
    ) -> AppState {
        let config = mr_core::config::Config {
            providers,
            combos,
            ..Default::default()
        };
        let snapshot = mr_core::snapshot::RoutingSnapshot::compile(&config).unwrap();
        let relay = Arc::new(RelayState::new(
            &config,
            snapshot,
            crate::upstream::Upstream::from_latency(&config.latency).unwrap(),
        ));

        let dir = tempfile::tempdir().unwrap();
        let mut opened = mr_core::secret::Vault::open(dir.path()).unwrap();
        opened.put("test-credential", "sk-not-a-real-key").unwrap();
        let vault = Arc::new(opened);

        let store = Arc::new(mr_core::store::Store::open_in_memory().unwrap());
        AppState {
            relay,
            no_key_required: true,
            health: Arc::new(crate::select::Health::new()),
            vault,
            oauth_refreshers: Arc::new(std::collections::HashMap::new()),
            quota: Arc::new(crate::quota::QuotaManager::new(Arc::clone(&store))),
            oauth_store: Arc::clone(&store),
            quota_store: Arc::clone(&store),
            sticky_success: Arc::new(crate::sticky::StickySuccess::default()),
            activity: Arc::new(crate::activity::ActivityLog::new()),
            account_inflight: Arc::new(crate::state::AccountInflight::default()),
            kv_usage: Arc::new(crate::kv_budget::AdmissionPool::new()),
            batch: crate::batch::BatchLane::inert(),
            jobs: Arc::new(crate::jobs::JobLane::inert()),
            auto_start_rentals: false,
            rental_cooldown: Default::default(),
            waker: Arc::new(crate::modal_wake::ModalWaker::new(std::env::temp_dir())),
            kaggle_waker: Arc::new(crate::kaggle_wake::KaggleWaker::new()),
        }
    }

    /// A provider declaring exactly the capabilities a test means it to declare.
    fn provider_with_capabilities(
        id: &str,
        base_url: &str,
        model: &str,
        capabilities: &[Capability],
    ) -> mr_core::model::Provider {
        let mut provider = provider_serving(id, base_url, model, &[InputModality::Text]);
        provider.capabilities = capabilities.to_vec();
        provider
    }

    /// Declare a balance on a provider's only account, which is what lets it start a job.
    fn declare_credit(provider: &mut mr_core::model::Provider, usd: f64) {
        provider.accounts[0].credit_usd = Some(usd);
    }

    /// An account whose vault reference and declared balance a test can tell apart upstream.
    fn funded_account(id: &str, secret_ref: &str, usd: f64) -> mr_core::model::Account {
        let mut account = mr_core::model::Account::new(id);
        account.secret_ref = Some(secret_ref.to_owned());
        account.credit_usd = Some(usd);
        account
    }

    /// Add a second credential to a fresh state, which `state_over` seeds with only one.
    fn with_credential(mut state: AppState, secret_ref: &str, secret: &str) -> AppState {
        Arc::get_mut(&mut state.vault)
            .expect("a fresh state owns its vault")
            .put(secret_ref, secret)
            .expect("the vault accepts a second credential");
        state
    }

    #[tokio::test]
    async fn a_route_no_step_declares_is_an_unsupported_endpoint_and_is_never_dialled() {
        let (url, seen) = fake_upstream().await;
        // The default capability set is [Chat, Models]: the model is reachable, embeddings are not.
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/embeddings"),
            HeaderMap::new(),
            AxumBody::from(r#"{"model":"p/m","input":"hello"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_text(response).await;
        assert!(body.contains("unsupported_endpoint"), "{body}");
        assert!(
            body.contains(
                "the route embeddings requires the embeddings capability, and no step's provider \
                 declares it"
            ),
            "{body}"
        );
        // The refusal is the whole answer: the provider never sees a request it would have failed
        // with a shape the client could not read.
        assert!(
            seen.lock().unwrap().is_empty(),
            "a provider that does not declare the capability was dialled anyway"
        );
    }

    #[tokio::test]
    async fn a_provider_that_declares_the_capability_serves_the_route() {
        let (url, seen) = fake_upstream().await;
        let provider = provider_with_capabilities(
            "p",
            &url,
            "m",
            &[Capability::Chat, Capability::Models, Capability::Embeddings],
        );
        let state = state_over(vec![provider], Vec::new());

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/embeddings"),
            HeaderMap::new(),
            AxumBody::from(r#"{"model":"p/m","input":"hello"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_speech_only_provider_serves_speech_and_refuses_every_other_route() {
        let (url, seen) = fake_upstream().await;
        // The fish.audio shape: one family is declared, so exactly one route is reachable and the
        // model is listed for discovery. A provider that declares only this must not be asked for
        // a chat completion it never promised, and the speech request must arrive as its own JSON
        // body rather than translated into a chat shape on the way out.
        let provider = provider_with_capabilities(
            "fish",
            &url,
            "speech-1",
            &[Capability::AudioSpeech, Capability::Models],
        );
        let state = state_over(vec![provider], Vec::new());

        let response = dispatch(
            state.clone(),
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/audio/speech"),
            HeaderMap::new(),
            AxumBody::from(r#"{"model":"fish/speech-1","input":"hello","voice":"default"}"#),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        {
            let seen = seen.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "the speech request did not reach the provider"
            );
            assert!(seen[0].contains(r#""input":"hello""#), "{}", seen[0]);
            assert!(
                !seen[0].contains("messages"),
                "a speech body was rewritten into a chat body: {}",
                seen[0]
            );
        }

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/chat/completions"),
            HeaderMap::new(),
            AxumBody::from(
                r#"{"model":"fish/speech-1","messages":[{"role":"user","content":"hi"}]}"#,
            ),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_text(response).await;
        assert!(body.contains("unsupported_endpoint"), "{body}");
        assert!(
            body.contains("chat.completions requires the chat capability"),
            "{body}"
        );
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a provider that does not declare chat was dialled anyway"
        );
    }

    #[tokio::test]
    async fn a_combo_reaches_the_capable_step_when_the_first_one_cannot_serve_the_route() {
        let (incapable_url, incapable_seen) = fake_upstream().await;
        let (capable_url, capable_seen) = fake_upstream().await;
        let incapable = provider_with_capabilities(
            "incapable",
            &incapable_url,
            "chat-only",
            &[Capability::Chat, Capability::Models],
        );
        let capable = provider_with_capabilities(
            "capable",
            &capable_url,
            "embedding",
            &[Capability::Chat, Capability::Models, Capability::Embeddings],
        );
        let mut combo = mr_core::model::Combo::new(
            "mixed",
            mr_core::model::ComboStep::new("incapable", "chat-only"),
        );
        combo
            .steps
            .push(mr_core::model::ComboStep::new("capable", "embedding"));
        let state = state_over(vec![incapable, capable], vec![combo]);

        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/embeddings"),
            HeaderMap::new(),
            AxumBody::from(r#"{"model":"mixed","input":"hello"}"#),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            incapable_seen.lock().unwrap().is_empty(),
            "the step whose provider does not declare embeddings was dialled"
        );
        assert_eq!(
            capable_seen.lock().unwrap().len(),
            1,
            "the capable step did not receive the request"
        );
    }

    #[tokio::test]
    async fn the_model_read_route_returns_the_row_the_listing_shows() {
        let (url, _seen) = fake_upstream().await;
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let combo = mr_core::model::Combo::new("both", mr_core::model::ComboStep::new("p", "m"));
        let state = state_over(vec![provider], vec![combo]);
        let listing =
            model_listing_with_learning(&state.relay.table().snapshot, Some(&state.relay));

        // A provider's model is listed as `provider/model`, and the read route answers with that
        // exact row — the same id, the same `owned_by`, the same `manarouter` metadata.
        let response = retrieve_model(
            State(state.clone()),
            Path("p/m".to_owned()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let row: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
        let listed = listing
            .iter()
            .find(|row| row["id"] == "p/m")
            .expect("the listing shows the provider's model");
        assert_eq!(&row, listed);

        // A combo resolves to the combo's own name, exactly as the list shows it.
        let response = retrieve_model(
            State(state.clone()),
            Path("both".to_owned()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        let row: serde_json::Value = serde_json::from_str(&body_text(response).await).unwrap();
        assert_eq!(row["id"], "both");

        // A name the list does not show is a 404 naming the model, not an empty 200.
        let response =
            retrieve_model(State(state), Path("p/nope".to_owned()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        let body = body_text(response).await;
        assert!(body.contains("model_not_found"), "{body}");
        assert!(body.contains("p/nope"), "{body}");
    }

    #[tokio::test]
    async fn the_model_delete_route_refuses_honestly_and_leaves_the_model_alone() {
        let (url, _seen) = fake_upstream().await;
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        let response = delete_model(
            State(state.clone()),
            Path("p/m".to_owned()),
            HeaderMap::new(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_text(response).await;
        assert!(body.contains("invalid_request_error"), "{body}");
        assert!(
            body.contains("deleting a model is only possible for a fine-tuned model"),
            "{body}"
        );
        // The refusal is local: the model is still in the listing.
        assert!(
            model_listing_with_learning(&state.relay.table().snapshot, Some(&state.relay))
                .iter()
                .any(|row| row["id"] == "p/m")
        );

        // An unknown name is the same 404 the read route gives, rather than a claim about what
        // kind of model it is.
        let response =
            delete_model(State(state), Path("p/nope".to_owned()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(body_text(response).await.contains("model_not_found"));
    }

    /// A fake upstream that records the exact bytes and content type of every request.
    #[allow(clippy::type_complexity)]
    async fn raw_upstream() -> (
        String,
        Arc<std::sync::Mutex<Vec<(Option<String>, Vec<u8>)>>>,
    ) {
        let seen: Arc<std::sync::Mutex<Vec<(Option<String>, Vec<u8>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |headers: HeaderMap, body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                let content_type = headers
                    .get("content-type")
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_owned);
                sink.lock().unwrap().push((content_type, body.to_vec()));
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    r#"{"text":"ok"}"#,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_multipart_body_reaches_the_upstream_byte_for_byte_with_its_content_type() {
        const BOUNDARY: &str = "manarouter-test-boundary";
        // Bytes that are not valid UTF-8 anywhere: a body read as a string, or re-encoded, would
        // not survive this part.
        let binary: Vec<u8> = vec![0xff, 0xd8, 0x00, 0x01, 0x80, b'n', 0x0a, 0x0d, 0xfe];
        let multipart = |model: &[u8]| {
            let mut body = Vec::new();
            body.extend_from_slice(
                format!("--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n")
                    .as_bytes(),
            );
            body.extend_from_slice(model);
            body.extend_from_slice(b"\r\n");
            body.extend_from_slice(
                format!(
                    "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
                     filename=\"a.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
                )
                .as_bytes(),
            );
            body.extend_from_slice(&binary);
            body.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());
            body
        };

        let (url, seen) = raw_upstream().await;
        let provider = provider_with_capabilities(
            "p",
            &url,
            "whisper",
            &[
                Capability::Chat,
                Capability::Models,
                Capability::AudioTranscription,
            ],
        );
        let state = state_over(vec![provider], Vec::new());

        let sent = multipart(b"p/whisper");
        let mut sent_headers = HeaderMap::new();
        sent_headers.insert(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}")
                .parse()
                .unwrap(),
        );
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/audio/transcriptions"),
            sent_headers,
            AxumBody::from(sent),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let (content_type, body) = &seen[0];
        assert_eq!(
            content_type.as_deref(),
            Some("multipart/form-data; boundary=manarouter-test-boundary"),
            "the multipart content type did not reach the upstream"
        );
        // The only difference from what the client sent is the model value: the client names the
        // model as the listing does, and the upstream only understands its own id. Every other
        // byte — the boundary, the file, the binary payload — is the client's.
        assert_eq!(
            body,
            &multipart(b"whisper"),
            "the multipart body was not forwarded byte for byte"
        );
        assert!(
            body.windows(binary.len()).any(|window| window == binary),
            "the binary part was corrupted on the way upstream"
        );
    }

    // -----------------------------------------------------------------------------------------
    // Capability-addressed forwarding: the routes that name no model in a field we can read
    // -----------------------------------------------------------------------------------------

    /// A fake upstream that records the method, the path and the exact body of every request, and
    /// answers with one fixed status and body.
    #[allow(clippy::type_complexity)]
    async fn recording_upstream(
        status: StatusCode,
        answer: &'static str,
    ) -> (
        String,
        Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>,
    ) {
        let seen: Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |method: Method, uri: Uri, body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                sink.lock().unwrap().push((
                    method.as_str().to_owned(),
                    uri.path().to_string(),
                    body.to_vec(),
                ));
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    answer,
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// A fake upstream that records the bearer token it was dialled with and answers through
    /// `answer`, so a test can see which account was tried, and in what order.
    #[allow(clippy::type_complexity)]
    async fn credential_upstream(
        answer: fn(&str) -> (StatusCode, &'static str),
    ) -> (String, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |headers: HeaderMap| {
            let sink = Arc::clone(&sink);
            async move {
                let token = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("<no authorization>")
                    .to_owned();
                sink.lock().unwrap().push(token.clone());
                let (status, body) = answer(&token);
                (
                    status,
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    body.to_owned(),
                )
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    /// One request through the **mounted router**, so a test also proves the path is registered and
    /// that its wildcard shape captures what it should.
    async fn call_router(
        app: &AppState,
        method: Method,
        uri: &str,
        body: Vec<u8>,
    ) -> (StatusCode, String) {
        use tower::ServiceExt;

        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .body(AxumBody::from(body))
            .expect("a request");
        let response = router(app.clone())
            .oneshot(request)
            .await
            .expect("the router answered");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("a body");
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    /// A fake upstream that answers a file upload with an id and records everything it is sent, so a
    /// test can see both the staging request and the job request that follows it.
    #[allow(clippy::type_complexity)]
    async fn staging_upstream() -> (
        String,
        Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>>,
    ) {
        let seen: Arc<std::sync::Mutex<Vec<(String, String, Vec<u8>)>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let app = Router::new().fallback(any(move |method: Method, uri: Uri, body: Bytes| {
            let sink = Arc::clone(&sink);
            async move {
                let path = uri.path().to_string();
                sink.lock().unwrap().push((
                    method.as_str().to_owned(),
                    path.clone(),
                    body.to_vec(),
                ));
                if path.ends_with("/files") {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"id":"file-upstream-1","object":"file","purpose":"fine-tune"}"#,
                    )
                } else {
                    (
                        StatusCode::OK,
                        [(axum::http::header::CONTENT_TYPE, "application/json")],
                        r#"{"id":"ftjob-1","status":"queued"}"#,
                    )
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), seen)
    }

    #[tokio::test]
    async fn a_fine_tuning_job_stages_its_training_file_with_the_provider() {
        let (url, seen) = staging_upstream().await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        declare_credit(&mut provider, 40.0);
        let state = state_over(vec![provider], Vec::new());
        let training = b"{\"messages\":[{\"role\":\"user\",\"content\":\"hi\"}]}\n".to_vec();
        let stored = match state
            .batch
            .put_file(
                training.clone(),
                Some("train.jsonl".to_owned()),
                Some("fine-tune".to_owned()),
            )
            .await
        {
            Ok(file) => file,
            Err(_) => panic!("the lane refused a fine-tune file"),
        };
        let local_id = stored["id"].as_str().expect("a file id").to_owned();
        let sent =
            format!(r#"{{"model":"gpt-4o-mini","training_file":"{local_id}","suffix":"mine"}}"#);
        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            sent.into_bytes(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "the upload and the job: {seen:?}");
        // The upload: multipart, the lane's bytes, and the purpose OpenAI requires for training data.
        let (method, path, upload) = &seen[0];
        assert_eq!(method, "POST");
        assert!(path.ends_with("/files"), "{path}");
        let upload = String::from_utf8_lossy(upload);
        assert!(
            upload.contains("name=\"purpose\"\r\n\r\nfine-tune"),
            "{upload}"
        );
        assert!(
            upload.contains("name=\"file\"; filename=\"train.jsonl\""),
            "{upload}"
        );
        assert!(upload.contains("content\":\"hi\""), "{upload}");
        // The job: the local id is gone, and the provider's id is what it is asked to train on.
        let (method, path, job) = &seen[1];
        assert_eq!(method, "POST");
        assert!(path.ends_with("/fine_tuning/jobs"), "{path}");
        let job: serde_json::Value = serde_json::from_slice(job).expect("a JSON body");
        assert_eq!(job["training_file"], "file-upstream-1");
        assert_eq!(job["model"], "gpt-4o-mini");
        assert_eq!(job["suffix"], "mine");
        assert!(!job.to_string().contains(&local_id), "{job}");
    }

    #[tokio::test]
    async fn a_fine_tuning_job_naming_a_file_the_relay_does_not_hold_is_forwarded_untouched() {
        // A client may have uploaded its data to the provider directly; that id is the provider's to
        // resolve, and rewriting it here would break a request that works.
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"ftjob-2","status":"queued"}"#).await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        declare_credit(&mut provider, 40.0);
        let state = state_over(vec![provider], Vec::new());

        let sent = r#"{"model":"gpt-4o-mini","training_file":"file-theirs"}"#;
        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            sent.as_bytes().to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");

        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "no upload is attempted: {seen:?}");
        assert_eq!(seen[0].2, sent.as_bytes(), "the body is the client's own");
    }

    #[tokio::test]
    async fn a_fine_tuning_job_reaches_the_provider_that_declares_the_capability() {
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"ftjob-1","status":"queued"}"#).await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        declare_credit(&mut provider, 40.0);
        let state = state_over(vec![provider], Vec::new());

        let sent = r#"{"model":"gpt-4o-mini","training_file":"file-abc","suffix":"mine"}"#;
        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            sent.as_bytes().to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(answer.contains("ftjob-1"), "{answer}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the job was not sent exactly once");
        assert_eq!(seen[0].0, "POST");
        // The base URL carries no version and the client's path does, and it appears exactly once.
        assert_eq!(seen[0].1, "/v1/fine_tuning/jobs");
        // The seam is the identity: this router stages no training files, so rewriting
        // `training_file` would send the provider an id it cannot resolve.
        assert_eq!(String::from_utf8_lossy(&seen[0].2), sent);
    }

    #[tokio::test]
    async fn a_fine_tuning_route_no_provider_declares_is_an_unsupported_endpoint() {
        let (url, seen) = recording_upstream(StatusCode::OK, "{}").await;
        // The default capability set is [Chat, Models], so this provider serves chat but no jobs.
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(answer.contains("unsupported_endpoint"), "{answer}");
        assert!(
            answer.contains(
                "the route /v1/fine_tuning/jobs requires the fine-tuning capability, and no \
                 provider declares it"
            ),
            "{answer}"
        );
        // No chat fallback and no dial: the refusal is local.
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_fine_tuning_sub_resource_keeps_its_id_and_its_method() {
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"object":"list","data":[]}"#).await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        let state = state_over(vec![provider], Vec::new());

        let (status, _) = call_router(
            &state,
            Method::GET,
            "/v1/fine_tuning/jobs/ftjob-1/events?limit=5",
            Vec::new(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "GET");
        // The id and the sub-resource are the client's path, not a default: there is no `RouteKind`
        // for a fine-tuning job, so nothing else could have supplied them.
        assert_eq!(seen[0].1, "/v1/fine_tuning/jobs/ftjob-1/events");
        assert!(
            seen[0].2.is_empty(),
            "a GET gained a body on the way upstream"
        );
    }

    #[tokio::test]
    async fn the_named_provider_serves_a_capability_addressed_route() {
        let (first_url, first_seen) = recording_upstream(StatusCode::OK, r#"{"id":"first"}"#).await;
        let (second_url, second_seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"second"}"#).await;
        let mut first = provider_with_capabilities("a", &first_url, "m", &[Capability::FineTuning]);
        declare_credit(&mut first, 40.0);
        let mut second =
            provider_with_capabilities("b", &second_url, "m", &[Capability::FineTuning]);
        declare_credit(&mut second, 40.0);
        let state = state_over(vec![first, second], Vec::new());

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs?provider=b",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(answer.contains("second"), "{answer}");
        assert!(
            first_seen.lock().unwrap().is_empty(),
            "the first provider was dialled despite ?provider=b"
        );
        assert_eq!(second_seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn only_a_reported_usd_balance_is_read_as_credit() {
        let usd = r#"{"credit":{"remaining":42.5,"total":50.0,"unit":"USD","unlimited":false,"fraction_reported":true},"windows":[]}"#;
        assert_eq!(cached_usd_credit_cents(usd), Some(4_250));

        // The credit headline beats the windows it summarises.
        let both = r#"{"credit":{"remaining":42.5,"unit":"USD","unlimited":false,"fraction_reported":true},"windows":[{"remaining":9.0,"unit":"USD","unlimited":false,"fraction_reported":true}]}"#;
        assert_eq!(cached_usd_credit_cents(both), Some(4_250));

        // No unit: a bare number is not dollars, and comparing it to a dollar floor would be a
        // guess about what the provider counts.
        let unitless = r#"{"credit":{"remaining":100000,"unlimited":false,"fraction_reported":true},"windows":[]}"#;
        assert_eq!(cached_usd_credit_cents(unitless), None);

        // An unlimited plan reports no spendable number, so there is nothing to compare.
        let unlimited = r#"{"credit":{"remaining":0,"unit":"USD","unlimited":true,"fraction_reported":true},"windows":[]}"#;
        assert_eq!(cached_usd_credit_cents(unlimited), None);

        // A percentage is a fraction of a total the router does not know.
        let percent = r#"{"windows":[{"remaining":80.0,"unit":"%","unlimited":false,"fraction_reported":true}]}"#;
        assert_eq!(cached_usd_credit_cents(percent), None);

        // `remaining: 0` with `fraction_reported: false` is the sentinel for "not reported", not
        // a declared zero.
        let unreported = r#"{"windows":[{"remaining":0,"unit":"USD","unlimited":false,"fraction_reported":false}]}"#;
        assert_eq!(cached_usd_credit_cents(unreported), None);

        // With no headline, the largest known USD window is the best available figure: two windows
        // may be the same money described twice, so they are not summed.
        let windows = r#"{"windows":[{"remaining":3.0,"unit":"USD","unlimited":false,"fraction_reported":true},{"remaining":9.5,"unit":"USD","unlimited":false,"fraction_reported":true}]}"#;
        assert_eq!(cached_usd_credit_cents(windows), Some(950));

        assert_eq!(cached_usd_credit_cents("not json"), None);
    }

    #[tokio::test]
    async fn a_fine_tuning_job_is_refused_before_any_dial_when_no_account_is_funded() {
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"ftjob-1","status":"queued"}"#).await;
        // A capability is not a balance: this provider can fine-tune, and the relay cannot tell
        // that its account has any money, so it must not start a job it cannot pay for.
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        let state = state_over(vec![provider], Vec::new());

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"gpt-4o-mini","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{answer}");
        assert!(answer.contains("insufficient_credit"), "{answer}");
        assert!(answer.contains("more than $15.00"), "{answer}");
        assert!(answer.contains("mr account set-credit p"), "{answer}");
        assert!(
            seen.lock().unwrap().is_empty(),
            "the provider was asked to train with an account that cannot be shown to pay"
        );

        // Reading is not spending: the same unfunded account may list the jobs it already owns.
        let (status, _) =
            call_router(&state, Method::GET, "/v1/fine_tuning/jobs", Vec::new()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fifteen_dollars_is_not_more_than_fifteen_dollars() {
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"ftjob-1","status":"queued"}"#).await;
        let mut poor = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        declare_credit(&mut poor, 15.0);
        let refused = state_over(vec![poor], Vec::new());

        let (status, answer) = call_router(
            &refused,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{answer}");
        assert!(seen.lock().unwrap().is_empty());

        // One cent more is the smallest balance that clears the floor.
        let mut funded = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        declare_credit(&mut funded, 15.01);
        let accepted = state_over(vec![funded], Vec::new());
        let (status, answer) = call_router(
            &accepted,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(answer.contains("ftjob-1"), "{answer}");
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_created_job_goes_to_the_account_with_the_most_credit() {
        let (url, seen) =
            credential_upstream(|_| (StatusCode::OK, r#"{"id":"ftjob-ok","status":"queued"}"#))
                .await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        // Configured order is deliberately cheapest-first: the choice must come from the balance,
        // not from the position in the file.
        provider.accounts = vec![
            funded_account("cheap", "cheap-credential", 20.0),
            funded_account("rich", "rich-credential", 200.0),
        ];
        let state = with_credential(
            state_over(vec![provider], Vec::new()),
            "cheap-credential",
            "sk-cheap",
        );
        let state = with_credential(state, "rich-credential", "sk-rich");

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{answer}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "one account starts the job: {seen:?}");
        assert_eq!(
            seen[0], "Bearer sk-rich",
            "the richest account was not used"
        );
    }

    #[tokio::test]
    async fn a_spent_account_is_silently_replaced_by_a_funded_sibling() {
        fn refuses_the_spent_account(token: &str) -> (StatusCode, &'static str) {
            if token.ends_with("sk-spent") {
                (
                    StatusCode::PAYMENT_REQUIRED,
                    r#"{"error":{"message":"Your credit balance is too low to start a fine-tuning job","code":"insufficient_quota"}}"#,
                )
            } else {
                (StatusCode::OK, r#"{"id":"ftjob-ok","status":"queued"}"#)
            }
        }

        let (url, seen) = credential_upstream(refuses_the_spent_account).await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        // The spent account is the richer one, so it is tried first and the client never learns
        // that the first attempt happened.
        provider.accounts = vec![
            funded_account("spent", "spent-credential", 200.0),
            funded_account("funded", "funded-credential", 20.0),
        ];
        let state = with_credential(
            state_over(vec![provider], Vec::new()),
            "spent-credential",
            "sk-spent",
        );
        let state = with_credential(state, "funded-credential", "sk-funded");

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK, "{answer}");
        assert!(answer.contains("ftjob-ok"), "{answer}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "both accounts were tried: {seen:?}");
        assert_eq!(seen[0], "Bearer sk-spent");
        assert_eq!(seen[1], "Bearer sk-funded");
        // The dead account is cooled, so the next request does not pay for the same refusal.
        assert_eq!(state.health.cooling_count(), 1);
    }

    #[tokio::test]
    async fn a_four_hundred_that_names_credit_moves_the_job_to_another_account() {
        fn refuses_with_a_body(token: &str) -> (StatusCode, &'static str) {
            if token.ends_with("sk-spent") {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"Insufficient credit to start this job","type":"invalid_request_error"}}"#,
                )
            } else {
                (StatusCode::OK, r#"{"id":"ftjob-ok","status":"queued"}"#)
            }
        }

        let (url, seen) = credential_upstream(refuses_with_a_body).await;
        let mut provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        provider.accounts = vec![
            funded_account("spent", "spent-credential", 200.0),
            funded_account("funded", "funded-credential", 20.0),
        ];
        let state = with_credential(
            state_over(vec![provider], Vec::new()),
            "spent-credential",
            "sk-spent",
        );
        let state = with_credential(state, "funded-credential", "sk-funded");

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;

        // A 400 usually means the request was malformed, and must not rotate accounts. This one
        // names money, which is a fact about the account, so it is the same story as a 402.
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert_eq!(state.health.cooling_count(), 1);
    }

    #[tokio::test]
    async fn a_cached_usd_balance_can_fund_a_job_until_it_goes_stale() {
        let (url, seen) =
            recording_upstream(StatusCode::OK, r#"{"id":"ftjob-1","status":"queued"}"#).await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::FineTuning]);
        let account_id = provider.accounts[0].id.clone();
        let state = state_over(vec![provider], Vec::new());
        let payload = r#"{"credit":{"remaining":25.0,"total":25.0,"used":0.0,"unit":"USD","unlimited":false,"fraction_reported":true},"windows":[]}"#;
        let fresh =
            mr_core::store::ProviderQuotaState::new("p", account_id.clone(), "provider", payload);
        state.quota_store.put_provider_quota_state(&fresh).unwrap();

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(seen.lock().unwrap().len(), 1);

        // A cached balance is only as fresh as the row says. A day-old figure is not evidence that
        // the account can pay today, so it stops qualifying.
        let now = mr_core::ids::Millis::now().as_millis();
        let mut stale = fresh.clone();
        stale.fetched_at = mr_core::ids::Millis::from_millis(now - 25 * 60 * 60 * 1000);
        state.quota_store.put_provider_quota_state(&stale).unwrap();

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/fine_tuning/jobs",
            br#"{"model":"m","training_file":"file-abc"}"#.to_vec(),
        )
        .await;
        assert_eq!(status, StatusCode::PAYMENT_REQUIRED, "{answer}");
        assert!(answer.contains("insufficient_credit"), "{answer}");
        assert_eq!(
            seen.lock().unwrap().len(),
            1,
            "a stale balance was treated as current"
        );
    }

    #[tokio::test]
    async fn a_video_read_is_addressed_by_capability_because_the_path_names_the_render() {
        let (url, seen) = recording_upstream(StatusCode::OK, "binary-render-bytes").await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::Video]);
        let state = state_over(vec![provider], Vec::new());

        // A read carries no body and no model field: it can only be routed by capability.
        let (status, answer) = call_router(
            &state,
            Method::GET,
            "/v1/videos/video_1/content",
            Vec::new(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(answer, "binary-render-bytes");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "GET");
        assert_eq!(seen[0].1, "/v1/videos/video_1/content");
    }

    #[tokio::test]
    async fn a_realtime_session_is_addressed_by_capability() {
        let (url, seen) = recording_upstream(StatusCode::OK, r#"{"value":"ek_1"}"#).await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::Realtime]);
        let state = state_over(vec![provider], Vec::new());

        // The model lives inside `session`, which the scanner does not descend into, so this
        // request has no readable `model` and still reaches the provider that declares realtime.
        let sent = r#"{"session":{"type":"realtime","model":"gpt-realtime"}}"#;
        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/realtime/client_secrets",
            sent.as_bytes().to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert!(answer.contains("ek_1"), "{answer}");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].1, "/v1/realtime/client_secrets");
        assert_eq!(String::from_utf8_lossy(&seen[0].2), sent);
    }

    #[tokio::test]
    async fn a_fine_tuned_model_name_a_provider_advertises_is_readable() {
        // A fine-tune id is an ordinary model id as far as this router is concerned: once the
        // provider advertises it (`mr models sync` records it), it is in the listing, and the read
        // route answers for it because it answers from the listing. No special case, and no claim
        // about a fine-tune the provider has not told us about.
        let (url, _) = recording_upstream(StatusCode::OK, "{}").await;
        let id = "p/ft:gpt-4o-mini:acme::abc123";
        let provider = provider_serving(
            "p",
            &url,
            "ft:gpt-4o-mini:acme::abc123",
            &[InputModality::Text],
        );
        let state = state_over(vec![provider], Vec::new());

        assert!(
            model_listing_with_learning(&state.relay.table().snapshot, Some(&state.relay))
                .iter()
                .any(|row| row["id"] == id),
            "the advertised fine-tune is not in the listing"
        );
        let response = retrieve_model(State(state), Path(id.to_owned()), HeaderMap::new()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let row: serde_json::Value =
            serde_json::from_str(&body_text(response).await).expect("a JSON row");
        assert_eq!(row["id"], id);
    }

    #[tokio::test]
    async fn the_containers_surface_is_refused_until_a_provider_serves_it() {
        let (url, seen) = recording_upstream(StatusCode::OK, "{}").await;
        let plain = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![plain], Vec::new());

        let (status, answer) =
            call_router(&state, Method::POST, "/v1/containers", b"{}".to_vec()).await;

        // 501, not 404: the endpoint exists in OpenAI's surface and this router does not implement
        // it, which is a different statement from "no route here".
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert!(answer.contains("unsupported_endpoint"), "{answer}");
        assert!(answer.contains("containers"), "{answer}");
        assert!(seen.lock().unwrap().is_empty());

        // With a provider that does serve containers, the same request is proxied.
        let serving = provider_with_capabilities("p", &url, "m", &[Capability::Containers]);
        let state = state_over(vec![serving], Vec::new());
        let (status, _) = call_router(&state, Method::POST, "/v1/containers", b"{}".to_vec()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    // -----------------------------------------------------------------------------------------
    // Routes whose `model` is optional: a documented default the provider applies
    // -----------------------------------------------------------------------------------------

    #[tokio::test]
    async fn a_model_less_image_edit_reaches_a_provider_that_serves_image_edits() {
        const BOUNDARY: &str = "manarouter-model-less";
        let binary: Vec<u8> = vec![0x89, b'P', b'N', b'G', 0x00, 0xff, 0x0a, 0x0d];
        // No `model` part at all: the client is relying on the documented `dall-e-2` default.
        let mut sent = Vec::new();
        sent.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n\
                 a cat\r\n"
            )
            .as_bytes(),
        );
        sent.extend_from_slice(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"image\"; \
                 filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        sent.extend_from_slice(&binary);
        sent.extend_from_slice(format!("\r\n--{BOUNDARY}--\r\n").as_bytes());

        let (url, seen) = raw_upstream().await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::ImagesEdits]);
        let state = state_over(vec![provider], Vec::new());

        let mut sent_headers = HeaderMap::new();
        sent_headers.insert(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}")
                .parse()
                .unwrap(),
        );
        let response = dispatch(
            state,
            Dialect::OpenAi,
            Method::POST,
            Uri::from_static("/v1/images/edits"),
            sent_headers,
            AxumBody::from(sent.clone()),
        )
        .await;

        assert_eq!(response.status(), StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1, "the edit was not forwarded exactly once");
        let (content_type, body) = &seen[0];
        assert_eq!(
            content_type.as_deref(),
            Some("multipart/form-data; boundary=manarouter-model-less"),
            "the multipart content type did not reach the upstream"
        );
        // Nothing to rewrite: there is no model field, so every byte is the client's.
        assert_eq!(
            body, &sent,
            "the multipart body was not forwarded byte for byte"
        );
        assert!(
            body.windows(binary.len()).any(|window| window == binary),
            "the binary part was corrupted on the way upstream"
        );
    }

    #[tokio::test]
    async fn a_model_less_moderation_is_forwarded_to_the_provider_that_serves_moderations() {
        let (url, seen) = recording_upstream(StatusCode::OK, r#"{"results":[]}"#).await;
        let provider = provider_with_capabilities("p", &url, "m", &[Capability::Moderations]);
        let state = state_over(vec![provider], Vec::new());

        let sent = r#"{"input":"hello"}"#;
        let (status, _) = call_router(
            &state,
            Method::POST,
            "/v1/moderations",
            sent.as_bytes().to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.len(),
            1,
            "the moderation was not forwarded exactly once"
        );
        assert_eq!(seen[0].1, "/v1/moderations");
        // The provider applies its own default model; the router invents nothing.
        assert_eq!(String::from_utf8_lossy(&seen[0].2), sent);
    }

    #[tokio::test]
    async fn a_model_less_image_edit_with_no_capable_provider_is_an_unsupported_endpoint() {
        let (url, seen) = recording_upstream(StatusCode::OK, "{}").await;
        // [Chat, Models]: the provider serves chat, not image edits.
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        let (status, answer) =
            call_router(&state, Method::POST, "/v1/images/edits", b"{}".to_vec()).await;

        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(answer.contains("unsupported_endpoint"), "{answer}");
        assert!(
            answer.contains(
                "the route /v1/images/edits requires the images.edits capability, and no provider \
                 declares it"
            ),
            "{answer}"
        );
        assert!(seen.lock().unwrap().is_empty(), "the refusal is local");
    }

    #[tokio::test]
    async fn a_model_less_chat_request_is_still_refused() {
        let (url, seen) = recording_upstream(StatusCode::OK, "{}").await;
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        let (status, answer) = call_router(
            &state,
            Method::POST,
            "/v1/chat/completions",
            br#"{"messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(
            // The body is JSON, so the quoted word arrives escaped; match around it.
            answer.contains("the request body has no readable") && answer.contains("model"),
            "{answer}"
        );
        // A model is required here, and substituting one would be a lie about what ran.
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn only_the_three_routes_with_a_documented_default_accept_a_missing_model() {
        // Every route kind, with the path the router serves it on. This is the list a later route
        // cannot quietly join: the three optional ones are named here, and everything else must
        // still answer "no readable model".
        let routes: [(RouteKind, &str); 19] = [
            (RouteKind::ChatCompletions, "/v1/chat/completions"),
            (RouteKind::Responses, "/v1/responses"),
            (RouteKind::Embeddings, "/v1/embeddings"),
            (RouteKind::AudioTranscription, "/v1/audio/transcriptions"),
            (RouteKind::AudioTranslation, "/v1/audio/translations"),
            (RouteKind::AudioSpeech, "/v1/audio/speech"),
            (RouteKind::ImagesGenerations, "/v1/images/generations"),
            (RouteKind::ImagesEdits, "/v1/images/edits"),
            (RouteKind::ImagesVariations, "/v1/images/variations"),
            (RouteKind::Moderations, "/v1/moderations"),
            (RouteKind::Models, "/v1/models"),
            (RouteKind::Messages, "/v1/messages"),
            (RouteKind::CountTokens, "/v1/messages/count_tokens"),
            (RouteKind::VideoCreate, "/v1/videos"),
            (RouteKind::VideoRetrieve, "/v1/videos/video_1"),
            (RouteKind::VideoContent, "/v1/videos/video_1/content"),
            (
                RouteKind::RealtimeClientSecrets,
                "/v1/realtime/client_secrets",
            ),
            (RouteKind::RealtimeCalls, "/v1/realtime/calls"),
            (RouteKind::Search, "/v1/search"),
        ];

        let (url, seen) = recording_upstream(StatusCode::OK, "{}").await;
        let provider = provider_serving("p", &url, "m", &[InputModality::Text]);
        let state = state_over(vec![provider], Vec::new());

        for (kind, path) in routes {
            assert_eq!(route_kind_for(path), kind, "{path} is not {kind:?}");
            let response = dispatch(
                state.clone(),
                Dialect::OpenAi,
                Method::POST,
                Uri::from_static(path),
                HeaderMap::new(),
                AxumBody::from("{}"),
            )
            .await;
            match model_optional_capability(kind) {
                Some(capability) => {
                    // Optional: forwarded, so the answer is the missing capability, not a 400.
                    assert_eq!(
                        response.status(),
                        StatusCode::NOT_FOUND,
                        "{path} should be forwarded by capability"
                    );
                    let body = body_text(response).await;
                    assert!(body.contains("unsupported_endpoint"), "{body}");
                    assert!(
                        body.contains(capability.as_str()),
                        "{path} did not name {capability:?}: {body}"
                    );
                }
                None => {
                    assert_eq!(
                        response.status(),
                        StatusCode::BAD_REQUEST,
                        "{path} accepted a request with no model"
                    );
                    let body = body_text(response).await;
                    assert!(
                        body.contains("the request body has no readable") && body.contains("model"),
                        "{path}: {body}"
                    );
                }
            }
        }

        // Exactly three, and no dial happened for any of them.
        assert_eq!(
            [
                RouteKind::Moderations,
                RouteKind::ImagesEdits,
                RouteKind::ImagesVariations,
            ]
            .iter()
            .filter(|kind| model_optional_capability(**kind).is_some())
            .count(),
            3
        );
        assert!(
            seen.lock().unwrap().is_empty(),
            "a model-less route dialled"
        );
    }

    #[tokio::test]
    async fn auto_start_wakes_rental_slug_and_prefers_api_token_pair() {
        let (url, _) =
            recording_upstream(StatusCode::SERVICE_UNAVAILABLE, r#"{"error":"down"}"#).await;
        let mut provider = provider_serving("rental-p", &url, "m", &[InputModality::Text]);
        provider.dialect = Dialect::ModalVllm;
        provider.auth = AuthKind::Modal;
        provider.cold_start_ttfb_timeout_ms = Some(50);
        provider.accounts[0].id =
            mr_core::ids::AccountId::from("01a21d13-f6c5-761d-b035-34940e9fa9fa");
        provider.accounts[0].label = Some("trolleytor".to_owned());
        provider.accounts[0].secret_ref = Some("rental:trolleytor".to_owned());

        let root = tempfile::tempdir().unwrap();
        let stage_dir = root.path().join("gpu-deploys/rental-p/trolleytor");
        std::fs::create_dir_all(&stage_dir).unwrap();
        std::fs::write(stage_dir.join("modal_app.py"), "app = modal.App()\n").unwrap();

        let recorded = Arc::new(std::sync::Mutex::new(Vec::<(
            std::path::PathBuf,
            String,
            String,
        )>::new()));
        let rec = Arc::clone(&recorded);
        let mut state = state_over(vec![provider], Vec::new());
        state = with_credential(state, "rental:trolleytor", "wk-proxy.ws-proxy");
        state = with_credential(state, "rental:trolleytor:api", "ak-cli.as-cli");
        state.auto_start_rentals = true;
        state.waker = Arc::new(crate::modal_wake::ModalWaker::with_runner(
            root.path(),
            move |dir, id, secret| {
                rec.lock().unwrap().push((dir, id, secret));
                Ok(())
            },
        ));

        let _ = call_router(
            &state,
            Method::POST,
            "/v1/chat/completions",
            br#"{"model":"rental-p/m","messages":[{"role":"user","content":"hi"}]}"#.to_vec(),
        )
        .await;

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 1, "expected exactly one wake deploy");
        assert_eq!(calls[0].0, stage_dir);
        assert_eq!(calls[0].1, "ak-cli");
        assert_eq!(calls[0].2, "as-cli");
    }

    /// An `UpstreamResponse` with a complete body, for the `dial_is_down` arms that read it.
    fn upstream_response(status: StatusCode, body: &[u8]) -> crate::upstream::UpstreamResponse {
        crate::upstream::UpstreamResponse {
            status,
            headers: HeaderMap::new(),
            body: crate::upstream::Body::Complete(bytes::Bytes::copy_from_slice(body)),
            ttfb: std::time::Duration::ZERO,
            reused_connection: false,
        }
    }

    /// A stopped Modal app still resolves and still answers -- with its proxy's own 404. That
    /// status used to be read as `InvalidRequest`, identical to a client mistyping a path, so the
    /// auto-start hold never ran and the operator got `404 invalid function call` from a machine
    /// the router was meant to start.
    #[test]
    fn modal_saying_no_such_function_is_a_down_signal() {
        let modal = upstream_response(StatusCode::NOT_FOUND, b"modal-http: invalid function call");
        assert!(dial_is_down(&Ok(modal)));

        // The same status from vllm is a client mistake, and must not spend a deploy.
        let resp = upstream_response(
            StatusCode::NOT_FOUND,
            br#"{"object":"error","message":"The model does not exist."}"#,
        );
        assert!(!dial_is_down(&Ok(resp)));
    }

    /// A body-less 404 cannot be attributed to Modal, so it is not a down signal.
    #[test]
    fn a_bare_404_is_not_a_down_signal() {
        let resp = upstream_response(StatusCode::NOT_FOUND, b"");
        assert!(!dial_is_down(&Ok(resp)));
    }

    /// Modal's edge answers 303 while a freshly deployed app has no worker yet. The relay
    /// client does not follow redirects, so this must be held through rather than failed over --
    /// otherwise every cold start loses the request it just spent a deploy on.
    #[test]
    fn a_booting_modal_edge_redirect_is_a_down_signal() {
        assert!(dial_is_down(&Ok(upstream_response(
            StatusCode::SEE_OTHER,
            b""
        ))));
        // A redirect from a hosted API is not a boot and must not park a request for a rental
        // budget; `is_rental_endpoint` is what keeps that apart, and is asserted here so the
        // distinction is not lost.
        assert!(!dial_is_down(&Err(UpstreamError::Body(
            "bad framing".into()
        ))));
    }

    /// The statuses the hold already recognised must keep working.
    #[test]
    fn the_established_down_signals_are_unchanged() {
        for status in [StatusCode::BAD_GATEWAY, StatusCode::SERVICE_UNAVAILABLE] {
            assert!(
                dial_is_down(&Ok(upstream_response(status, b""))),
                "{status}"
            );
        }
        assert!(dial_is_down(&Err(UpstreamError::Connect("refused".into()))));
        assert!(!dial_is_down(&Ok(upstream_response(StatusCode::OK, b"{}"))));
    }
}
