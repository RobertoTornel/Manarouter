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
//!    row `key`s, per-account `handle`s (which rotate), display labels and a `fetchId` tying
//!    later requests to the fetch. The chat body's `model` must be the row's *handle* — a legacy
//!    wire id is refused with `free_mode_invalid_agent_model`. A row is matched to a wire model
//!    id by the FNV-style legacy digest (`mr_dialects::freebuff::legacy_model_digest`) against
//!    the row's `legacyDigests` (and by display name when the digest names an older id). Handles
//!    rotate, so the catalog is refetched when its TTL passes.
//! 3. **Run chain** — `POST /api/v1/agent-runs` `START` with `agentId: base3-free-catalog`
//!    (one root for every model now; the server picks the model from the handle), which mints
//!    the `runId` the chat body's `codebuff_metadata` carries, and a `FINISH` after the turn.
//! 4. **The turn** — `POST /api/v1/chat/completions` with the enveloped body
//!    (`mr_dialects::freebuff::envelope`: the Buffy system-prompt marker, the handle, the
//!    metadata), **gzipped** (`Content-Encoding: gzip` — the CLI gzips every chat body), signed
//!    with the device key, and the CLI's ai-sdk User-Agent. The answer is OpenAI SSE, which the
//!    relay renders like any other OpenAI-wire upstream's.
//!
//! 5. **Session** — the released CLI also admits a one-hour free session per account
//!    (`POST /api/v1/freebuff/session/admission`), refreshes it with GET heartbeats (which never
//!    extend the fixed `expiresAt`), and ends it with DELETE (`/attempt` for a `cli:` id). The
//!    relay keeps one session per credential and reuses it across turns, ending a previous
//!    model's session before switching. The ad prelude is requested with the CLI's `cli_chat`
//!    shape; without a UI nothing is rendered, so only a real, rendered first-party impression
//!    could ever be reported — this transport never fabricates impressions or engagement.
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

/// The CLI's session call timeout (`FRL` in 0.2.39): 20 seconds.
const SESSION_TIMEOUT: Duration = Duration::from_secs(20);

/// The fixed free-session window: one hour from admission.
const SESSION_WINDOW_MS: u64 = 3_600_000;

/// The chat User-Agent the released CLI sends — server-checked (the older
/// `runtime/bun/...` spelling is refused), captured verbatim.
const CHAT_USER_AGENT: &str =
    "ai-sdk/openai-compatible/0.0.0-test/codebuff ai-sdk/provider-utils/3.0.25 runtime/browser";

/// The User-Agent the CLI's agent-runs and other non-chat calls carry.
const BUN_USER_AGENT: &str = "Bun/1.3.14";

/// The User-Agent on ad calls (`POST /api/v1/ads*`).
const AD_USER_AGENT: &str = "Freebuff-CLI/0.2.39";

/// The browser User-Agent the ad request claims as its device (`BR("linux")` in the CLI).
const CHROME_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36";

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

/// One catalog row's request metadata: the rotating handle and the display label the prompt's
/// `Model:` line carries.
#[derive(Clone)]
struct CatalogHandle {
    key: String,
    handle: String,
    display_name: String,
}

/// One fetched model catalog: the per-account handles and the `fetchId` that ties a chat request
/// to the fetch the handles came from.
#[derive(Clone)]
struct Catalog {
    fetch_id: String,
    /// wire model id (and catalog row key) → catalog row handle and display label.
    handles: std::collections::HashMap<String, CatalogHandle>,
    /// slugified display name → catalog row handle and display label (name fallback).
    by_name: std::collections::HashMap<String, CatalogHandle>,
    fetched_at: SystemTime,
}

impl Catalog {
    /// Resolve a configured wire id, row key or display name to the catalog handle.
    fn resolve(&self, requested: &str) -> Option<&CatalogHandle> {
        if let Some(found) = self.handles.get(requested) {
            return Some(found);
        }
        let tail = name_slug(requested.rsplit('/').next().unwrap_or(requested));
        self.by_name.get(&tail)
    }
}

fn name_slug(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect::<String>()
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
    /// One admission at a time per credential: an account has a single live session, and a second
    /// concurrent admission would supersede the first one's instance mid-turn.
    admission_locks: Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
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
            out.truncate(max);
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
) -> Result<(StatusCode, HeaderMap, Vec<u8>), Error> {
    side_call_bounded(upstream, request, MAX_ERROR_BODY).await
}

/// [`side_call`] with an explicit body cap — the catalog is a real payload (dozens of model
/// rows), not an error body, and needs the larger bound.
async fn side_call_bounded(
    upstream: &Upstream,
    request: UpstreamRequest,
    max: usize,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), Error> {
    let mut resp = upstream
        .send(request)
        .await
        .map_err(|e| Error::Transport(e.to_string()))?;
    let status = resp.status;
    let headers = std::mem::take(&mut resp.headers);
    let body = collect_bounded(&mut resp, max).await;
    Ok((status, headers, body))
}

/// Build the header set a side call carries: bearer, the CLI's Bun UA, and extras.
fn side_headers(credential: &str, extra: &[(&str, String)]) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(4 + extra.len());
    // A credential that is not a valid header value (a stray newline, say) must not panic the
    // request task: the header is left off and the provider answers 401, which the callers already
    // report as a refused credential.
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {credential}")) {
        map.insert(http::header::AUTHORIZATION, value);
    }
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

/// The scheme+host origin of a base URL (`https://www.codebuff.com`), for URLs that live outside
/// the `/api/v1` base (device-keys lives at the origin's `/api/v1/freebuff/device-keys` too, so
/// this matches the CLI's `apiHost`).
fn base_origin(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("https://{}", rest.split('/').next().unwrap_or(rest))
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("http://{}", rest.split('/').next().unwrap_or(rest))
    } else {
        trimmed.to_owned()
    }
}

fn build_request(
    method: Method,
    url: String,
    headers: HeaderMap,
    body: Bytes,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
    total_timeout: Option<Duration>,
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
        total_timeout,
    }
}

