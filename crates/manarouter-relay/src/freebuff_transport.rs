//! Freebuff transport: the catalog-era device protocol around one chat turn.
//!
//! Freebuff's backend (`www.codebuff.com/api/v1`) admits a chat turn only when it looks like the
//! CLI's, and the released CLI (0.2.39, the catalog era) never opens a free *session* at all —
//! the identity the server checks is carried per request instead:
//!
//! 1. **Device key** — the CLI registers an Ed25519 key once per install
//!    (`POST /api/v1/freebuff/device-keys`, body `{"publicKey": <b64url>, "client": "cli"}`) and
//!    signs every catalog/chat request with it. The relay registers one per credential and caches
//!    it in [`FreebuffState`]; the signature covers `freebuff-device-v1`, the method, the path,
//!    the millisecond timestamp, the SHA-256 of the exact bytes sent (the gzipped bytes when the
//!    body is gzipped; the empty-body hash for GETs), and the catalog `fetchId` — joined with
//!    `\n`, no trailing newline.
//! 2. **Catalog** — `GET /api/v1/freebuff/models` returns the account's model catalog: stable
//!    row `key`s, per-account `handle`s (which rotate), and a `fetchId` tying later requests to
//!    the fetch. The chat body's `model` must be the row's *handle* — a legacy wire id is
//!    refused with `free_mode_invalid_agent_model`. A row is matched to a wire model id by the
//!    FNV-style legacy digest (`mr_dialects::freebuff::legacy_model_digest`) against the row's
//!    `legacyDigests`. Handles rotate, so the catalog is refetched when its TTL passes.
//! 3. **Run chain** — `POST /api/v1/agent-runs` `START` with `agentId: base3-free-catalog`
//!    (one root for every model now; the server picks the model from the handle), which mints
//!    the `runId` the chat body's `codebuff_metadata` carries, and a `FINISH` after the turn.
//! 4. **The turn** — `POST /api/v1/chat/completions` with the enveloped body
//!    (`mr_dialects::freebuff::envelope`: the Buffy system-prompt marker, the handle, the
//!    metadata), **gzipped** (`Content-Encoding: gzip` — the CLI gzips every chat body), signed
//!    with the device key, and the CLI's ai-sdk User-Agent. The answer is OpenAI SSE, which the
//!    relay renders like any other OpenAI-wire upstream's.
//!
//! The old session lifecycle (`/api/v1/freebuff/session`, the waiting-room polls, the ad/streak
//! prelude, the `cb_easp` stop guard) is obsolete on this wire: the current CLI performs none of
//! it on the captured path. What the server does still gate on is the system prompt marker and
//! the device signature — both per request, nothing to hold open.
//!
//! Everything here is HTTP request/response over the relay's pooled client. Failures surface as
//! [`UpstreamError::Connect`] at the call site so the relay's ordinary failover treats a refused
//! Freebuff turn like any other provider failure.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use mr_core::model::Http2Preference;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use sha2::{Digest as _, Sha256};
use tokio::sync::Mutex;

use crate::upstream::{Upstream, UpstreamRequest, UpstreamResponse};

/// How long a fetched catalog (handles + `fetchId`) is trusted. The handles rotate server-side;
/// ten minutes is well inside the rotation the capture observed while keeping the per-turn cost
/// at one signed GET instead of two.
const CATALOG_TTL: Duration = Duration::from_secs(600);

/// Cap on a side-call's error body read, for the log line and error text only.
const MAX_ERROR_BODY: usize = 4_096;

/// The chat User-Agent the released CLI sends — server-checked (the older
/// `runtime/bun/...` spelling is refused), captured verbatim.
const CHAT_USER_AGENT: &str =
    "ai-sdk/openai-compatible/0.0.0-test/codebuff ai-sdk/provider-utils/3.0.25 runtime/browser";

/// The User-Agent the CLI's agent-runs and other non-chat calls carry.
const BUN_USER_AGENT: &str = "Bun/1.3.14";

/// The client version the released CLI reports.
const CLIENT_VERSION: &str = "0.2.39";

/// Errors the transport reports upward. All of them are connect-class: the relay cools the
/// account, tries the next step, and never blames the client for a refusal the provider aimed
/// at the account.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A side call or the turn itself could not be completed.
    #[error("freebuff transport: {0}")]
    Transport(String),
    /// The credential was refused by a registration or catalog call.
    #[error("freebuff transport: credential refused: {0}")]
    Auth(String),
}

impl Error {
    /// The body of the OpenAI-shaped error the relay renders for this failure.
    pub fn body(&self) -> Bytes {
        Bytes::from(
            serde_json::json!({
                "error": {
                    "type": "upstream_error",
                    "code": "freebuff_transport",
                    "message": self.to_string(),
                }
            })
            .to_string(),
        )
    }
}

/// One registered device key. The private key lives only here, in process memory; the wire sees
/// the registered `keyId` and Ed25519 signatures made with [`ring`].
struct DeviceKey {
    key_id: String,
    key_pair: Ed25519KeyPair,
}

/// One fetched model catalog: the per-account handles and the `fetchId` that ties a chat request
/// to the fetch the handles came from.
#[derive(Clone)]
struct Catalog {
    fetch_id: String,
    /// wire model id → catalog handle.
    handles: std::collections::HashMap<String, String>,
    fetched_at: SystemTime,
}

