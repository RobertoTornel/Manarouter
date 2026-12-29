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

const CATALOG_TTL: Duration = Duration::from_secs(600);

const MAX_ERROR_BODY: usize = 4_096;

const SESSION_TIMEOUT: Duration = Duration::from_secs(20);

const SESSION_WINDOW_MS: u64 = 3_600_000;

const CHAT_USER_AGENT: &str =
    "ai-sdk/openai-compatible/0.0.0-test/codebuff ai-sdk/provider-utils/3.0.25 runtime/browser";

const BUN_USER_AGENT: &str = "Bun/1.3.14";

const AD_USER_AGENT: &str = "Freebuff-CLI/0.2.39";

const CHROME_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/151.0.0.0 Safari/537.36";

const CLIENT_VERSION: &str = "0.2.39";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("freebuff transport: {0}")]
    Transport(String),
    #[error("freebuff transport: credential refused: {0}")]
    Auth(String),
}

impl Error {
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

struct DeviceKey {
    key_id: String,
    key_pair: Ed25519KeyPair,
}

#[derive(Clone)]
struct CatalogHandle {
    key: String,
    handle: String,
    display_name: String,
}

#[derive(Clone)]
struct Catalog {
    fetch_id: String,
    handles: std::collections::HashMap<String, CatalogHandle>,
    by_name: std::collections::HashMap<String, CatalogHandle>,
    fetched_at: SystemTime,
}

impl Catalog {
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

#[derive(Default)]
pub struct FreebuffState {
    devices: Mutex<std::collections::HashMap<String, Arc<DeviceKey>>>,
    catalogs: Mutex<std::collections::HashMap<String, Catalog>>,
    sessions: Mutex<std::collections::HashMap<String, Session>>,
    admission_locks: Mutex<std::collections::HashMap<String, Arc<Mutex<()>>>>,
    user_ids: Mutex<std::collections::HashMap<String, String>>,
}

impl FreebuffState {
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
    pub fn shared() -> Arc<Self> {
        static SHARED: std::sync::OnceLock<Arc<FreebuffState>> = std::sync::OnceLock::new();
        Arc::clone(SHARED.get_or_init(|| Arc::new(Self::default())))
    }
}

async fn collect_bounded(resp: &mut UpstreamResponse, max: usize) -> Vec<u8> {
    match &mut resp.body {
        crate::upstream::Body::Complete(bytes) => bytes[..bytes.len().min(max)].to_vec(),
        crate::upstream::Body::Empty => Vec::new(),
        crate::upstream::Body::Streaming { .. } | crate::upstream::Body::Channel(_) => {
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

async fn side_call(
    upstream: &Upstream,
    request: UpstreamRequest,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), Error> {
    side_call_bounded(upstream, request, MAX_ERROR_BODY).await
}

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

fn side_headers(credential: &str, extra: &[(&str, String)]) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(4 + extra.len());
    if let Ok(value) = HeaderValue::from_str(&format!("Bearer {credential}")) {
        map.insert(http::header::AUTHORIZATION, value);
    }
    map.insert(
        http::header::USER_AGENT,
        HeaderValue::from_static(BUN_USER_AGENT),
    );
    map.insert(http::header::ACCEPT, HeaderValue::from_static("*/*"));
    for (name, value) in extra {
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
        trimmed.chars().take(300).collect()
    }
}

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

fn now_ms() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|_| Error::Transport("clock before the epoch".to_owned()))
}

fn signature_payload(method: &str, path: &str, ts: u64, body_sha: &str, fetch_id: &str) -> String {
    format!("freebuff-device-v1\n{method}\n{path}\n{ts}\n{body_sha}\n{fetch_id}")
}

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

fn device_key_path() -> std::path::PathBuf {
    mr_core::config::state_dir()
        .join("freebuff")
        .join("device-key.json")
}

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

fn device_scope(credential: &str, api_origin: &str) -> String {
    format!(
        "{} token:{}",
        api_origin.trim_end_matches('/'),
        &sha256_hex(credential.as_bytes())[..32]
    )
}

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
    let suffix = "/freebuff/models";
    let full_path = "/api/v1/freebuff/models";
    let url = format!("{base}{suffix}", base = base(base_url));
    let headers = signed_headers(
        key,
        &Method::GET,
        full_path,
        b"",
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
            continue;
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

#[derive(Clone)]
struct Session {
    instance_id: String,
    model: String,
    handle: String,
    expires_at_ms: u64,
    trace_session_id: String,
    chat_session_id: String,
    step_number: u32,
}

const SESSION_MARGIN_MS: u64 = 60_000;

struct Admission<'a> {
    base_url: &'a str,
    model: &'a str,
    handle: &'a str,
    fetch_id: &'a str,
    proxy: Option<&'a crate::proxy::ProxyEndpoint>,
}

const INSTANCE_PREFIX: &str = "cli:";

const CLIENT_ENV: &str = "v1;err=1";

#[derive(Debug)]
enum SessionReply {
    Active(SessionState),
    None,
}

#[derive(Clone, Debug)]
struct SessionState {
    instance_id: String,
    model: String,
    expires_at_ms: u64,
}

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

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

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

fn rfc3339_ms(ms: u64) -> String {
    rfc3339_from_ms(ms)
}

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

#[derive(Debug, Clone)]
struct AdRow {
    imp_url: String,
    provider: String,
}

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

pub struct Turn<'a> {
    pub upstream: &'a Upstream,
    pub state: &'a FreebuffState,
    pub credential: &'a str,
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

        let session_handle = session.handle.as_str();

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