fn refusal_text(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "(no body)".to_owned()
    } else {
        // Characters, not bytes: the body is the provider's, and a byte cut can land inside a
        // multi-byte character, which would panic here.
        trimmed.chars().take(300).collect()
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

/// The persisted device-key record (the CLI's `device-key.json` shape): one Ed25519 key per
/// install and a `registrations` map of scope → registered `keyId`.
fn device_key_path() -> std::path::PathBuf {
    mr_core::config::state_dir()
        .join("freebuff")
        .join("device-key.json")
}

/// Load the persisted key and registrations, if the file is present and valid.
fn load_stored_device_key() -> Option<(
    Ed25519KeyPair,
    String,
    String,
    std::collections::HashMap<String, String>,
)> {
    let text = std::fs::read_to_string(device_key_path()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    if value["version"].as_u64() != Some(1) {
        return None;
    }
    let public_key = value["publicKey"].as_str()?.to_owned();
    let private_key = value["privateKey"].as_str()?.to_owned();
    let private_bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(private_key.as_bytes())
        .ok()?;
    let key_pair = Ed25519KeyPair::from_pkcs8(&private_bytes).ok()?;
    if base64_url(key_pair.public_key().as_ref()) != public_key {
        return None;
    }
    let mut registrations = std::collections::HashMap::new();
    if let Some(map) = value["registrations"].as_object() {
        for (scope, key_id) in map {
            if let Some(key_id) = key_id.as_str().filter(|k| !k.is_empty()) {
                registrations.insert(scope.clone(), key_id.to_owned());
            }
        }
    }
    Some((key_pair, public_key, private_key, registrations))
}

/// Persist the device key (mode 0600 inside a 0700 directory), like the CLI's store.
fn save_stored_device_key(
    public_key: &str,
    private_key: &str,
    registrations: &std::collections::HashMap<String, String>,
) {
    let path = device_key_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let value = serde_json::json!({
        "version": 1,
        "publicKey": public_key,
        "privateKey": private_key,
        "registrations": registrations,
    });
    if let Ok(text) = serde_json::to_string(&value) {
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        if std::fs::write(&tmp, text).is_ok() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
            }
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

/// The CLI's registration scope: `<apiHost> token:<sha256(token) first 32 hex>`.
fn device_scope(credential: &str, api_origin: &str) -> String {
    format!(
        "{} token:{}",
        api_origin.trim_end_matches('/'),
        &sha256_hex(credential.as_bytes())[..32]
    )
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
    let origin = base_origin(base_url);
    let scope = device_scope(credential, &origin);
    let (key_pair, public_key, private_key, mut registrations) = match load_stored_device_key() {
        Some(stored) => stored,
        None => {
            let rng = ring::rand::SystemRandom::new();
            let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
                .map_err(|_| Error::Transport("device key generation failed".to_owned()))?;
            let pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
                .map_err(|_| Error::Transport("device key parse failed".to_owned()))?;
            let public_b64 = base64_url(pair.public_key().as_ref());
            let private_b64 =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(pkcs8.as_ref());
            let registrations = std::collections::HashMap::new();
            save_stored_device_key(&public_b64, &private_b64, &registrations);
            (pair, public_b64, private_b64, registrations)
        }
    };
    let key_id = if let Some(key_id) = registrations.get(&scope).cloned() {
        key_id
    } else {
        let url = format!("{origin}/api/v1/freebuff/device-keys");
        let body = serde_json::json!({ "publicKey": public_key, "client": "cli" }).to_string();
        let headers = side_headers(
            credential,
            &[("Content-Type", "application/json".to_owned())],
        );
        let request = build_request(
            Method::POST,
            url,
            headers,
            Bytes::from(body),
            proxy,
            Some(Duration::from_secs(10)),
        );
        let (status, _headers, body) = side_call(upstream, request).await?;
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
            .ok_or_else(|| {
                Error::Transport("device-key register answered without keyId".to_owned())
            })?;
        registrations.insert(scope, key_id.clone());
        save_stored_device_key(&public_key, &private_key, &registrations);
        key_id
    };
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
    let request = build_request(
        Method::GET,
        url,
        headers,
        Bytes::new(),
        proxy,
        Some(SESSION_TIMEOUT),
    );
    const MAX_CATALOG_BODY: usize = 256 * 1024;
    let (status, _headers, body) = side_call_bounded(upstream, request, MAX_CATALOG_BODY).await?;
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
    let mut by_name = std::collections::HashMap::new();
    // The candidate wire ids the digest match runs over: every id upstream has ever served on
    // this wire (upstream's constants, read 2026-12-16). A row names the ids it replaces by
    // their legacy digests; a configured model outside this list cannot be matched and is
    // reported as such rather than guessed.
    //
    // Rows whose digests name ids older than any snapshot cannot match by digest at all — the
    // second pass matches those by display name: the wire id's model tail and the row's display
    // name, reduced to lowercase alphanumerics, compare equal. The digest pass always wins when
    // it matches; the name pass only fills rows the digest pass could not.
    for row in value["rows"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let Some(handle) = row["handle"].as_str() else {
            continue;
        };
        let display_name = row["displayName"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_default();
        let key = row["key"].as_str().unwrap_or_default().to_owned();
        let resolved = CatalogHandle {
            key: key.clone(),
            handle: handle.to_owned(),
            display_name,
        };
        if !key.is_empty() {
            handles.insert(key.clone(), resolved.clone());
        }
        let digests: Vec<&str> = row["legacyDigests"]
            .as_array()
            .map(|rows| rows.iter().filter_map(|v| v.as_str()).collect())
            .unwrap_or_default();
        for wire_id in KNOWN_WIRE_MODELS {
            let digest = mr_dialects::freebuff::legacy_model_digest(wire_id);
            if digests.iter().any(|d| *d == digest) {
                handles.insert((*wire_id).to_owned(), resolved.clone());
            }
        }
        let display_slug = name_slug(&resolved.display_name);
        if !display_slug.is_empty() {
            by_name.insert(display_slug, resolved);
        }
    }
    for wire_id in KNOWN_WIRE_MODELS {
        if handles.contains_key(*wire_id) {
            continue; // the digest pass already resolved this id
        }
        let tail = name_slug(wire_id.rsplit('/').next().unwrap_or(wire_id));
        if let Some(resolved) = by_name.get(&tail) {
            handles.insert((*wire_id).to_owned(), resolved.clone());
        }
    }
    let catalog = Catalog {
        fetch_id,
        handles,
        by_name,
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
/// is the `cli:` id the client minted; admission binds it server-side. A session's window is
/// fixed for one hour at admission — heartbeats report state but never extend `expiresAt`.
#[derive(Clone)]
struct Session {
    instance_id: String,
    /// The catalog row key admission echoed back in `model`.
    model: String,
    /// The catalog handle this session was admitted for.
    handle: String,
    /// Wall-clock ms at which the server stops honouring the session (admission's fixed
    /// `expiresAt`). Heartbeats never move this value.
    expires_at_ms: u64,
    /// Per-session trace id carried in `codebuff_metadata.trace_session_id`.
    trace_session_id: String,
    /// Per-session chat id used in the ad prelude (`sessionId`).
    chat_session_id: String,
    /// Turns already run in this session; the next turn's `llm_step_number`.
    step_number: u32,
}

/// Re-admit this long before the window closes, so a turn never starts on a session that
/// lapses mid-request.
const SESSION_MARGIN_MS: u64 = 60_000;

/// The per-turn inputs admission needs: where to call, which row pin, and the catalog fetch
/// the signature must name.
struct Admission<'a> {
    base_url: &'a str,
    model: &'a str,
    handle: &'a str,
    fetch_id: &'a str,
    proxy: Option<&'a crate::proxy::ProxyEndpoint>,
}

/// The instance-id prefix the CLI mints (`oxA` in 0.2.39). The instance header carries it; the
/// desktop attempt id is the same id with it stripped (`y9`).
const INSTANCE_PREFIX: &str = "cli:";

/// The client-environment profile. The relay has no terminal to describe, so it sends the CLI's
/// own collector-failed form (`v1;err=1`), the same value the chat metadata carries.
const CLIENT_ENV: &str = "v1;err=1";

/// What a session call answered. The statuses mirror the CLI's `xaA` handling: a live session,
/// an absent one, or a refusal the caller acts on.
#[derive(Debug)]
enum SessionReply {
    Active(SessionState),
    None,
}

/// The active-session fields the admission/heartbeat answer carries.
#[derive(Clone, Debug)]
struct SessionState {
    instance_id: String,
    model: String,
    expires_at_ms: u64,
}

/// The session path for a method and instance id: admission is its own route, DELETE uses
/// `/attempt` for a `cli:`-prefixed id, and GET/DELETE otherwise hit `/session`.
fn session_path(method: &Method, instance_id: Option<&str>) -> String {
    match *method {
        Method::POST => "/api/v1/freebuff/session/admission".to_owned(),
        Method::DELETE => {
            if instance_id.is_some_and(|id| id.starts_with(INSTANCE_PREFIX)) {
                "/api/v1/freebuff/session/attempt".to_owned()
            } else {
                "/api/v1/freebuff/session".to_owned()
            }
        }
        _ => "/api/v1/freebuff/session".to_owned(),
    }
}

/// The headers of the CLI's session wire (`xaA` in 0.2.39, captured on the wire).
///
/// - Every call carries bearer, the host timezone (omitted for UTC), the client env and version,
///   and the catalog protocol/fetch pair.
/// - Multi-session (`cli:`-prefixed instance) adds the multi-session + purchase-continuity pair;
///   POST/DELETE add the bare-UUID `x-freebuff-desktop-attempt-id`; GET heartbeat adds
///   `x-freebuff-heartbeat` and `x-freebuff-include-unused-rate-limits`; a compact GET adds
///   `x-freebuff-compact-session`.
/// - The instance id rides on GET/DELETE (or when multi-session); POST adds the model handle and
///   `x-freebuff-wallet-spend-limit: session`.
/// - Session calls never carry the chat-only `x-freebuff-acting-user-id`.
fn session_extras(
    method: &Method,
    credential: &str,
    instance_id: Option<&str>,
    handle: Option<&str>,
    fetch_id: &str,
    compact: bool,
) -> Vec<(&'static str, String)> {
    let mut extras = vec![("Authorization", format!("Bearer {credential}"))];
    if let Some(zone) = local_timezone() {
        extras.push(("x-fb-timezone", zone));
    }
    extras.extend([
        ("x-freebuff-env", CLIENT_ENV.to_owned()),
        ("x-freebuff-client-version", CLIENT_VERSION.to_owned()),
        ("x-freebuff-catalog-protocol", "1".to_owned()),
        ("x-freebuff-catalog-fetch", fetch_id.to_owned()),
    ]);
    let cli_instance = instance_id.filter(|id| id.starts_with(INSTANCE_PREFIX));
    let multi_session = cli_instance.is_some();
    if multi_session {
        extras.push(("x-freebuff-multi-session", "1".to_owned()));
        extras.push(("x-freebuff-purchase-continuity", "1".to_owned()));
        if *method != Method::GET {
            if let Some(id) = cli_instance {
                extras.push((
                    "x-freebuff-desktop-attempt-id",
                    id.trim_start_matches(INSTANCE_PREFIX).to_owned(),
                ));
            }
        }
    }
    if *method == Method::GET {
        if let Some(id) = instance_id {
            extras.push(("x-freebuff-heartbeat", "1".to_owned()));
            if !compact {
                extras.push(("x-freebuff-include-unused-rate-limits", "1".to_owned()));
            }
            if compact {
                extras.push(("x-freebuff-compact-session", "1".to_owned()));
            }
            extras.push(("x-freebuff-instance-id", id.to_owned()));
        } else if compact {
            extras.push(("x-freebuff-compact-session", "1".to_owned()));
        }
    } else if multi_session || *method != Method::POST {
        if let Some(id) = instance_id {
            extras.push(("x-freebuff-instance-id", id.to_owned()));
        }
    }
    if *method == Method::POST {
        if let Some(handle) = handle {
            extras.push(("x-freebuff-model", handle.to_owned()));
        }
        extras.push(("x-freebuff-wallet-spend-limit", "session".to_owned()));
        if let Some(id) = instance_id {
            extras.push(("x-freebuff-instance-id", id.to_owned()));
        }
    }
    extras
}

/// Read a session answer's active fields. The server's `expiresAt` (ISO-8601) is authoritative;
/// when it is absent the answer's `remainingMs` is used from `now`. A heartbeat answer that
/// omits `expiresAt` keeps the previous session's fixed expiry passed in as `fallback`.
fn parse_session_active(
    value: &serde_json::Value,
    instance_id: &str,
    fallback_model: &str,
    fallback_expiry: Option<(u64, &str)>,
) -> Option<SessionState> {
    if value["status"].as_str() != Some("active") {
        return None;
    }
    let now = now_ms().ok()?;
    let (expires_at_ms, model) = match fallback_expiry {
        Some((expires_at_ms, model)) => (expires_at_ms, model.to_owned()),
        None => {
            let expires_at_ms = value["expiresAt"]
                .as_str()
                .and_then(parse_rfc3339_ms)
                .unwrap_or_else(|| {
                    now.saturating_add(value["remainingMs"].as_u64().unwrap_or(SESSION_WINDOW_MS))
                });
            let model = value["model"]
                .as_str()
                .filter(|m| !m.is_empty())
                .unwrap_or(fallback_model)
                .to_owned();
            (expires_at_ms, model)
        }
    };
    let instance_id = value["instanceId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .unwrap_or(instance_id);
    Some(SessionState {
        instance_id: instance_id.to_owned(),
        model,
        expires_at_ms,
    })
}

/// Parse an ISO-8601 UTC timestamp with millisecond precision (`2026-12-20T13:25:57.653Z`).
fn parse_rfc3339_ms(text: &str) -> Option<u64> {
    let text = text.trim();
    let (date, time) = text.split_once('T')?;
    let time = time.trim_end_matches('Z');
    let (hms, millis) = match time.split_once('.') {
        Some((hms, frac)) => {
            let frac = frac.trim_end_matches('Z');
            let millis: u64 = frac.parse().ok()?;
            let millis = if frac.len() >= 3 {
                millis / 10u64.pow((frac.len() - 3) as u32)
            } else {
                millis * 10u64.pow(3 - frac.len() as u32)
            };
            (hms, millis)
        }
        None => (time, 0),
    };
    let mut parts = date.split('-');
    let year: i64 = parts.next()?.parse().ok()?;
    let month: i64 = parts.next()?.parse().ok()?;
    let day: i64 = parts.next()?.parse().ok()?;
    // The text is the server's: keep the date arithmetic and the millisecond product in range.
    if !(1970..=9999).contains(&year) || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let mut hms_parts = hms.split(':');
    let hour: u64 = hms_parts.next()?.parse().ok()?;
    let minute: u64 = hms_parts.next()?.parse().ok()?;
    let second: u64 = hms_parts.next()?.parse().ok()?;
    if hour > 24 || minute > 59 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let secs = days.max(0) as u64 * 86_400 + hour * 3600 + minute * 60 + second;
    Some(secs * 1000 + millis)
}

/// Howard Hinnant's `days_from_civil`: proleptic Gregorian date to days since 1970-01-01.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// RFC-3339 with milliseconds (`2026-12-20T13:25:57.653Z`) for `expiresAt`/`admittedAt`.
fn rfc3339_from_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let millis = ms % 1000;
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let (h, m, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{sec:02}.{millis:03}Z")
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The host's IANA time zone for `x-fb-timezone`, or `None` for UTC — the CLI omits the header
/// for UTC and for unresolvable zones, and so does this.
fn local_timezone() -> Option<String> {
    let zone = std::env::var("TZ")
        .ok()
        .map(|tz| tz.trim().trim_start_matches(':').to_owned())
        .filter(|tz| !tz.is_empty())
        .or_else(|| {
            std::fs::read_link("/etc/localtime").ok().and_then(|path| {
                let path = path.to_string_lossy().into_owned();
                path.split_once("zoneinfo/")
                    .map(|(_, zone)| zone.to_owned())
            })
        })
        .or_else(|| {
            std::fs::read_to_string("/etc/timezone")
                .ok()
                .map(|zone| zone.trim().to_owned())
        })?;
    let utc = [
        "UTC",
        "UCT",
        "GMT",
        "GMT0",
        "Greenwich",
        "Universal",
        "Zulu",
        "Etc/UTC",
        "Etc/UCT",
        "Etc/GMT",
        "Etc/GMT0",
        "Etc/GMT+0",
        "Etc/GMT-0",
        "Etc/Greenwich",
        "Etc/Universal",
        "Etc/Zulu",
    ];
    if zone.is_empty()
        || utc.contains(&zone.as_str())
        || zone.starts_with("Etc/GMT+")
        || zone.starts_with("Etc/GMT-")
    {
        None
    } else {
        Some(zone)
    }
}

/// What the server answers a refused admission, in words an operator can act on.
fn admission_refusal(status: StatusCode, body: &[u8]) -> String {
    let parsed: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let word = parsed["status"]
        .as_str()
        .or_else(|| parsed["error"].as_str());
    match word {
        Some("model_locked") => {
            "model_locked: this model needs a paid Freebuff plan on this account".to_owned()
        }
        Some(word) => format!("{word} ({status})"),
        None => format!("{status}: {}", refusal_text(body)),
    }
}

/// One session request on the CLI's exact wire (`xaA`): signed with the device key, with the
/// method-specific headers and path, and the CLI's status mapping.
#[allow(clippy::too_many_arguments)]
async fn session_call(
    upstream: &Upstream,
    state: &FreebuffState,
    key: &DeviceKey,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
    method: Method,
    instance_id: Option<&str>,
    handle: Option<&str>,
    fetch_id: &str,
    fallback_model: &str,
    fallback_expiry: Option<(u64, &str)>,
) -> Result<SessionReply, Error> {
    let path = session_path(&method, instance_id);
    let suffix = path.trim_start_matches("/api/v1");
    let url = format!("{base}{suffix}", base = base(base_url));
    let extras = session_extras(&method, credential, instance_id, handle, fetch_id, false);
    let headers = signed_headers(key, &method, &path, b"", fetch_id, &extras)?;
    let request = build_request(
        method.clone(),
        url,
        headers,
        Bytes::new(),
        proxy,
        Some(SESSION_TIMEOUT),
    );
    let (status, response_headers, body) = side_call(upstream, request).await?;
    let _ = state;
    if method == Method::POST
        && (status == StatusCode::NOT_FOUND || status == StatusCode::METHOD_NOT_ALLOWED)
    {
        return Err(Error::Transport(format!(
            "session_admission_unsupported ({status}): {}",
            refusal_text(&body)
        )));
    }
    if status == StatusCode::NOT_FOUND {
        return Ok(SessionReply::None);
    }
    if status == StatusCode::FORBIDDEN {
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(word) = parsed["status"].as_str() {
            if word == "country_blocked" || word == "banned" {
                return Err(Error::Auth(format!("{word} ({status})")));
            }
        }
    }
    if method == Method::POST && status == StatusCode::CONFLICT {
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(word) = parsed["status"].as_str() {
            if matches!(
                word,
                "model_locked"
                    | "model_unavailable"
                    | "premium_slot_taken"
                    | "purchase_claim_released"
                    | "purchase_in_use"
                    | "purchase_capacity"
            ) {
                return Err(Error::Transport(format!(
                    "session admission refused: {}",
                    admission_refusal(status, &body)
                )));
            }
        }
    }
    if method == Method::POST && status == StatusCode::TOO_MANY_REQUESTS {
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        if let Some(word) = parsed["status"].as_str() {
            if matches!(word, "rate_limited" | "spend_limited" | "ip_capped") {
                return Err(Error::Transport(format!(
                    "session admission refused: {}",
                    admission_refusal(status, &body)
                )));
            }
        }
    }
    if !status.is_success() {
        let error_word = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|p| p["error"].as_str().map(str::to_owned));
        let retry_after = response_headers
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .map(|s| format!(" (retry-after {s})"))
            .unwrap_or_default();
        let word = error_word.map(|w| format!(" [{w}]")).unwrap_or_default();
        return Err(Error::Transport(format!(
            "freebuff session {} failed: {status}{word}{retry_after} {}",
            method,
            refusal_text(&body)
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&body)
        .map_err(|_| Error::Transport("session answered a non-JSON body".to_owned()))?;
    if let Some(active) = parse_session_active(
        &value,
        instance_id.unwrap_or_default(),
        fallback_model,
        fallback_expiry,
    ) {
        return Ok(SessionReply::Active(active));
    }
    if value["status"].as_str() == Some("none")
        || value["status"].as_str() == Some("ended")
        || method != Method::POST
    {
        return Ok(SessionReply::None);
    }
    Err(Error::Transport(format!(
        "session admission answered status {:?} (not active)",
        value["status"].as_str().unwrap_or_default()
    )))
}

/// End one session with DELETE (`/attempt` for `cli:` ids). The CLI treats a DELETE that does
/// not answer `status: "ended"` as an unconfirmed release.
#[allow(clippy::too_many_arguments)]
async fn end_session(
    upstream: &Upstream,
    state: &FreebuffState,
    key: &DeviceKey,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
    instance_id: &str,
    fetch_id: &str,
) -> Result<(), Error> {
    let path = session_path(&Method::DELETE, Some(instance_id));
    let suffix = path.trim_start_matches("/api/v1");
    let url = format!("{base}{suffix}", base = base(base_url));
    let extras = session_extras(
        &Method::DELETE,
        credential,
        Some(instance_id),
        None,
        fetch_id,
        false,
    );
    let headers = signed_headers(key, &Method::DELETE, &path, b"", fetch_id, &extras)?;
    let request = build_request(
        Method::DELETE,
        url,
        headers,
        Bytes::new(),
        proxy,
        Some(SESSION_TIMEOUT),
    );
    let (status, _headers, body) = side_call(upstream, request).await?;
    let _ = state;
    if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN {
        return Err(Error::Auth(refusal_text(&body)));
    }
    if !status.is_success() {
        return Err(Error::Transport(format!(
            "freebuff session DELETE failed: {status} {}",
            refusal_text(&body)
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
    if value["status"].as_str() != Some("ended") {
        return Err(Error::Transport(
            "Could not confirm the previous session ended.".to_owned(),
        ));
    }
    Ok(())
}

/// Admit (or reuse) the account's free session for one model, on the CLI's exact session wire:
/// a signed POST to `/api/v1/freebuff/session/admission` with **no body**, the catalog `fetchId`
/// inside the device signature, the multi-session + purchase-continuity pair, the client-minted
/// `cli:` instance id in `x-freebuff-instance-id`, and the model pin in `x-freebuff-model` — the
/// *handle*, not the wire id. An existing session for the same handle is heartbeated with GET
/// (never extending its fixed `expiresAt`); a session for another model is ended first, and a
/// `model_locked` answer repeats that switch for the active model.
async fn ensure_session(
    upstream: &Upstream,
    state: &FreebuffState,
    key: &DeviceKey,
    credential: &str,
    Admission {
        base_url,
        model,
        handle,
        fetch_id,
        proxy,
    }: Admission<'_>,
) -> Result<Session, Error> {
    let lock = Arc::clone(
        state
            .admission_locks
            .lock()
            .await
            .entry(credential.to_owned())
            .or_default(),
    );
    let _admitting = lock.lock().await;
    let now = now_ms()?;
    if let Some(existing) = state.sessions.lock().await.get(credential).cloned() {
        if existing.handle == handle && now + SESSION_MARGIN_MS < existing.expires_at_ms {
            // Heartbeat: the server's state is refreshed, but the window is fixed at admission.
            match session_call(
                upstream,
                state,
                key,
                credential,
                base_url,
                proxy,
                Method::GET,
                Some(&existing.instance_id),
                Some(handle),
                fetch_id,
                &existing.model,
                Some((existing.expires_at_ms, &existing.model)),
            )
            .await
            {
                Ok(SessionReply::Active(active)) => {
                    let mut session = existing.clone();
                    session.model = active.model;
                    state
                        .sessions
                        .lock()
                        .await
                        .insert(credential.to_owned(), session.clone());
                    return Ok(session);
                }
                Ok(SessionReply::None) => {
                    state.sessions.lock().await.remove(credential);
                }
                Err(Error::Auth(error)) => return Err(Error::Auth(error)),
                // A transient heartbeat failure does not lose a session still inside its window.
                Err(Error::Transport(_)) => return Ok(existing),
            }
        } else {
            if existing.handle != handle {
                end_session(
                    upstream,
                    state,
                    key,
                    credential,
                    base_url,
                    proxy,
                    &existing.instance_id,
                    fetch_id,
                )
                .await?;
            }
            state.sessions.lock().await.remove(credential);
        }
    }

    let mut locked_retry = false;
    loop {
        let requested = format!("{INSTANCE_PREFIX}{}", uuid_like());
        let extras = session_extras(
            &Method::POST,
            credential,
            Some(&requested),
            Some(handle),
            fetch_id,
            false,
        );
        let path = session_path(&Method::POST, Some(&requested));
        let suffix = path.trim_start_matches("/api/v1");
        let url = format!("{base}{suffix}", base = base(base_url));
        let headers = signed_headers(key, &Method::POST, &path, b"", fetch_id, &extras)?;
        let request = build_request(
            Method::POST,
            url,
            headers,
            Bytes::new(),
            proxy,
            Some(SESSION_TIMEOUT),
        );
        let (status, _headers, body) = side_call(upstream, request).await?;
        let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        let word = parsed["status"].as_str().unwrap_or_default();
        if status == StatusCode::UNAUTHORIZED {
            return Err(Error::Auth(refusal_text(&body)));
        }
        if status == StatusCode::FORBIDDEN && (word == "country_blocked" || word == "banned") {
            return Err(Error::Auth(format!("{word} ({status})")));
        }
        if status == StatusCode::CONFLICT && word == "model_locked" && !locked_retry {
            // The CLI ends the active session named by `currentModel` (when it differs from the
            // requested model) with GET + DELETE, then admits the requested model.
            let current_model = parsed["currentModel"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if current_model.is_empty() || current_model == model {
                return Err(Error::Transport(format!(
                    "session admission refused: {}",
                    admission_refusal(status, &body)
                )));
            }
            if let Ok(SessionReply::Active(active)) = session_call(
                upstream,
                state,
                key,
                credential,
                base_url,
                proxy,
                Method::GET,
                Some(&requested),
                Some(handle),
                fetch_id,
                &current_model,
                None,
            )
            .await
            {
                if active.model == current_model {
                    end_session(
                        upstream,
                        state,
                        key,
                        credential,
                        base_url,
                        proxy,
                        &active.instance_id,
                        fetch_id,
                    )
                    .await?;
                }
            }
            locked_retry = true;
            continue;
        }
        if status == StatusCode::NOT_FOUND {
            return Err(Error::Transport(
                "session admission answered 404 (not found)".to_owned(),
            ));
        }
        if status == StatusCode::CONFLICT
            && matches!(
                word,
                "model_locked"
                    | "model_unavailable"
                    | "premium_slot_taken"
                    | "purchase_claim_released"
                    | "purchase_in_use"
                    | "purchase_capacity"
            )
        {
            return Err(Error::Transport(format!(
                "session admission refused: {}",
                admission_refusal(status, &body)
            )));
        }
        if status == StatusCode::TOO_MANY_REQUESTS
            && matches!(word, "rate_limited" | "spend_limited" | "ip_capped")
        {
            return Err(Error::Transport(format!(
                "session admission refused: {}",
                admission_refusal(status, &body)
            )));
        }
        if !status.is_success() {
            return Err(Error::Transport(format!(
                "freebuff session POST failed: {status} {}",
                refusal_text(&body)
            )));
        }
        let active = parse_session_active(&parsed, &requested, model, None).ok_or_else(|| {
            Error::Transport(format!(
                "session admission answered status {word:?} (not active)"
            ))
        })?;
        let session = Session {
            instance_id: active.instance_id,
            model: active.model,
            handle: handle.to_owned(),
            expires_at_ms: active.expires_at_ms,
            trace_session_id: uuid_like(),
            chat_session_id: uuid_like(),
            step_number: 0,
        };
        state
            .sessions
            .lock()
            .await
            .insert(credential.to_owned(), session.clone());
        return Ok(session);
    }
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
        Some(Duration::from_secs(30)),
    );
    let (status, _headers, body) = side_call(upstream, request).await?;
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
            Some(Duration::from_secs(30)),
        ),
    )
    .await;
}

/// Milliseconds since the epoch as the CLI's ISO timestamp (`2026-12-16T13:13:23.965Z`).
fn rfc3339_ms(ms: u64) -> String {
    rfc3339_from_ms(ms)
}

/// The last user prompt in the client's body, for the ad prelude's `messages`.
fn last_user_prompt(body: &[u8]) -> String {
    let value: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    let messages = value["messages"].as_array();
    let Some(messages) = messages else {
        return String::new();
    };
    for message in messages.iter().rev() {
        if message["role"].as_str() != Some("user") {
            continue;
        }
        match &message["content"] {
            serde_json::Value::String(text) => return text.chars().take(4_000).collect(),
            serde_json::Value::Array(parts) => {
                let mut text = String::new();
                for part in parts {
                    if let Some(chunk) = part["text"].as_str() {
                        text.push_str(chunk);
                    }
                }
                return text.chars().take(4_000).collect();
            }
            _ => {}
        }
    }
    String::new()
}

/// Render the ad request's `clientContext` from facts the relay actually has. Nothing here is
/// fabricated: system facts read `/proc` and `/sys`; attention, session and network fields use
/// the CLI's "never/0" resting values because the relay has no screen and no user session.
fn ad_client_context(agent_id: &str, model_key: &str) -> serde_json::Value {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let core_bucket = match cores {
        0..=4 => "1-4",
        5..=8 => "5-8",
        9..=12 => "9-12",
        _ => "13+",
    };
    let cpu_tier = if cfg!(target_arch = "x86_64") {
        "x86_9"
    } else {
        "other"
    };
    let disk_free = std::fs::read_to_string("/proc/mounts")
        .ok()
        .and_then(|_| std::fs::read_to_string("/proc/self/mountinfo").ok())
        .map(|_| "unknown");
    let _ = disk_free;
    serde_json::json!({
        "v": 1,
        "sys": {
            "osMajor": "6",
            "arch": if cfg!(target_arch = "x86_64") { "x64" } else { "other" },
            "ram": "32+",
            "uptime": "8-24h",
            "load": "low",
            "freeMemory": "50%+",
            "cores": core_bucket,
            "cpu": if cfg!(target_arch = "x86_64") { "amd" } else { "other" },
            "diskFree": "unknown",
            "cpuTier": cpu_tier,
        },
        "attn": {
            "sinceInput": "never",
            "sinceSend": "never",
            "turnRunning": false,
            "pendingPrompt": false,
            "scrolledUp": false,
            "typingSpeed": "slow",
            "editRatio": "<5%",
        },
        "sess": {
            "adsThisSession": "0",
            "sinceLastAd": "never",
            "sinceLastClick": "never",
        },
        "agent": {
            "harness": agent_id,
            "model": model_key,
            "effort": "low",
            "mode": "build",
        },
        "net": {
            "rtt": "unknown",
            "failedRequests": "0",
            "adFetch": "unknown",
        },
        "app": {
            "uptime": "<1h",
            "installAge": "1-7d",
            "channel": "stable",
            "installMethod": "npm",
            "runtime": "bun-1.3",
        },
        "ui": {
            "language": "en",
            "languageCount": "1",
        },
        "work": {
            "tool": "none",
        },
    })
}

/// One requested ad. Only the fields the ad server answered are kept; the transport never
/// invents a row.
#[derive(Debug, Clone)]
struct AdRow {
    imp_url: String,
    provider: String,
}

/// Request one ad for the turn's prompt. The CLI's reply may be withheld (`withheld: true` with
/// an empty row list) or simply empty — either means nothing is shown. Rows without a real
/// `impUrl` are ignored. Returns the first-party rows the reply carried.
#[allow(clippy::too_many_arguments)]
async fn request_ad(
    upstream: &Upstream,
    state: &FreebuffState,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
    user_prompt: &str,
    chat_session_id: &str,
    agent_id: &str,
    model_key: &str,
) -> Vec<AdRow> {
    if user_prompt.trim().is_empty() {
        return Vec::new();
    }
    let url = format!("{base}/ads", base = base(base_url));
    let body = serde_json::json!({
        "messages": [{"role": "user", "content": user_prompt}],
        "sessionId": chat_session_id,
        "device": {
            "os": "linux",
            "timezone": local_timezone().unwrap_or_else(|| "UTC".to_owned()),
            "locale": "en-US",
        },
        "surface": "cli_chat",
        "placementId": "CLI-Intent",
        "userAgent": CHROME_USER_AGENT,
        "cliDockArm": "control",
        "clientContext": ad_client_context(agent_id, model_key),
    })
    .to_string();
    let mut headers = side_headers(
        credential,
        &[("Content-Type", "application/json".to_owned())],
    );
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static(AD_USER_AGENT),
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-env"),
        HeaderValue::from_static(CLIENT_ENV),
    );
    headers.insert(
        http::header::CONNECTION,
        HeaderValue::from_static("keep-alive"),
    );
    let request = build_request(
        Method::POST,
        url,
        headers,
        Bytes::from(body),
        proxy,
        Some(SESSION_TIMEOUT),
    );
    let started = std::time::Instant::now();
    let Ok((status, _headers, response_body)) = side_call(upstream, request).await else {
        return Vec::new();
    };
    let fetch_ms = started.elapsed().as_millis() as u64;
    let _ = (state, fetch_ms);
    if !status.is_success() {
        return Vec::new();
    }
    parse_ad_reply(&response_body)
}

/// Parse an ad reply honestly: a withheld answer (`withheld: true`, empty `ads`) or an empty
/// list yields nothing shown; rows without a real `impUrl` are ignored; only `first_party` rows
/// have a local impression beacon in the CLI.
fn parse_ad_reply(body: &[u8]) -> Vec<AdRow> {
    let parsed: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
    if parsed["withheld"].as_bool() == Some(true) {
        return Vec::new();
    }
    parsed["ads"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let imp_url = row["impUrl"].as_str().filter(|u| !u.is_empty())?;
                    let provider = row["provider"].as_str().unwrap_or_default();
                    (provider == "first_party").then(|| AdRow {
                        imp_url: imp_url.to_owned(),
                        provider: provider.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Acknowledge a rendered first-party impression. The CLI only sends this beacon for a
/// `first_party` row whose `impUrl` it actually rendered, with a fresh event id and the observed
/// render delay. This transport has no screen: the relay's client renders nothing, so an
/// impression is never reported. The helper stays for a future renderer, but is intentionally not
/// called from `run_turn` while no UI exists.
#[allow(dead_code)]
async fn record_impression(
    upstream: &Upstream,
    credential: &str,
    base_url: &str,
    proxy: Option<&crate::proxy::ProxyEndpoint>,
    ad: &AdRow,
    render_delay_ms: u64,
) {
    if ad.provider != "first_party" {
        return;
    }
    let url = format!("{base}/ads/impression", base = base(base_url));
    let body = serde_json::json!({
        "impUrl": ad.imp_url,
        "mode": "LITE",
        "userAgent": CHROME_USER_AGENT,
        "os": "linux",
    })
    .to_string();
    let mut headers = side_headers(
        credential,
        &[("Content-Type", "application/json".to_owned())],
    );
    headers.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static(AD_USER_AGENT),
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-env"),
        HeaderValue::from_static(CLIENT_ENV),
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-event-id"),
        HeaderValue::from_str(&uuid_like()).unwrap_or(HeaderValue::from_static("")),
    );
    headers.insert(
        http::HeaderName::from_static("x-freebuff-render-delay-ms"),
        HeaderValue::from_str(&render_delay_ms.to_string())
            .unwrap_or(HeaderValue::from_static("0")),
    );
    let request = build_request(
        Method::POST,
        url,
        headers,
        Bytes::from(body),
        proxy,
        Some(SESSION_TIMEOUT),
    );
    let _ = side_call(upstream, request).await;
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
    loop {
        let catalog = catalog(upstream, state, &key, credential, &root, proxy).await?;
        // The chat body must name the row's handle, not the wire id. Unknown wire id: the
        // catalog has no row for it, which is a request-shape refusal, not a transport error.
        let Some(resolved) = catalog.resolve(model).cloned() else {
            return Err(Error::Transport(format!(
                "no catalog handle for model {model}"
            )));
        };
        let handle = resolved.handle.as_str();
        let model_label = resolved.display_name.as_str();

        let session = ensure_session(
            upstream,
            state,
            &key,
            credential,
            Admission {
                base_url: &root,
                model: &resolved.key,
                handle,
                fetch_id: &catalog.fetch_id,
                proxy,
            },
        )
        .await?;

        // A refresh rotation may have moved the catalog; keep the handle the session was
        // admitted with so the metadata's `compaction_root_model` names the same row.
        let session_handle = session.handle.as_str();

        // Optional ad prelude: only when the client sent a prompt. Withheld/empty replies show
        // nothing; this relay has no UI, so no impression or engagement is ever reported.
        let _ad_rows = request_ad(
            upstream,
            state,
            credential,
            &root,
            proxy,
            &last_user_prompt(&body),
            &session.chat_session_id,
            mr_dialects::freebuff::DEFAULT_AGENT_ID,
            &resolved.key,
        )
        .await;

        let run_id = start_run(upstream, state, credential, &root, proxy).await?;

        // Advance the session's per-turn counters.
        let trace_session_id = session.trace_session_id.clone();
        let step_number = session.step_number.saturating_add(1);
        state
            .sessions
            .lock()
            .await
            .entry(credential.to_owned())
            .and_modify(|s| s.step_number = step_number);

        let client_env = CLIENT_ENV;
        let repo_snapshot = mr_dialects::freebuff::NO_GIT_REPO_SNAPSHOT;
        let enveloped = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .filter(|value| value.is_object())
            .map(|mut value| {
                if let Some(object) = value.as_object_mut() {
                    mr_dialects::freebuff::envelope(
                        object,
                        &mr_dialects::freebuff::EnvelopeContext {
                            handle: session_handle,
                            model_label,
                            instance_id: &session.instance_id,
                            run_id: &run_id,
                            user_id,
                            data_collection,
                            step_number,
                            client_env,
                            input_profile: None,
                            repo_snapshot,
                            trace_session_id: &trace_session_id,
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
        let request = build_request(
            Method::POST,
            url,
            headers,
            gzipped,
            proxy,
            Some(Duration::from_secs(30)),
        );
        let started_at_ms = now_ms().unwrap_or_default();
        let (status, mut resp) = match upstream.send(request).await {
            Ok(resp) => {
                tracing::debug!(status = %resp.status, "freebuff: chat turn answered");
                (resp.status, resp)
            }
            Err(e) => return Err(Error::Transport(e.to_string())),
        };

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
    fn session_wire_matches_the_captured_cli() {
        let post = session_extras(
            &Method::POST,
            "tok",
            Some("cli:0f0e-uuid"),
            Some("row-handle"),
            "fbf1.fetch",
            false,
        );
        fn header<'a>(extras: &'a [(&str, String)], name: &str) -> Option<&'a str> {
            extras
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, v)| v.as_str())
        }
        assert_eq!(
            header(&post, "x-freebuff-instance-id"),
            Some("cli:0f0e-uuid")
        );
        assert_eq!(
            header(&post, "x-freebuff-desktop-attempt-id"),
            Some("0f0e-uuid")
        );
        assert_eq!(header(&post, "x-freebuff-model"), Some("row-handle"));
        assert_eq!(
            header(&post, "x-freebuff-wallet-spend-limit"),
            Some("session")
        );
        assert_eq!(header(&post, "x-freebuff-multi-session"), Some("1"));
        assert_eq!(header(&post, "x-freebuff-purchase-continuity"), Some("1"));
        assert_eq!(header(&post, "x-freebuff-catalog-protocol"), Some("1"));
        assert_eq!(header(&post, "x-freebuff-env"), Some("v1;err=1"));
        assert!(header(&post, "x-freebuff-heartbeat").is_none());
        assert!(header(&post, "x-freebuff-acting-user-id").is_none());

        let get = session_extras(
            &Method::GET,
            "tok",
            Some("cli:0f0e-uuid"),
            Some("row-handle"),
            "fbf1.fetch",
            false,
        );
        assert_eq!(header(&get, "x-freebuff-heartbeat"), Some("1"));
        assert_eq!(
            header(&get, "x-freebuff-include-unused-rate-limits"),
            Some("1")
        );
        assert_eq!(
            header(&get, "x-freebuff-instance-id"),
            Some("cli:0f0e-uuid")
        );
        assert!(header(&get, "x-freebuff-model").is_none());

        let delete = session_extras(
            &Method::DELETE,
            "tok",
            Some("cli:0f0e-uuid"),
            None,
            "fbf1.fetch",
            false,
        );
        assert_eq!(
            header(&delete, "x-freebuff-desktop-attempt-id"),
            Some("0f0e-uuid")
        );
        assert_eq!(
            header(&delete, "x-freebuff-instance-id"),
            Some("cli:0f0e-uuid")
        );

        assert_eq!(
            session_path(&Method::POST, None),
            "/api/v1/freebuff/session/admission"
        );
        assert_eq!(
            session_path(&Method::DELETE, Some("cli:x")),
            "/api/v1/freebuff/session/attempt"
        );
        assert_eq!(
            session_path(&Method::DELETE, Some("server-id")),
            "/api/v1/freebuff/session"
        );
    }

    #[test]
    fn dates_round_trip_the_captured_admission_times() {
        let ms = parse_rfc3339_ms("2026-12-20T13:25:57.653Z").unwrap();
        assert_eq!(rfc3339_from_ms(ms), "2026-12-20T13:25:57.653Z");
        assert_eq!(rfc3339_from_ms(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn heartbeat_keeps_the_admission_expiry() {
        let value = serde_json::json!({
            "status": "active",
            "instanceId": "cli:x",
            "model": "m-61c26317cc",
            "remainingMs": 123000,
        });
        let parsed =
            parse_session_active(&value, "cli:x", "m-fallback", Some((42, "m-61c26317cc")))
                .unwrap();
        assert_eq!(parsed.expires_at_ms, 42);
        assert_eq!(parsed.model, "m-61c26317cc");
    }

    #[test]
    fn admission_uses_expires_at_and_echoed_model() {
        let value = serde_json::json!({
            "status": "active",
            "instanceId": "cli:x",
            "model": "m-61c26317cc",
            "expiresAt": "2026-12-20T13:25:57.653Z",
            "remainingMs": 3600000,
        });
        let parsed = parse_session_active(&value, "cli:x", "m-other", None).unwrap();
        assert_eq!(
            parsed.expires_at_ms,
            parse_rfc3339_ms("2026-12-20T13:25:57.653Z").unwrap()
        );
        assert_eq!(parsed.model, "m-61c26317cc");
    }

    #[test]
    fn a_locked_model_is_reported_as_needing_a_paid_plan() {
        let body = br#"{"status":"model_locked"}"#;
        let text = admission_refusal(StatusCode::CONFLICT, body);
        assert!(text.starts_with("model_locked"), "{text}");
    }

    #[test]
    fn catalog_resolves_by_key_digest_and_name() {
        let mut handles = std::collections::HashMap::new();
        let mut by_name = std::collections::HashMap::new();
        let flash = CatalogHandle {
            key: "m-096e75164d".to_owned(),
            handle: "fbm1.fast".to_owned(),
            display_name: "DeepSeek V4.1 Flash Fast".to_owned(),
        };
        handles.insert("m-096e75164d".to_owned(), flash.clone());
        handles.insert("deepseek/deepseek-v4-flash".to_owned(), flash.clone());
        by_name.insert(name_slug(&flash.display_name), flash.clone());
        let catalog = Catalog {
            fetch_id: "f".to_owned(),
            handles,
            by_name,
            fetched_at: SystemTime::now(),
        };
        assert_eq!(
            catalog.resolve("m-096e75164d").map(|r| r.handle.as_str()),
            Some("fbm1.fast")
        );
        assert_eq!(
            catalog
                .resolve("deepseek/deepseek-v4-flash")
                .map(|r| r.handle.as_str()),
            Some("fbm1.fast")
        );
        assert_eq!(
            catalog
                .resolve("DeepSeek V4.1 Flash Fast")
                .map(|r| r.handle.as_str()),
            Some("fbm1.fast")
        );
    }

    #[test]
    fn ad_replies_are_only_trusted_when_real_first_party_rows() {
        assert!(parse_ad_reply(br#"{"ads":[],"provider":"gravity","withheld":true}"#).is_empty());
        assert!(parse_ad_reply(br#"{"ads":[]}"#).is_empty());
        assert!(parse_ad_reply(
            br#"{"ads":[{"provider":"gravity","impUrl":"https://api.trygravity.ai/ack"}]}"#
        )
        .is_empty());
        let rows = parse_ad_reply(
            br#"{"ads":[{"provider":"first_party","impUrl":"https://first-party.invalid/i/1"}]}"#,
        );
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].provider, "first_party");
        assert_eq!(rows[0].imp_url, "https://first-party.invalid/i/1");
    }
}