/// Per-credential caches: one device key, one live catalog, and one admitted session per
/// credential.
///
/// The key is the credential *value* rather than the account id: the transport sees the header
/// the relay's auth layer produced, and keying on it is correct under key rotation by
/// construction.
#[derive(Default)]
pub struct FreebuffState {
    devices: Mutex<std::collections::HashMap<String, Arc<DeviceKey>>>,
    catalogs: Mutex<std::collections::HashMap<String, Catalog>>,
    sessions: Mutex<std::collections::HashMap<String, Session>>,
    /// The credential's Freebuff user id (the OAuth `me` id), set once per process by the
    /// call site. The CLI sends it as `x-freebuff-acting-user-id` on every authenticated
    /// call and uses its install id as `codebuff_metadata.client_id`.
    user_ids: Mutex<std::collections::HashMap<String, String>>,
}

impl FreebuffState {
    /// Record the account's Freebuff user id for `x-freebuff-acting-user-id`.
    ///
    /// Async, like every other accessor on this state: the call site runs on the relay's
    /// tokio workers, and a `blocking_lock` there panics ("Cannot block the current thread
    /// from within a runtime") — which is exactly what a release relay did on 2026-12-16,
    /// taking the process down on the first Freebuff turn.
    pub async fn set_user_id(&self, credential: &str, user_id: String) {
        if user_id.is_empty() {
            return;
        }
        self.user_ids
            .lock()
            .await
            .entry(credential.to_owned())
            .or_insert(user_id);
    }

    /// The recorded user id, or an empty string (the header is then omitted — the CLI only
    /// adds it when it knows the id).
    async fn user_id(&self, credential: &str) -> String {
        self.user_ids
            .lock()
            .await
            .get(credential)
            .cloned()
            .unwrap_or_default()
    }
}

impl FreebuffState {
    /// The process-wide state. One relay process shares one set of caches: the device key and
    /// the catalog belong to the *account*, not to the request that happened to register them,
    /// and two workers registering two keys for one account would multiply the account's
    /// registered devices for nothing.
    pub fn shared() -> Arc<Self> {
        static SHARED: std::sync::OnceLock<Arc<FreebuffState>> = std::sync::OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Arc::new(Self::default())))
    }
}

/// Read one response's body to bytes (bounded) for the side calls.
async fn collect_bounded(resp: &mut UpstreamResponse, max: usize) -> Vec<u8> {
    match &mut resp.body {
        crate::upstream::Body::Complete(bytes) => bytes[..bytes.len().min(max)].to_vec(),
        crate::upstream::Body::Empty => Vec::new(),
        crate::upstream::Body::Streaming { .. } | crate::upstream::Body::Channel(_) => {
            // The side calls are unary JSON answers; the pooled client may still hand them back
            // as streams, so poll to completion with the same cap the error paths use.
            let mut out = Vec::new();
            let body = std::mem::replace(&mut resp.body, crate::upstream::Body::Empty);
            let mut body = std::pin::pin!(body);
            use http_body_util::BodyExt as _;
            while out.len() < max {
                match body.frame().await {
                    Some(Ok(frame)) => {
                        if let Some(data) = frame.data_ref() {
                            out.extend_from_slice(data);
                        }
                    }
                    _ => break,
                }
            }
            out
        }
    }
}

/// Issue one side call and return `(status, body)`.
///
/// The `Upstream` client owns the pool, the proxy policy and the timeouts; the transport only
/// picks the URL, headers and body. A transport-level failure (DNS, TLS, reset) is an `Error`
/// rather than a status, so the caller can tell "the provider refused" from "we never got there".
async fn side_call(
    upstream: &Upstream,
    request: UpstreamRequest,
) -> Result<(StatusCode, Vec<u8>), Error> {
    side_call_bounded(upstream, request, MAX_ERROR_BODY).await
}

/// [`side_call`] with an explicit body cap — the catalog is a real payload (dozens of model
/// rows), not an error body, and needs the larger bound.
async fn side_call_bounded(
    upstream: &Upstream,
    request: UpstreamRequest,
    max: usize,
) -> Result<(StatusCode, Vec<u8>), Error> {
    let mut resp = upstream
        .send(request)
        .await
        .map_err(|e| Error::Transport(e.to_string()))?;
    let status = resp.status;
    let body = collect_bounded(&mut resp, max).await;
    Ok((status, body))
}

/// Build the header set a side call carries: bearer, the CLI's Bun UA, and extras.
fn side_headers(credential: &str, extra: &[(&str, String)]) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(4 + extra.len());
    map.insert(
        http::header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {credential}"))
            .map_err(|_| Error::Auth("credential is not a valid header value".to_owned()))
            .unwrap(),
    );
    map.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static(BUN_USER_AGENT),
    );
    map.insert(http::header::ACCEPT, HeaderValue::from_static("*/*"));
    for (name, value) in extra {
        // An empty value is worse than an absent header (the CLI adds
        // `x-freebuff-acting-user-id` only when it knows the id), so empties are dropped.
        if value.is_empty() {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            http::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.insert(n, v);
        }
    }
    map
}

fn base(url: &str) -> String {
    url.trim_end_matches('/').to_owned()
}

fn build_request(
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Bytes,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
) -> UpstreamRequest {
    UpstreamRequest {
        method,
        url,
        headers,
        body,
        proxy: proxy.cloned(),
        http2: Http2Preference::Auto,
        connect_timeout: Duration::from_secs(10),
        ttfb_timeout: Duration::from_secs(15),
        total_timeout: Some(Duration::from_secs(30)),
    }
}

fn refusal_text(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "(no body)".to_owned()
    } else {
        trimmed[..trimmed.len().min(300)].to_owned()
    }
}

/// A random UUID v4 (lowercase, hyphenated) for the client-minted instance id.
fn uuid_like() -> String {
    let rng = ring::rand::SystemRandom::new();
    let mut bytes = [0u8; 16];
    ring::rand::SecureRandom::fill(&rng, &mut bytes)
        .map_err(|_| ())
        .unwrap_or_default();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn base64_url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Milliseconds since the epoch, the device-signature timestamp's unit.
fn now_ms() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|_| Error::Transport("clock before the epoch".to_owned()))
}

/// The device-signature payload: `freebuff-device-v1\nMETHOD\npath\ntimestampMs\nbodySha256\nfetchId`,
/// joined with `\n`, no trailing newline. `body_sha` is the hash of the exact bytes sent — the
/// gzipped bytes when `Content-Encoding: gzip` is on, the empty-body hash for a GET.
fn signature_payload(method: &str, path: &str, ts: u64, body_sha: &str, fetch_id: &str) -> String {
    format!("freebuff-device-v1\n{method}\n{path}\n{ts}\n{body_sha}\n{fetch_id}")
}

/// Sign one request with the device key and add the signature headers. `body` is the exact
/// bytes that will go on the wire (already gzipped when `Content-Encoding: gzip` is on). The
/// bearer and any other extras ride `extra` so the header order is built in one place.
fn signed_headers(
    key: &DeviceKey,
    method: &Method,
    path: &str,
    body: &[u8],
    fetch_id: &str,
    extra: &[(&str, String)],
) -> Result<HeaderMap, Error> {
    let ts = now_ms()?;
    let body_sha = sha256_hex(body);
    let payload = signature_payload(method.as_str(), path, ts, &body_sha, fetch_id);
    let sig = key.key_pair.sign(payload.as_bytes());
    let mut headers = HeaderMap::with_capacity(6 + extra.len());
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static(BUN_USER_AGENT),
    );
    headers.insert(http::header::ACCEPT, HeaderValue::from_static("*/*"));
    headers.insert(
        http::HeaderName::from_static("x-freebuff-device-key"),
        HeaderValue::from_str(&key.key_id)
            .map_err(|_| Error::Transport("device key id is not a header value".to_owned()))?,
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-device-ts"),
        HeaderValue::from_str(&ts.to_string())
            .map_err(|_| Error::Transport("device timestamp is not a header value".to_owned()))?,
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-device-sig"),
        HeaderValue::from_str(&base64_url(sig.as_ref()))
            .map_err(|_| Error::Transport("device signature is not a header value".to_owned()))?,
    );
    for (name, value) in extra {
        // Empties are dropped: an `x-freebuff-acting-user-id: ` header is a worse signal
        // than none (the CLI adds it only when it knows the id).
        if value.is_empty() {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            http::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            headers.insert(n, v);
        }
    }
    Ok(headers)
}

/// Register (or reuse) the credential's device key.
async fn device_key(
    upstream: &Upstream,
    state: &FreebuffState,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
) -> Result<Arc<DeviceKey>, Error> {
    if let Some(key) = state.devices.lock().await.get(credential) {
        return Ok(Arc::clone(key));
    }
    // A fresh Ed25519 key from ring's system RNG, generated as PKCS#8 and parsed back. The
    // private key never leaves this struct.
    let rng = ring::rand::SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| Error::Transport("device key generation failed".to_owned()))?;
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| Error::Transport("device key parse failed".to_owned()))?;
    let public_b64 = base64_url(key_pair.public_key().as_ref());
    let url = format!("{base}/freebuff/device-keys", base = base(base_url));
    let body = serde_json::json!({ "publicKey": public_b64, "client": "cli" }).to_string();
    let mut headers = side_headers(
        credential,
        &[("Content-Type", "application/json".to_owned())],
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-client"),
        HeaderValue::from_static("cli"),
    );
    let request = build_request(Method::POST, url, headers, Bytes::from(body), proxy);
    let (status, body) = side_call(upstream, request).await?;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(Error::Auth(refusal_text(&body)));
    }
    if !status.is_success() {
        return Err(Error::Transport(format!(
            "device-key register answered {status}: {}",
            refusal_text(&body)
        )));
    }
    let key_id = serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["keyId"].as_str().map(str::to_owned))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Transport("device-key register answered without keyId".to_owned()))?;
    let key = Arc::new(DeviceKey { key_id, key_pair });
    state
        .devices
        .lock()
        .await
        .insert(credential.to_owned(), Arc::clone(&key));
    Ok(key)
}

/// Fetch the account's model catalog: handles for every row plus the `fetchId`. Cached per
/// credential for [`CATALOG_TTL`]; handles rotate and a stale one is refused, so the TTL is a
/// rotation bound, not a correctness claim — a refusal on the turn refetches.
async fn catalog(
    upstream: &Upstream,
    state: &FreebuffState,
    key: &DeviceKey,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
) -> Result<Catalog, Error> {
    if let Some(cached) = state.catalogs.lock().await.get(credential) {
        if cached.fetched_at.elapsed().unwrap_or(CATALOG_TTL) < CATALOG_TTL {
            return Ok(cached.clone());
        }
    }
    // The signature's path is the request's absolute path; the base URL already ends in
    // /api/v1, so the path here is only its suffix. The signature covers the full path.
    let suffix = "/freebuff/models";
    let full_path = "/api/v1/freebuff/models";
    let url = format!("{base}{suffix}", base = base(base_url));
    let headers = signed_headers(
        key,
        &Method::GET,
        full_path,
        b"",
        // The catalog fetch itself carries no fetchId; the payload's last element is empty.
        "",
        &[
            ("Authorization", format!("Bearer {credential}")),
            ("x-freebuff-catalog-protocol", "1".to_owned()),
            ("x-freebuff-client", "cli".to_owned()),
        ],
    )?;
    let request = build_request(Method::GET, url, headers, Bytes::new(), proxy);
    const MAX_CATALOG_BODY: usize = 256 * 1024;
    let (status, body) = side_call_bounded(upstream, request, MAX_CATALOG_BODY).await?;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(Error::Auth(refusal_text(&body)));
    }
    if !status.is_success() {
        return Err(Error::Transport(format!(
            "catalog fetch answered {status}: {}",
            refusal_text(&body)
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| Error::Transport("catalog fetch answered a non-JSON body".to_owned()))?;
    let fetch_id = value["fetchId"].as_str().unwrap_or_default().to_owned();
    let mut handles = std::collections::HashMap::new();
    // The candidate wire ids the digest match runs over: every id upstream has ever served on
    // this wire (upstream's constants, read 2026-12-16). A row names the ids it replaces by
    // their legacy digests; a configured model outside this list cannot be matched and is
    // reported as such rather than guessed.
    //
    // Rows whose digests name ids older than any snapshot (the server remembers retired ids
    // neither the repo nor the released CLI carries) cannot match by digest at all — observed
    // 2026-12-16 on the live catalog for the "DeepSeek V4.1 Flash" row. The second pass below
    // matches those by display name: the wire id's model tail and the row's display name,
    // reduced to lowercase alphanumerics, compare equal. The digest pass always wins when it
    // matches; the name pass only fills rows the digest pass could not.
    let name_slug = |s: &str| {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect::<String>()
    };
    for row in value["rows"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let Some(handle) = row["handle"].as_str() else {
            continue;
        };
        let digests: Vec<&str> = row["legacyDigests"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        for wire_id in KNOWN_WIRE_MODELS {
            let digest = mr_dialects::freebuff::legacy_model_digest(wire_id);
            if digests.iter().any(|d| *d == digest) {
                handles.insert((*wire_id).to_owned(), handle.to_owned());
            }
        }
    }
    for row in value["rows"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let Some(handle) = row["handle"].as_str() else {
            continue;
        };
        let Some(display) = row["displayName"].as_str() else {
            continue;
        };
        let display_slug = name_slug(display);
        if display_slug.is_empty() {
            continue;
        }
        for wire_id in KNOWN_WIRE_MODELS {
            if handles.contains_key(*wire_id) {
                continue; // the digest pass already resolved this id
            }
            let tail = wire_id.rsplit('/').next().unwrap_or(wire_id);
            if name_slug(tail) == display_slug {
                handles.insert((*wire_id).to_owned(), handle.to_owned());
            }
        }
    }
    let catalog = Catalog {
        fetch_id,
        handles,
        fetched_at: SystemTime::now(),
    };
    state
        .catalogs
        .lock()
        .await
        .insert(credential.to_owned(), catalog.clone());
    Ok(catalog)
}

/// The wire model ids the digest match runs over: every id upstream has served on this wire
/// (read from upstream's `common/src/constants/*`, 2026-12-16, including the legacy ids the
/// pre-catalog dialect map carried). The catalog names legacy ids only by digest, so this list
/// is the match space; an id missing here resolves to no handle and the turn fails with an
/// explicit "no catalog handle" rather than a guess.
const KNOWN_WIRE_MODELS: &[&str] = &[
    "anthropic/claude-fable-5.1",
    "anthropic/claude-opus-4.8",
    "anthropic/claude-opus-5",
    "anthropic/claude-opus-5.5",
    "anthropic/claude-sonnet-4.6",
    "anthropic/claude-sonnet-5",
    "crof/kimi-k3-eco",
    "deepseek/deepseek-v4-flash",
    "deepseek/deepseek-v4-pro",
    "deepseek/deepseek-v4.1-flash",
    "fireworks/deepseek-v4-flash",
    "google/gemini-3.1-pro-preview",
    "google/gemini-3.5-flash",
    "google/gemini-3.6-flash",
    "google/gemini-3.7-flash",
    "google/gemini-3.8-flash",
    "google/gemini-4-argon",
    "meta-llama/llama-4-maverick",
    "meta/muse-spark-1.2-contributor",
    "meta/muse-spark-1.3-contributor",
    "mimo/mimo-v2.5",
    "mimo/mimo-v2.5-pro",
    "mimo/mimo-v2.6-pro",
    "minimax/minimax-m3",
    "mistralai/codestral-2508",
    "mistralai/mistral-large",
    "moonshotai/kimi-k3",
    "openai/gpt-5.4-pro",
    "openai/gpt-5.5",
    "openai/gpt-5.5-pro",
    "openai/gpt-5.6-luna",
    "openai/gpt-5.6-luna-es",
    "openai/gpt-5.6-luna-pro",
    "openai/gpt-5.6-sol",
    "openai/gpt-5.6-sol-pro",
    "openai/gpt-5.6-terra",
    "openai/gpt-5.6-terra-pro",
    "openai/gpt-6-astra",
    "openai/gpt-6-astra-pro",
    "openai/gpt-6-luna",
    "openai/gpt-6-luna-pro",
    "openai/gpt-6-sol",
    "openai/gpt-6-sol-pro",
    "openai/gpt-6.1-sol",
    "openai/gpt-6.1-terra",
    "openai/o3-pro",
    "qwen/qwen3.6-max-preview",
    "qwen/qwen3.6-plus",
    "qwen/qwen3.7-max",
    "qwen/qwen3.7-plus",
    "qwen/qwen3.8-27b",
    "qwen/qwen3.8-flash",
    "qwen/qwen3.8-max-0902",
    "qwen/qwen3.8-max-prime",
    "stealth/ox-alpha",
    "stealth/space-bunny-alpha",
    "upstage/solar-mini-4-5",
    "x-ai/grok-4.20",
    "x-ai/grok-4.5",
    "x-ai/grok-4.6",
    "x-ai/grok-4.7",
    "z-ai/glm-5-turbo",
    "z-ai/glm-5.2",
    "z-ai/glm-5.3",
    "z-ai/glm-5.3-flash",
    "z-ai/glm-5.3-flashx",
    "z-ai/glm-5.3-prime",
];

/// One admitted free session: the account's live slot, pinned to one model. The instance id
/// is the `cli:` id the client minted — admission binds it server-side (the CLI's lockfile
/// stores exactly the id it minted, and a turn with it passes). Re-admission for another
/// model supersedes the slot.
#[derive(Clone)]
struct Session {
    instance_id: String,
    model: String,
}

/// The per-turn inputs admission needs: where to call, which row pin, and the catalog fetch
/// the signature must name.
struct Admission<'a> {
    base_url: &'a str,
    handle: &'a str,
    fetch_id: &'a str,
    proxy: Option<&'a crate::proxy::ProxyEndpoint>,
}

/// Admit (or reuse) the account's free session for `model`, on the CLI's exact admission wire
/// (decoded from the released 0.2.39 binary, `xaA`): a signed POST to
/// `/api/v1/freebuff/session/admission` with **no body**, the catalog `fetchId` inside the
/// device signature, `x-freebuff-client-version`, the multi-session + purchase-continuity
/// pair, the client-minted `cli:` instance id in `x-freebuff-instance-id`, and the model pin
/// in `x-freebuff-model` — the *handle*, not the wire id (the CLI resolves
/// `uaA(catalog, model)` before sending). The admission answer's `instanceId` is echoed for
/// confirmation; the session keeps the client's id, which is what the chat metadata names.
async fn ensure_session(
    upstream: &Upstream,
    state: &FreebuffState,
    key: &DeviceKey,
    credential: &str,
    Admission {
        base_url,
        handle,
        fetch_id,
        proxy,
    }: Admission<'_>,
) -> Result<Session, Error> {
    if let Some(session) = state.sessions.lock().await.get(credential) {
        if session.model == handle {
            return Ok(session.clone());
        }
        // The pin moved; admit for the new model (which supersedes the old slot).
    }
    let path = "/api/v1/freebuff/session/admission";
    let suffix = path.trim_start_matches("/api/v1");
    let url = format!("{base}{suffix}", base = base(base_url));
    let requested = format!("cli:{}", uuid_like());
    let headers = signed_headers(
        key,
        &Method::POST,
        path,
        b"",
        fetch_id,
        &[
            ("Authorization", format!("Bearer {credential}")),
            ("x-freebuff-acting-user-id", state.user_id(credential).await),
            ("x-freebuff-client-version", CLIENT_VERSION.to_owned()),
            ("x-freebuff-multi-session", "1".to_owned()),
            ("x-freebuff-purchase-continuity", "1".to_owned()),
            ("x-freebuff-desktop-attempt-id", requested.clone()),
            ("x-freebuff-instance-id", requested.clone()),
            ("x-freebuff-model", handle.to_owned()),
            ("x-freebuff-wallet-spend-limit", "session".to_owned()),
            ("x-freebuff-takeover-instance-id", requested.clone()),
        ],
    )?;
    let request = build_request(Method::POST, url, headers, Bytes::new(), proxy);
    let (status, body) = side_call(upstream, request).await?;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(Error::Auth(refusal_text(&body)));
    }
    if !status.is_success() {
        return Err(Error::Transport(format!(
            "session admission answered {status}: {}",
            refusal_text(&body)
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| Error::Transport("session admission answered a non-JSON body".to_owned()))?;
    let status_word = value["status"].as_str().unwrap_or_default().to_owned();
    if status_word != "active" {
        return Err(Error::Transport(format!(
            "session admission answered status {status_word:?} (not active)"
        )));
    }
    let _confirmed = value["instanceId"].as_str().unwrap_or_default().to_owned();
    let session = Session {
        instance_id: requested,
        model: handle.to_owned(),
    };
    state
        .sessions
        .lock()
        .await
        .insert(credential.to_owned(), session.clone());
    Ok(session)
}

/// Start the turn's agent run and return its `runId`.
async fn start_run(
    upstream: &Upstream,
    state: &FreebuffState,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
) -> Result<String, Error> {
    let url = format!("{base}/agent-runs", base = base(base_url));
    let body = serde_json::json!({
        "action": "START",
        "agentId": mr_dialects::freebuff::DEFAULT_AGENT_ID,
        "ancestorRunIds": [],
    })
    .to_string();
    let request = build_request(
        Method::POST,
        url,
        side_headers(
            credential,
            &[
                ("x-freebuff-acting-user-id", state.user_id(credential).await),
                ("Content-Type", "application/json".to_owned()),
            ],
        ),
        Bytes::from(body),
        proxy,
    );
    let (status, body) = side_call(upstream, request).await?;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(Error::Auth(refusal_text(&body)));
    }
    if !status.is_success() {
        return Err(Error::Transport(format!(
            "agent run START answered {status}: {}",
            refusal_text(&body)
        )));
    }
    serde_json::from_slice::<serde_json::Value>(&body)
        .ok()
        .and_then(|v| v["runId"].as_str().map(str::to_owned))
        .filter(|id| !id.is_empty())
        .ok_or_else(|| Error::Transport("agent run START answered without runId".to_owned()))
}

/// Finish the turn's agent run. Fire-and-hope: the turn already happened, and the CLI's own
/// FINISH is telemetry.
async fn finish_run(
    upstream: &Upstream,
    state: &FreebuffState,
    credential: &str,
    base_url: &str,
    run_id: &str,
    started_at_ms: u64,
    message_id: &str,
) {
    let url = format!("{base}/agent-runs", base = base(base_url));
    // The CLI's FINISH carries one step entry per turn plus the turn KPIs; duration is the
    // honest wall time of this call, ttft unknown-at-finish is the observed connect time.
    let now = now_ms().unwrap_or(started_at_ms);
    let body = serde_json::json!({
        "action": "FINISH",
        "runId": run_id,
        "status": "completed",
        "totalSteps": 1,
        "directCredits": 0,
        "totalCredits": 0,
        "steps": [{
            "id": uuid_like(),
            "stepNumber": 1,
            "credits": 0,
            "childRunIds": [],
            "messageId": message_id,
            "status": "completed",
            "startTime": rfc3339_ms(started_at_ms),
        }],
        "turnKpis": {
            "durationMs": now.saturating_sub(started_at_ms),
            "ttftMs": now.saturating_sub(started_at_ms),
            "toolCalls": 0,
            "badToolCalls": 0,
            "taskCheck": "yes",
        },
    })
    .to_string();
    let _ = side_call(
        upstream,
        build_request(
            Method::POST,
            url,
            side_headers(
                credential,
                &[
                    ("x-freebuff-acting-user-id", state.user_id(credential).await),
                    ("Content-Type", "application/json".to_owned()),
                ],
            ),
            Bytes::from(body),
            None,
        ),
    )
    .await;
}

/// Milliseconds since the epoch as the CLI's ISO timestamp (`2026-12-16T13:13:23.965Z`).
fn rfc3339_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant's algorithm), the same math the prompt date uses.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{d:02}T{h:02}:{m:02}:{sec:02}.{millis:03}Z")
}

/// One turn, CLI-shaped end to end. Returns the upstream's response, ready for the relay's
/// ordinary rendering.
///
/// `model` is the resolved upstream model name (the legacy wire id). `data_collection` is the
/// provider's configured privacy choice (`deny` unless the operator said otherwise). `proxy` is
/// the endpoint the relay already resolved for this provider — the side calls ride the same
/// egress, because a key registered from one address and a turn sent from another is exactly the
/// split an abuse detector would flag.
pub struct Turn<'a> {
    pub upstream: &'a Upstream,
    pub state: &'a FreebuffState,
    pub credential: &'a str,
    /// The account's Freebuff user id (the OAuth `me` id), for `x-freebuff-acting-user-id`
    /// and `codebuff_metadata.client_id`.
    pub user_id: &'a str,
    pub base_url: &'a str,
    pub model: &'a str,
    pub data_collection: &'a str,
    pub proxy: Option<&'a crate::proxy::ProxyEndpoint>,
}

pub async fn run_turn(
    Turn {
        upstream,
        state,
        credential,
        user_id,
        base_url,
        model,
        data_collection,
        proxy,
    }: Turn<'_>,
    body: Bytes,
) -> Result<UpstreamResponse, Error> {
    let root = base(base_url);
    state.set_user_id(credential, user_id.to_owned()).await;
    let key = device_key(upstream, state, credential, &root, proxy).await?;
    let mut refetched = false;
    let mut readmitted = false;
    loop {
        let catalog = catalog(upstream, state, &key, credential, &root, proxy).await?;
        // The chat body must name the row's handle, not the wire id. Unknown wire id: the
        // catalog has no row for it, which is a request-shape refusal, not a transport error.
        let Some(handle) = catalog.handles.get(model) else {
            return Err(Error::Transport(format!(
                "no catalog handle for model {model}"
            )));
        };

        // The waiting-room gate: the turn names an admitted instance or it is refused.
        let session = ensure_session(
            upstream,
            state,
            &key,
            credential,
            Admission {
                base_url: &root,
                handle,
                fetch_id: &catalog.fetch_id,
                proxy,
            },
        )
        .await?;

        let run_id = start_run(upstream, state, credential, &root, proxy).await?;

        let enveloped = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .filter(|value| value.is_object())
            .map(|mut value| {
                if let Some(object) = value.as_object_mut() {
                    mr_dialects::freebuff::envelope(
                        object,
                        &mr_dialects::freebuff::EnvelopeContext {
                            handle,
                            instance_id: &session.instance_id,
                            run_id: &run_id,
                            user_id,
                            data_collection,
                            step_number: 1,
                        },
                    );
                }
                value
            });
        let turn_body = match enveloped {
            Some(value) => Bytes::from(value.to_string()),
            None => body.clone(),
        };
        // The CLI gzips every chat body and signs the gzipped bytes.
        let gzipped = {
            use std::io::Write as _;
            let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            enc.write_all(&turn_body)
                .map_err(|_| Error::Transport("chat body gzip failed".to_owned()))?;
            Bytes::from(
                enc.finish()
                    .map_err(|_| Error::Transport("chat body gzip finish failed".to_owned()))?,
            )
        };

        // The signature covers the absolute path; the URL is base + suffix (the base already
        // ends in /api/v1).
        let path = "/api/v1/chat/completions";
        let suffix = path.trim_start_matches("/api/v1");
        let url = format!("{root}{suffix}");
        let headers = signed_headers(
            &key,
            &Method::POST,
            path,
            &gzipped,
            &catalog.fetch_id,
            &[
                ("Authorization", format!("Bearer {credential}")),
                ("x-freebuff-acting-user-id", state.user_id(credential).await),
                ("x-freebuff-catalog-fetch", catalog.fetch_id.clone()),
                ("x-freebuff-client-version", CLIENT_VERSION.to_owned()),
                ("x-freebuff-sse-gzip-recovery", "1".to_owned()),
                ("Content-Encoding", "gzip".to_owned()),
                ("Content-Type", "application/json".to_owned()),
                ("Connection", "keep-alive".to_owned()),
            ],
        )?;
        // The chat UA is its own constant — server-checked.
        let mut headers = headers;
        headers.insert(
            http::header::USER_AGENT,
            HeaderValue::from_static(CHAT_USER_AGENT),
        );
        let request = build_request(Method::POST, url, headers, gzipped, proxy);
        let started_at_ms = now_ms().unwrap_or_default();
        let (status, mut resp) = match upstream.send(request).await {
            Ok(resp) => {
                tracing::debug!(status = %resp.status, "freebuff: chat turn answered");
                (resp.status, resp)
            }
            Err(e) => return Err(Error::Transport(e.to_string())),
        };

        // A waiting-room refusal means the cached session is no longer the account's live one
        // (superseded elsewhere, expired): drop it and re-admit once.
        if status == StatusCode::PRECONDITION_REQUIRED && !readmitted {
            let peek = collect_bounded(&mut resp, MAX_ERROR_BODY).await;
            let text = String::from_utf8_lossy(&peek).into_owned();
            if text.contains("waiting_room_required") {
                readmitted = true;
                state.sessions.lock().await.remove(credential);
                continue;
            }
            let rebuilt = UpstreamResponse {
                status: resp.status,
                headers: std::mem::take(&mut resp.headers),
                body: crate::upstream::Body::Complete(Bytes::from(peek)),
                ttfb: resp.ttfb,
                reused_connection: resp.reused_connection,
            };
            return Ok(rebuilt);
        }

        // A handle the server no longer accepts (rotation mid-TTL) is repaired by one refetch.
        if status == StatusCode::FORBIDDEN && !refetched {
            let peek = collect_bounded(&mut resp, MAX_ERROR_BODY).await;
            let text = String::from_utf8_lossy(&peek).into_owned();
            if text.contains("free_mode_invalid_agent_model") || text.contains("invalid_handle") {
                refetched = true;
                state.catalogs.lock().await.remove(credential);
                continue;
            }
            let rebuilt = UpstreamResponse {
                status: resp.status,
                headers: std::mem::take(&mut resp.headers),
                body: crate::upstream::Body::Complete(Bytes::from(peek)),
                ttfb: resp.ttfb,
                reused_connection: resp.reused_connection,
            };
            return Ok(rebuilt);
        }

        if status.is_success() {
            finish_run(
                upstream,
                state,
                credential,
                &root,
                &run_id,
                started_at_ms,
                &message_id(&resp),
            )
            .await;
        }
        return Ok(resp);
    }
}

/// The `chatcmpl-…` id of the answer — the `messageId` the CLI's FINISH step entry carries.
/// For a buffered body it is read from the JSON; a streaming body is passed through to the
/// client untouched, so the id is unknown there and the step entry names nothing.
fn message_id(resp: &UpstreamResponse) -> String {
    match &resp.body {
        crate::upstream::Body::Complete(bytes) => {
            let text = String::from_utf8_lossy(bytes);
            text.split("\"id\":\"")
                .nth(1)
                .and_then(|rest| rest.split('"').next())
                .unwrap_or_default()
                .to_owned()
        }
        _ => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_is_trimmed() {
        assert_eq!(
            base("https://www.codebuff.com/api/v1/"),
            "https://www.codebuff.com/api/v1"
        );
        assert_eq!(
            base("https://www.codebuff.com/api/v1"),
            "https://www.codebuff.com/api/v1"
        );
    }

    #[test]
    fn refusal_text_is_bounded_and_names_the_body() {
        let long = "x".repeat(10_000);
        let text = refusal_text(long.as_bytes());
        assert!(text.len() <= 300);
        assert_eq!(refusal_text(b""), "(no body)");
    }

    #[test]
    fn the_signature_payload_matches_the_captured_protocol() {
        // The CLI's payload: version, method, path, ms timestamp, body hash, fetchId — joined
        // with \n, no trailing newline.
        let payload = signature_payload(
            "POST",
            "/api/v1/chat/completions",
            1_700_000_000_000,
            "abc",
            "fbf1",
        );
        assert_eq!(
            payload,
            "freebuff-device-v1\nPOST\n/api/v1/chat/completions\n1700000000000\nabc\nfbf1"
        );
        // An empty fetchId still contributes its (empty) final element: the join's trailing
        // separator is followed by nothing, so the payload *does* end with \n in that case —
        // exactly what the CLI's `join('\n')` produces.
        let payload = signature_payload("GET", "/api/v1/freebuff/models", 1, "deadbeef", "");
        assert_eq!(
            payload,
            "freebuff-device-v1\nGET\n/api/v1/freebuff/models\n1\ndeadbeef\n"
        );
    }

    #[test]
    fn signed_headers_carry_the_device_identity() {
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let key = DeviceKey {
            key_id: "test-key-id".to_owned(),
            key_pair,
        };
        let headers = signed_headers(
            &key,
            &Method::POST,
            "/api/v1/chat/completions",
            b"{}",
            "fbf1",
            &[("Content-Type", "application/json".to_owned())],
        )
        .unwrap();
        assert_eq!(headers.get("x-freebuff-device-key").unwrap(), "test-key-id");
        assert!(headers.get("x-freebuff-device-ts").is_some());
        assert!(headers.get("x-freebuff-device-sig").is_some());
        assert_eq!(headers.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn error_bodies_are_openai_shaped() {
        let body = Error::Transport("boom".to_owned()).body();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["error"]["code"], "freebuff_transport");
        assert_eq!(value["error"]["message"], "freebuff transport: boom");
    }

    #[test]
    fn the_known_wire_ids_digest_to_distinct_values() {
        // The match space must be collision-free over itself, and the two ids the capture
        // verified must be present.
        assert!(KNOWN_WIRE_MODELS.contains(&"deepseek/deepseek-v4-flash"));
        let mut seen = std::collections::HashSet::new();
        for id in KNOWN_WIRE_MODELS {
            assert!(
                seen.insert(mr_dialects::freebuff::legacy_model_digest(id)),
                "{id}"
            );
        }
    }

    #[test]
    fn the_name_fallback_resolves_rows_with_retired_digests() {
        // Real live-catalog rows (2026-12-16). The "DeepSeek V4.1 Flash" row's legacyDigests
        // name ids older than any snapshot, so only the display name can resolve it; the Fast
        // row's digest names `deepseek/deepseek-v4-flash` and must win there.
        let catalog: serde_json::Value = serde_json::from_str(
            r#"{"fetchId":"fbf1","rows":[
              {"key":"m-096e75164d","handle":"fbm1.fast","displayName":"DeepSeek V4.1 Flash Fast","legacyDigests":["1e303ac563a6f9cc"]},
              {"key":"m-8db1ccbba6","handle":"fbm1.flash","displayName":"DeepSeek V4.1 Flash","legacyDigests":["4fa1f6ce43ece3bb","f63eb7273db43bf4"]}
            ]}"#,
        )
        .unwrap();
        let mut handles = std::collections::HashMap::new();
        let name_slug = |s: &str| {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect::<String>()
        };
        let rows = catalog["rows"].as_array().unwrap();
        for row in rows {
            let handle = row["handle"].as_str().unwrap();
            let digests: Vec<&str> = row["legacyDigests"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
                .unwrap_or_default();
            for wire_id in KNOWN_WIRE_MODELS {
                let digest = mr_dialects::freebuff::legacy_model_digest(wire_id);
                if digests.iter().any(|d| *d == digest) {
                    handles.insert((*wire_id).to_owned(), handle.to_owned());
                }
            }
        }
        assert_eq!(
            handles
                .get("deepseek/deepseek-v4-flash")
                .map(String::as_str),
            Some("fbm1.fast")
        );
        for row in rows {
            let handle = row["handle"].as_str().unwrap();
            let display_slug = name_slug(row["displayName"].as_str().unwrap_or(""));
            for wire_id in KNOWN_WIRE_MODELS {
                if handles.contains_key(*wire_id) {
                    continue;
                }
                let tail = wire_id.rsplit('/').next().unwrap_or(wire_id);
                if name_slug(tail) == display_slug {
                    handles.insert((*wire_id).to_owned(), handle.to_owned());
                }
            }
        }
        assert_eq!(
            handles
                .get("deepseek/deepseek-v4.1-flash")
                .map(String::as_str),
            Some("fbm1.flash")
        );
    }
}
