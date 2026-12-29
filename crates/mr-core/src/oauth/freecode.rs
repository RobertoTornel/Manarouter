use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use http::{HeaderMap, HeaderName, HeaderValue};
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair as _, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Map, Value};
use sha2::{Digest as _, Sha256};
use url::Url;
use uuid::Uuid;

use super::flow::{url_encode, Http, HttpReply, OAuthHttp};
use super::refresh::{oauth_failure, FailureClass};
use super::{
    expires_at_from_secs, header, oauth_error, AccountIdentity, DeviceAuthorization, DevicePoll,
    OAuthPlatform, Pkce, RedirectPorts, TokenSet,
};
use crate::error::{Error, Result};

const DEFAULT_AUTH: &str = "https://auth.freecode.sh";
const DEFAULT_API: &str = "https://api.freecode.sh";
const AUTHORIZE_PATH: &str = "/api/auth/oauth2/authorize";
const TOKEN_PATH: &str = "/api/auth/oauth2/token";
const DEVICE_PATH: &str = "/api/auth/device/code";
const SESSION_PATH: &str = "/api/auth/get-session";
const TIME_PATH: &str = "/api/auth/freecode/time";
const SIGN_OUT_PATH: &str = "/api/auth/sign-out";
const REVOKE_PATH: &str = "/api/auth/oauth2/revoke";
const FUNDED_MODELS_PATH: &str = "/api/workspace/funded-models";
const USAGE_PATH: &str = "/api/workspace/usage?view=today";

const CLIENT_ID: &str = "freecode-cli";
const SCOPE: &str = "openid profile email offline_access freecode:inference";
const GRANT_DEVICE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const RUNTIME_NODE_VERSION: &str = "v24.22.0";

const KEY_FIELD: &str = "freecode_dpop_key";
pub const INSTALLATION_FIELD: &str = "freecode_installation_id";

const INSTALLATION_HEADER: &str = "x-freecode-installation";
const MACHINE_IDENTITY_HEADER: &str = "x-freecode-machine-identity";
const SERVER_TIME_HEADER: &str = "x-freecode-server-time";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(60);
const TIME_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
const CLOCK_SKEW_DATE_THRESHOLD_MS: i64 = 2_000;
const MACHINE_IDENTITY_VERSION: u64 = 1;
const INSTALLATION_VERSION: u64 = 1;
const MAX_MAC_COMPONENTS: usize = 8;

const CHROMIUM_FETCH_HEADERS: [(&str, &str); 4] = [
    ("sec-fetch-site", "none"),
    ("sec-fetch-mode", "no-cors"),
    ("sec-fetch-dest", "empty"),
    ("accept-language", "en-US"),
];

pub const DEFAULT_RELEASE_VERSION: &str = "0.1.0-rc.2045";
pub const INFERENCE_USER_AGENT: &str = "opencode/latest/2.5.1/cli";
pub const DEVICE_LABEL_DESKTOP: &str = "Freecode desktop";
pub const SURFACE_HEADER: &str = "x-freecode-surface";
pub const SURFACE_DESKTOP: &str = "desktop";
pub const ATTENTION_HEADER: &str = "x-freecode-attention";
pub const ATTENTION_WATCHING: &str = "watching";
pub const DESKTOP_FUNDED_CATALOG_HEADER: &str = "x-freecode-desktop-funded-catalog";
pub const CONVERSATION_HEADER: &str = "x-freecode-conversation";
pub const CONVERSATION_CREATED_AT_HEADER: &str = "x-freecode-conversation-created-at";
pub const ACCOUNT_TURN_HEADER: &str = "x-freecode-account-turn";
pub const INFERENCE_PROGRESS_HEADER: &str = "x-freecode-inference-progress";
pub const RESUMABLE_HEADER: &str = "x-freecode-resumable";
pub const EMBER_FALLBACK_HEADER: &str = "x-freecode-ember-fallback-v1";
pub const EMBER_TURN_HEADER: &str = "x-freecode-ember-turn-id";
pub const UTILITY_MODEL_HEADER: &str = "x-freecode-utility-model-request";
pub const EMBER_MODEL: &str = "muse-ember";
pub const STRIP_LEGACY_PROVIDER_HEADERS: [&str; 2] =
    ["x-freecode-architecture", "x-freecode-timezone"];

pub const FINGERPRINT_HEADERS: [(&str, &str); 3] = [
    ("User-Agent", "FreeCode/0.1.0-rc.2045"),
    ("x-freecode-version", DEFAULT_RELEASE_VERSION),
    ("x-freecode-device-label", DEVICE_LABEL_DESKTOP),
];

#[derive(Debug, Clone, Copy, Default)]
pub struct Freecode;

fn origin_from_env(var: &str, default: &str) -> Result<String> {
    let raw = std::env::var(var).unwrap_or_else(|_| default.to_owned());
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed)
        .map_err(|_| oauth_error(format!("{var} is not a valid URL: {trimmed}")))?;
    if !matches!(parsed.scheme(), "http" | "https")
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return Err(oauth_error(format!("{var} must be a bare http(s) origin")));
    }
    Ok(trimmed.to_owned())
}

pub fn auth_origin() -> Result<String> {
    origin_from_env("FREECODE_AUTH_URL", DEFAULT_AUTH)
}

pub fn api_origin() -> Result<String> {
    origin_from_env("FREECODE_API_URL", DEFAULT_API)
}

fn release_version() -> String {
    std::env::var("FREECODE_RELEASE_VERSION")
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty() && v.len() <= 64 && v.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or_else(|| DEFAULT_RELEASE_VERSION.to_owned())
}

fn host_platform() -> &'static str {
    if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "windows") {
        "win32"
    } else {
        "unknown"
    }
}

fn host_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "arm",
        other => other,
    }
}

fn wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

struct ServerClock {
    sample: Mutex<Option<(Instant, i64)>>,
}

impl ServerClock {
    fn global() -> &'static Self {
        static CLOCK: OnceLock<ServerClock> = OnceLock::new();
        CLOCK.get_or_init(|| Self {
            sample: Mutex::new(None),
        })
    }

    fn now_ms(&self) -> i64 {
        let guard = self
            .sample
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match *guard {
            Some((at, epoch_ms)) => epoch_ms.saturating_add(at.elapsed().as_millis() as i64),
            None => wall_now_ms(),
        }
    }

    fn record(&self, epoch_ms: i64) {
        let mut guard = self
            .sample
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some((Instant::now(), epoch_ms));
    }

    fn observe_reply(&self, reply: &HttpReply) -> bool {
        if reply.redirected {
            return false;
        }
        if let Some(raw) = reply.header(SERVER_TIME_HEADER) {
            let trimmed = raw.trim();
            if trimmed.len() == 13 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(ms) = trimmed.parse::<i64>() {
                    self.record(ms);
                    return true;
                }
            }
        }
        if let Some(date) = reply.header("date") {
            if let Ok(parsed) = httpdate::parse_http_date(date) {
                if let Ok(dur) = parsed.duration_since(UNIX_EPOCH) {
                    let ms = dur.as_millis() as i64;
                    if (ms - self.now_ms()).abs() > CLOCK_SKEW_DATE_THRESHOLD_MS {
                        self.record(ms);
                        return true;
                    }
                }
            }
        }
        false
    }

    async fn sync(&self, http: &dyn OAuthHttp) {
        let Ok(auth) = auth_origin() else {
            return;
        };
        let url = format!("{auth}{TIME_PATH}");
        if let Ok(reply) = http.head_with_timeout(&url, &[], TIME_PROBE_TIMEOUT).await {
            if (200..300).contains(&reply.status) {
                self.observe_reply(&reply);
            }
        }
    }
}

pub fn mint_installation_id() -> String {
    let digest = Sha256::digest(Uuid::new_v4().to_string().as_bytes());
    let mut hex = String::with_capacity(3 + digest.len() * 2);
    hex.push_str("h1_");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn valid_installation_id(id: &str) -> bool {
    let Some(hex) = id.strip_prefix("h1_") else {
        return false;
    };
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn installation_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config")
        .join("freecode")
        .join("installation.json")
}

fn read_installation_id(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    if value.get("version").and_then(Value::as_u64) != Some(INSTALLATION_VERSION) {
        return None;
    }
    let id = value.get("installationId").and_then(Value::as_str)?;
    valid_installation_id(id).then(|| id.to_owned())
}

fn write_installation_id(path: &Path, id: &str) -> std::io::Result<()> {
    let Some(dir) = path.parent() else {
        return Err(std::io::Error::other("installation path has no directory"));
    };
    match fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(std::io::Error::other("unsafe installation directory"));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(dir)?;
        }
        Err(error) => return Err(error),
    }
    crate::config::restrict_directory(dir)
        .map_err(|error| std::io::Error::other(error.to_string()))?;
    let contents = serde_json::to_string(&json!({
        "version": INSTALLATION_VERSION,
        "installationId": id,
    }))
    .map_err(|error| std::io::Error::other(error.to_string()))?
        + "\n";
    let temporary = dir.join(format!(
        ".installation.json.{}.{}.tmp",
        std::process::id(),
        Uuid::new_v4()
    ));
    use std::io::Write as _;
    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?
    };
    #[cfg(not(unix))]
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temporary)?;
    let written = file
        .write_all(contents.as_bytes())
        .and_then(|_| file.sync_all());
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn host_installation_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        let path = installation_path();
        if let Some(existing) = read_installation_id(&path) {
            return existing;
        }
        let fresh = mint_installation_id();
        let _ = write_installation_id(&path, &fresh);
        fresh
    })
    .as_str()
}

fn installation_id_for(tokens: &TokenSet) -> &str {
    tokens
        .extra
        .get(INSTALLATION_FIELD)
        .and_then(Value::as_str)
        .filter(|id| valid_installation_id(id))
        .unwrap_or_else(|| host_installation_id())
}

fn mint_session_id() -> String {
    let inverted_ms = (!wall_now_ms().max(0) as u64) & 0x0000_FFFF_FFFF_FFFF;
    let rand = Uuid::new_v4().simple().to_string();
    format!("ses_{inverted_ms:012x}{}", &rand[..14])
}

fn normalize_conversation_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with("ses_") && valid_token_id(trimmed, 101) {
        return trimmed.to_owned();
    }
    let digest = Sha256::digest(trimmed.as_bytes());
    let mut out = String::with_capacity(30);
    out.push_str("ses_");
    for byte in &digest[..13] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn valid_token_id(value: &str, max_len: usize) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    value.len() <= max_len
        && first.is_ascii_alphanumeric()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DpopKey {
    x: String,
    y: String,
    d: String,
}

fn decode_scalar(raw: &str) -> Result<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.trim().trim_end_matches('='))
        .map_err(|_| oauth_error("Freecode DPoP key scalar is not valid base64url"))?;
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(oauth_error("Freecode DPoP key scalar has invalid length"));
    }
    let mut out = [0u8; 32];
    out[32 - bytes.len()..].copy_from_slice(&bytes);
    Ok(out)
}

impl DpopKey {
    fn generate() -> Result<Self> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| oauth_error("could not generate Freecode DPoP key"))?;
        Self::from_pkcs8_bytes(pkcs8.as_ref())
    }

    fn from_jwk_value(value: &Value) -> Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| oauth_error("Freecode DPoP key JWK is not an object"))?;
        let mut fields = [""; 5];
        for (slot, key) in fields.iter_mut().zip(["kty", "crv", "x", "y", "d"]) {
            *slot = object
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| oauth_error("Freecode DPoP key JWK is missing required fields"))?
                .trim();
        }
        let [kty, crv, x, y, d] = fields;
        if kty != "EC" || crv != "P-256" {
            return Err(oauth_error("Freecode DPoP key JWK is not EC P-256"));
        }
        let candidate = Self {
            x: x.to_owned(),
            y: y.to_owned(),
            d: d.to_owned(),
        };
        candidate.keypair()?;
        Ok(candidate)
    }

    fn from_pkcs8_encoded(encoded: &str) -> Result<Self> {
        let trimmed = encoded.trim();
        let bytes = URL_SAFE_NO_PAD
            .decode(trimmed.trim_end_matches('='))
            .map_err(|_| oauth_error("Freecode DPoP key is not valid base64url"))?;
        Self::from_pkcs8_bytes(&bytes)
    }

    fn from_token_set(tokens: &TokenSet) -> Result<Self> {
        match tokens.extra.get(KEY_FIELD) {
            Some(Value::String(encoded)) => Self::from_pkcs8_encoded(encoded),
            Some(value) => Self::from_jwk_value(value),
            None => Err(oauth_error(
                "Freecode credential is missing its DPoP private key",
            )),
        }
    }

    fn from_pkcs8_bytes(bytes: &[u8]) -> Result<Self> {
        const PRIVATE_OFFSET: usize = 0x24;
        const PRIVATE_LEN: usize = 32;
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, bytes, &rng)
            .map_err(|_| oauth_error("Freecode DPoP key is not valid PKCS#8 P-256"))?;
        let public = pair.public_key().as_ref();
        if public.len() != 65 || public[0] != 0x04 || bytes.len() < PRIVATE_OFFSET + PRIVATE_LEN {
            return Err(oauth_error(
                "Freecode DPoP public key is not an uncompressed P-256 point",
            ));
        }
        let candidate = Self {
            x: URL_SAFE_NO_PAD.encode(&public[1..33]),
            y: URL_SAFE_NO_PAD.encode(&public[33..65]),
            d: URL_SAFE_NO_PAD.encode(&bytes[PRIVATE_OFFSET..PRIVATE_OFFSET + PRIVATE_LEN]),
        };
        candidate.keypair()?;
        Ok(candidate)
    }

    fn to_jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x,
            "y": self.y,
            "d": self.d,
            "key_ops": ["sign"],
            "ext": true,
        })
    }

    fn keypair(&self) -> Result<EcdsaKeyPair> {
        let d = decode_scalar(&self.d)?;
        let x = decode_scalar(&self.x)?;
        let y = decode_scalar(&self.y)?;
        let mut public = [0u8; 65];
        public[0] = 0x04;
        public[1..33].copy_from_slice(&x);
        public[33..65].copy_from_slice(&y);
        EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_FIXED_SIGNING,
            &d,
            &public,
            &SystemRandom::new(),
        )
        .map_err(|_| oauth_error("Freecode DPoP key is not a valid P-256 keypair"))
    }

    fn proof(&self, method: &str, url: &str, access_token: Option<&str>) -> Result<String> {
        let htu = normalize_htu(url)?;
        let pair = self.keypair()?;
        let header_json = json!({
            "typ": "dpop+jwt",
            "alg": "ES256",
            "jwk": {
                "kty": "EC",
                "crv": "P-256",
                "x": self.x,
                "y": self.y,
            },
        });
        let mut payload = Map::new();
        payload.insert("htm".into(), Value::String(method.to_ascii_uppercase()));
        payload.insert("htu".into(), Value::String(htu));
        payload.insert(
            "iat".into(),
            Value::Number((ServerClock::global().now_ms().div_euclid(1_000)).into()),
        );
        payload.insert("jti".into(), Value::String(Uuid::new_v4().to_string()));
        if let Some(token) = access_token {
            let ath = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
            payload.insert("ath".into(), Value::String(ath));
        }
        let encoded_header = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&header_json)
                .map_err(|e| oauth_error(format!("DPoP header encode failed: {e}")))?,
        );
        let encoded_payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&Value::Object(payload))
                .map_err(|e| oauth_error(format!("DPoP payload encode failed: {e}")))?,
        );
        let signing_input = format!("{encoded_header}.{encoded_payload}");
        let rng = SystemRandom::new();
        let signature = pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| oauth_error("DPoP signature failed"))?;
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature.as_ref())
        ))
    }
}

struct FlowSecret {
    key: DpopKey,
    installation: String,
}

impl FlowSecret {
    fn new() -> Result<Self> {
        Ok(Self {
            key: DpopKey::generate()?,
            installation: mint_installation_id(),
        })
    }

    fn encode(&self) -> Result<String> {
        serde_json::to_string(&json!({
            "key": self.key.to_jwk(),
            "installation": self.installation,
        }))
        .map_err(|e| oauth_error(format!("Freecode flow secret encode failed: {e}")))
    }

    fn decode(raw: &str) -> Result<Self> {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            if let Some(key_val) = value.get("key") {
                let key = DpopKey::from_jwk_value(key_val)?;
                let installation = value
                    .get("installation")
                    .and_then(Value::as_str)
                    .filter(|id| valid_installation_id(id))
                    .map(str::to_owned)
                    .unwrap_or_else(mint_installation_id);
                return Ok(Self { key, installation });
            }
        }
        Ok(Self {
            key: DpopKey::from_pkcs8_encoded(raw)?,
            installation: mint_installation_id(),
        })
    }
}

fn normalize_htu(raw: &str) -> Result<String> {
    let mut parsed =
        Url::parse(raw).map_err(|_| oauth_error(format!("invalid Freecode URL: {raw}")))?;
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed.to_string())
}

fn sha256_b64url(input: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

fn clean_hardware_field(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return String::new();
    }
    let lower = collapsed.to_ascii_lowercase();
    let placeholder = matches!(
        lower.as_str(),
        "unknown"
            | "none"
            | "null"
            | "default string"
            | "to be filled by o.e.m."
            | "to be filled by o.e.m"
            | "not specified"
            | "not applicable"
            | "n/a"
            | "system serial number"
            | "system product name"
    ) || lower.bytes().all(|b| b == b'0');
    if placeholder {
        String::new()
    } else {
        collapsed
    }
}

fn clean_hardware_uuid(raw: &str) -> String {
    let cleaned = clean_hardware_field(raw);
    if cleaned.is_empty() {
        return String::new();
    }
    let hex: String = cleaned
        .bytes()
        .filter(|b| *b != b'-')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if hex.len() == 32 && hex.as_bytes().chunks_exact(2).all(|c| c == &hex.as_bytes()[..2]) {
        return String::new();
    }
    if matches!(
        hex.as_str(),
        "03000200040005000006000700080009"
            | "00020003000400050006000700080009"
            | "123456781234567890abcddeefaabbcc"
    ) {
        return String::new();
    }
    cleaned
}

fn valid_mac(mac: &str) -> bool {
    let bytes = mac.as_bytes();
    if bytes.len() != 17 || mac == "00:00:00:00:00:00" {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, b)| {
        if idx % 3 == 2 {
            *b == b':'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

fn cpu_manufacturer_from_brand(brand: &str) -> &'static str {
    let lower = brand.to_ascii_lowercase();
    if lower.contains("apple") {
        "Apple Inc."
    } else if lower.contains("intel") {
        "Intel"
    } else if lower.contains("amd") {
        "AMD"
    } else {
        ""
    }
}

fn memory_bucket_gib(total_bytes: u64) -> u64 {
    let gib = (total_bytes as f64) / ((1u64 << 30) as f64);
    let clamped = gib.max(1.0);
    let power = clamped.log2().round().max(0.0) as u32;
    1u64.checked_shl(power).unwrap_or(u64::MAX).max(1)
}

fn read_first_trimmed(paths: &[&str]) -> String {
    for path in paths {
        if let Ok(text) = fs::read_to_string(path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    String::new()
}

fn os_release_pretty_name(raw: &str) -> String {
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
            return rest.trim().trim_matches(|c| c == '"' || c == '\'').to_owned();
        }
    }
    String::new()
}

fn host_cpu_info() -> (String, usize) {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let Ok(cpuinfo) = fs::read_to_string("/proc/cpuinfo") else {
        return (String::new(), logical);
    };
    let mut brand = String::new();
    for line in cpuinfo.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if key.trim() == "model name" {
            brand = value.trim().to_owned();
            break;
        }
    }
    (brand, logical)
}

fn host_total_mem_bytes() -> u64 {
    let Ok(meminfo) = fs::read_to_string("/proc/meminfo") else {
        return 0;
    };
    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let kb = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse::<u64>().ok())
                .unwrap_or(0);
            return kb.saturating_mul(1024);
        }
    }
    0
}

fn host_network() -> (Vec<String>, u64) {
    let Ok(entries) = fs::read_dir("/sys/class/net") else {
        return (Vec::new(), 0);
    };
    let mut macs = BTreeSet::new();
    let mut interface_count = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let operstate = fs::read_to_string(path.join("operstate")).unwrap_or_default();
        if operstate.trim().eq_ignore_ascii_case("down") {
            continue;
        }
        interface_count = interface_count.saturating_add(1);
        let name = entry.file_name().to_string_lossy().into_owned();
        let flags = fs::read_to_string(path.join("flags"))
            .ok()
            .and_then(|raw| u64::from_str_radix(raw.trim().trim_start_matches("0x"), 16).ok())
            .unwrap_or(0);
        if name == "lo" || (flags & 0x8) != 0 {
            continue;
        }
        if let Ok(raw) = fs::read_to_string(path.join("address")) {
            let mac = raw.trim().to_ascii_lowercase();
            if valid_mac(&mac) {
                macs.insert(mac);
            }
        }
    }
    (macs.into_iter().collect(), interface_count)
}

fn host_hostname() -> String {
    read_first_trimmed(&["/etc/hostname", "/proc/sys/kernel/hostname"])
}

fn host_shell_name() -> String {
    let raw = std::env::var("SHELL")
        .or_else(|_| std::env::var("ComSpec"))
        .unwrap_or_default();
    Path::new(&raw)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned()
}

fn component_hash(name: &str, value: &str) -> Option<String> {
    if value.is_empty() || value == "{}" {
        return None;
    }
    Some(sha256_b64url(&format!(
        "freecode:machine-component:v{MACHINE_IDENTITY_VERSION}:{name}\0{value}"
    )))
}

fn compute_machine_identity() -> Option<String> {
    let machine_id = clean_hardware_field(&read_first_trimmed(&[
        "/etc/machine-id",
        "/var/lib/dbus/machine-id",
    ]));
    let manufacturer =
        clean_hardware_field(&read_first_trimmed(&["/sys/class/dmi/id/sys_vendor"]));
    let model = clean_hardware_field(&read_first_trimmed(&["/sys/class/dmi/id/product_name"]));
    let serial = clean_hardware_field(&read_first_trimmed(&["/sys/class/dmi/id/product_serial"]));
    let uuid = clean_hardware_uuid(&read_first_trimmed(&["/sys/class/dmi/id/product_uuid"]));
    let os_release = read_first_trimmed(&["/etc/os-release"]);
    let distro = clean_hardware_field(&os_release_pretty_name(&os_release));
    let (brand_raw, cores) = host_cpu_info();
    let physical_cores = cores;
    let cpu_brand = clean_hardware_field(&brand_raw);
    let cpu_manufacturer = clean_hardware_field(cpu_manufacturer_from_brand(&cpu_brand));
    let hostname = clean_hardware_field(&host_hostname());
    let shell = clean_hardware_field(&host_shell_name());
    let memory_bucket = memory_bucket_gib(host_total_mem_bytes());
    let (macs, interface_count) = host_network();
    let platform = host_platform();
    let arch = host_arch();

    let snapshot = json!({
        "machineId": machine_id,
        "system": {
            "manufacturer": manufacturer,
            "model": model,
            "serial": serial,
            "uuid": uuid,
        },
        "cpu": {
            "manufacturer": cpu_manufacturer,
            "brand": cpu_brand,
            "cores": cores,
            "physicalCores": physical_cores,
        },
        "os": {
            "platform": platform,
            "distro": distro,
            "arch": arch,
            "hostname": hostname,
        },
        "runtime": {
            "nodeVersion": RUNTIME_NODE_VERSION,
            "platform": platform,
            "arch": arch,
            "shell": shell,
            "cpuCount": cores,
            "memoryBucketGiB": memory_bucket,
        },
        "network": {
            "macAddresses": macs,
            "interfaceCount": interface_count,
        },
    });

    let quality = if !machine_id.is_empty() || !uuid.is_empty() {
        "strong"
    } else if !macs.is_empty() {
        "medium"
    } else {
        "weak"
    };

    let shape = json!({
        "manufacturer": manufacturer,
        "model": model,
        "cpu": {
            "manufacturer": cpu_manufacturer,
            "brand": cpu_brand,
            "cores": cores,
            "physicalCores": physical_cores,
        },
        "platform": platform,
        "distro": distro,
        "arch": arch,
        "memoryBucketGiB": memory_bucket,
    });

    let mut components = Map::new();
    for (name, val) in [
        ("os_machine", machine_id.as_str()),
        ("hardware_uuid", uuid.as_str()),
        ("hardware_serial", serial.as_str()),
        ("hostname", hostname.as_str()),
    ] {
        if let Some(hashed) = component_hash(name, val) {
            components.insert(name.into(), Value::String(hashed));
        }
    }
    let shape_canon = canonical_json(&shape);
    if let Some(hashed) = component_hash("system_shape", &shape_canon) {
        components.insert("system_shape".into(), Value::String(hashed));
    }
    let mac_hashes: Vec<Value> = macs
        .iter()
        .take(MAX_MAC_COMPONENTS)
        .filter_map(|m| component_hash("mac", m).map(Value::String))
        .collect();
    if !mac_hashes.is_empty() {
        components.insert("mac".into(), Value::Array(mac_hashes));
    }

    let fingerprint = sha256_b64url(&format!(
        "freecode:machine-fingerprint:v{MACHINE_IDENTITY_VERSION}\0{}",
        canonical_json(&snapshot)
    ));
    let wire = json!({
        "v": MACHINE_IDENTITY_VERSION,
        "f": fingerprint,
        "q": quality,
        "c": components,
    });
    serde_json::to_vec(&wire)
        .ok()
        .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
}

fn cached_machine_identity() -> Option<&'static str> {
    static IDENTITY: OnceLock<Option<String>> = OnceLock::new();
    IDENTITY.get_or_init(compute_machine_identity).as_deref()
}

fn base_identity_pairs(installation_id: Option<&str>) -> Vec<(String, String)> {
    let version = release_version();
    let mut headers = vec![
        ("User-Agent".to_owned(), format!("FreeCode/{version}")),
        ("x-freecode-version".to_owned(), version),
        ("x-freecode-platform".to_owned(), host_platform().to_owned()),
        (
            "x-freecode-device-label".to_owned(),
            DEVICE_LABEL_DESKTOP.to_owned(),
        ),
    ];
    for (name, value) in CHROMIUM_FETCH_HEADERS {
        headers.push((name.to_owned(), value.to_owned()));
    }
    if let Some(id) = installation_id.filter(|id| valid_installation_id(id)) {
        headers.push((INSTALLATION_HEADER.to_owned(), id.to_owned()));
    }
    if let Some(machine) = cached_machine_identity() {
        headers.push((MACHINE_IDENTITY_HEADER.to_owned(), machine.to_owned()));
    }
    headers
}

fn signed_header_pairs(
    tokens: &TokenSet,
    method: &str,
    url: &str,
) -> Result<Vec<(String, String)>> {
    let key = DpopKey::from_token_set(tokens)?;
    let proof = key.proof(method, url, Some(&tokens.access_token))?;
    let installation = installation_id_for(tokens);
    let mut headers = base_identity_pairs(Some(installation));
    headers.push((
        "Authorization".to_owned(),
        format!("DPoP {}", tokens.access_token),
    ));
    headers.push(("DPoP".to_owned(), proof));
    Ok(headers)
}

pub fn request_headers(
    tokens: &TokenSet,
    method: &str,
    url: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let pairs = signed_header_pairs(tokens, method, url)?;
    let mut out = Vec::with_capacity(pairs.len());
    for (name, value) in pairs {
        let parsed_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| oauth_error(format!("invalid header name: {name}")))?;
        let parsed_value = HeaderValue::from_str(&value)
            .map_err(|_| oauth_error(format!("invalid header value for {name}")))?;
        out.push((parsed_name, parsed_value));
    }
    Ok(out)
}

pub fn models_request(tokens: &TokenSet) -> Result<(String, Vec<(String, String)>)> {
    let url = format!("{}{FUNDED_MODELS_PATH}", api_origin()?);
    let mut headers = signed_header_pairs(tokens, "GET", &url)?;
    headers.push(("Accept".to_owned(), "application/json".to_owned()));
    headers.push((EMBER_FALLBACK_HEADER.to_owned(), "1".to_owned()));
    Ok((url, headers))
}

pub fn usage_request(tokens: &TokenSet) -> Result<(String, Vec<(String, String)>)> {
    let url = format!("{}{USAGE_PATH}", api_origin()?);
    let mut headers = signed_header_pairs(tokens, "GET", &url)?;
    headers.push(("Accept".to_owned(), "application/json".to_owned()));
    Ok((url, headers))
}

pub fn inference_headers(model: &str, client_headers: &HeaderMap) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = Vec::new();
    let mut push = |name: &'static str, value: &str| {
        if let Some(pair) = header(name, value) {
            out.push(pair);
        }
    };

    push("accept", "application/json");
    push("accept-encoding", "identity");
    push("user-agent", INFERENCE_USER_AGENT);
    push(SURFACE_HEADER, SURFACE_DESKTOP);
    let attention = client_headers
        .get(ATTENTION_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| matches!(*v, "watching" | "visible" | "away"))
        .unwrap_or(ATTENTION_WATCHING);
    push(ATTENTION_HEADER, attention);
    push(DESKTOP_FUNDED_CATALOG_HEADER, "1");
    push(INFERENCE_PROGRESS_HEADER, "1");
    push(RESUMABLE_HEADER, "1");
    for (name, value) in CHROMIUM_FETCH_HEADERS {
        push(name, value);
    }

    let conversation = client_headers
        .get(CONVERSATION_HEADER)
        .or_else(|| client_headers.get("session-id"))
        .or_else(|| client_headers.get("x-session-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 101)
        .map(normalize_conversation_id)
        .unwrap_or_else(mint_session_id);
    push(CONVERSATION_HEADER, &conversation);

    let created_at = client_headers
        .get(CONVERSATION_CREATED_AT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_owned)
        .unwrap_or_else(|| wall_now_ms().max(0).to_string());
    push(CONVERSATION_CREATED_AT_HEADER, &created_at);

    let is_utility = client_headers
        .get(UTILITY_MODEL_HEADER)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.trim() == "1");
    if is_utility {
        push(UTILITY_MODEL_HEADER, "1");
    }

    if let Some(turn) = client_headers
        .get(ACCOUNT_TURN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| Uuid::parse_str(v).is_ok_and(|id| id.get_version_num() == 4))
    {
        push(ACCOUNT_TURN_HEADER, turn);
    }

    let bare_model = model.strip_prefix("freecode/").unwrap_or(model);
    if bare_model == EMBER_MODEL {
        push(EMBER_FALLBACK_HEADER, "1");
        if !is_utility {
            let ember_turn = client_headers
                .get(EMBER_TURN_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| valid_token_id(v, 101))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("msg_{}", Uuid::new_v4().simple()));
            push(EMBER_TURN_HEADER, &ember_turn);
        }
    }

    out
}

fn parse_token_reply(
    reply: &HttpReply,
    key: &DpopKey,
    installation_id: Option<String>,
    previous_refresh: Option<&str>,
) -> Result<TokenSet> {
    let body: Value = serde_json::from_str(&reply.body)
        .map_err(|e| oauth_error(format!("Freecode token response is not JSON: {e}")))?;
    let access_token = body
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| oauth_error("Freecode token response omitted access_token"))?;
    let refresh_token = body
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(previous_refresh)
        .map(str::to_owned);
    let expires_in = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .unwrap_or(3600);

    let mut tokens = TokenSet::new(access_token);
    tokens.refresh_token = refresh_token;
    tokens.expires_at = expires_at_from_secs(expires_in);
    tokens.token_type = "DPoP".to_owned();
    tokens.scopes = body
        .get("scope")
        .and_then(Value::as_str)
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_default();
    tokens.extra.insert(KEY_FIELD.into(), key.to_jwk());
    if let Some(id) = installation_id.filter(|id| valid_installation_id(id)) {
        tokens.extra.insert(INSTALLATION_FIELD.into(), Value::String(id));
    }
    Ok(tokens)
}

fn classify_oauth_error(reply: &HttpReply) -> Error {
    let parsed: Option<Value> = serde_json::from_str(&reply.body).ok();
    let code = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error")
                .and_then(Value::as_str)
                .or_else(|| v.pointer("/error/code").and_then(Value::as_str))
                .or_else(|| v.get("code").and_then(Value::as_str))
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    let detail = parsed
        .as_ref()
        .and_then(|v| {
            v.get("error_description")
                .or_else(|| v.get("message"))
                .or_else(|| v.pointer("/error/message"))
                .and_then(Value::as_str)
        })
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("HTTP {} ({code})", reply.status));

    let permanent = matches!(
        code.as_str(),
        "invalid_grant" | "unauthorized_client" | "invalid_client" | "access_denied"
    ) || reply.status == 401;
    oauth_failure(
        if permanent {
            FailureClass::Permanent
        } else {
            FailureClass::Transient
        },
        "freecode",
        detail,
    )
}

fn is_clock_skew_reply(reply: &HttpReply) -> bool {
    if reply.status != 400 {
        return false;
    }
    let Ok(body) = serde_json::from_str::<Value>(&reply.body) else {
        return false;
    };
    body.get("error").and_then(Value::as_str) == Some("invalid_dpop_proof")
        && body.get("dpop_reason").and_then(Value::as_str) == Some("clock_skew")
}

async fn post_token_with_dpop(
    http: &dyn OAuthHttp,
    key: &DpopKey,
    installation_id: Option<&str>,
    form: &[(&str, &str)],
    timeout: Duration,
) -> Result<HttpReply> {
    let url = format!("{}{TOKEN_PATH}", auth_origin()?);
    let mut attempt = 0;
    loop {
        let proof = key.proof("POST", &url, None)?;
        let mut owned = base_identity_pairs(installation_id);
        owned.push(("Accept".to_owned(), "application/json".to_owned()));
        owned.push(("DPoP".to_owned(), proof));
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let reply = http.post_form_with_timeout(&url, &refs, form, timeout).await?;
        let synced = ServerClock::global().observe_reply(&reply);
        if attempt == 0 && is_clock_skew_reply(&reply) && synced {
            attempt += 1;
            continue;
        }
        return Ok(reply);
    }
}

fn parse_session_identity(body: &str) -> Result<AccountIdentity> {
    let value: Value = serde_json::from_str(body)
        .map_err(|e| oauth_error(format!("Freecode session response is not JSON: {e}")))?;
    let user = value.get("user").unwrap_or(&value);
    let id = user
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| oauth_error("Freecode session response omitted user.id"))?
        .to_owned();
    let email = user
        .get("email")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let name = user
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let label = email.clone().or(name).unwrap_or_else(|| id.clone());
    Ok(AccountIdentity {
        id,
        label,
        email,
        plan: None,
    })
}

#[async_trait]
impl OAuthPlatform for Freecode {
    fn id(&self) -> &'static str {
        "freecode"
    }

    fn label(&self) -> &'static str {
        "Freecode"
    }

    fn description(&self) -> &'static str {
        "Sign in with your Freecode account (loopback browser PKCE or device code with ES256 DPoP)."
    }

    fn begins_with_loopback(&self) -> bool {
        true
    }

    fn supports_device_flow(&self) -> bool {
        true
    }

    fn redirect_ports(&self) -> RedirectPorts {
        RedirectPorts {
            host: "127.0.0.1",
            primary: 0,
            fallback: None,
            path: "/callback",
        }
    }

    fn requires_pkce(&self) -> bool {
        true
    }

    fn validates_redirect_port(&self) -> bool {
        false
    }

    fn authorization_url(&self, state: &str, pkce: Option<&Pkce>, port: u16) -> Result<String> {
        let pkce = pkce.ok_or_else(|| oauth_error("Freecode login requires PKCE"))?;
        let auth = auth_origin()?;
        let api = api_origin()?;
        let redirect_uri = self.redirect_ports().redirect_uri(port);
        Ok(format!(
            "{auth}{AUTHORIZE_PATH}?client_id={}&response_type=code&redirect_uri={}&state={}&code_challenge={}&code_challenge_method=S256&scope={}&resource={}",
            url_encode(CLIENT_ID),
            url_encode(&redirect_uri),
            url_encode(state),
            url_encode(pkce.challenge()),
            url_encode(SCOPE),
            url_encode(&api),
        ))
    }

    fn authorization_url_with_secret(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        port: u16,
    ) -> Result<(String, Option<String>)> {
        let url = self.authorization_url(state, pkce, port)?;
        let secret = FlowSecret::new()?;
        Ok((url, Some(secret.encode()?)))
    }

    async fn exchange_code(&self, code: &str, pkce: Option<&Pkce>, port: u16) -> Result<TokenSet> {
        self.exchange_code_with_secret(code, "", pkce, port, None)
            .await
    }

    async fn exchange_code_with_secret(
        &self,
        code: &str,
        _state: &str,
        pkce: Option<&Pkce>,
        port: u16,
        secret: Option<&str>,
    ) -> Result<TokenSet> {
        let pkce = pkce.ok_or_else(|| oauth_error("Freecode code exchange requires PKCE"))?;
        let flow = match secret {
            Some(encoded) => FlowSecret::decode(encoded)?,
            None => FlowSecret::new()?,
        };
        let http = Http::new()?;
        ServerClock::global().sync(&http).await;
        let redirect_uri = self.redirect_ports().redirect_uri(port);
        let reply = post_token_with_dpop(
            &http,
            &flow.key,
            Some(&flow.installation),
            &[
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", code),
                ("code_verifier", pkce.verifier()),
                ("redirect_uri", &redirect_uri),
            ],
            REQUEST_TIMEOUT,
        )
        .await?;
        if !(200..300).contains(&reply.status) {
            return Err(classify_oauth_error(&reply));
        }
        parse_token_reply(&reply, &flow.key, Some(flow.installation), None)
    }

    async fn refresh(&self, _refresh_token: &str) -> Result<TokenSet> {
        Err(oauth_failure(
            FailureClass::Permanent,
            "freecode",
            "missing DPoP binding context for refresh",
        ))
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let key = DpopKey::from_token_set(previous).map_err(|e| {
            oauth_failure(FailureClass::Permanent, "freecode", e.to_string())
        })?;
        let stored_installation = previous
            .extra
            .get(INSTALLATION_FIELD)
            .and_then(Value::as_str)
            .filter(|id| valid_installation_id(id))
            .map(str::to_owned);
        let wire_installation = stored_installation
            .as_deref()
            .unwrap_or_else(|| host_installation_id());
        let http = Http::new()?;
        let reply = post_token_with_dpop(
            &http,
            &key,
            Some(wire_installation),
            &[
                ("grant_type", "refresh_token"),
                ("refresh_token", refresh_token),
                ("client_id", CLIENT_ID),
            ],
            REFRESH_TIMEOUT,
        )
        .await?;
        if !(200..300).contains(&reply.status) {
            return Err(classify_oauth_error(&reply));
        }
        parse_token_reply(&reply, &key, stored_installation, Some(refresh_token))
    }

    async fn logout(&self, tokens: &TokenSet) -> bool {
        let Ok(http) = Http::new() else {
            return false;
        };
        if let Ok(api) = api_origin() {
            let sign_out_url = format!("{api}{SIGN_OUT_PATH}");
            if let Ok(mut signed) = signed_header_pairs(tokens, "POST", &sign_out_url) {
                signed.push(("Accept".to_owned(), "application/json".to_owned()));
                let refs: Vec<(&str, &str)> = signed
                    .iter()
                    .map(|(k, v)| (k.as_str(), v.as_str()))
                    .collect();
                if http
                    .post_json_with_timeout(&sign_out_url, &refs, "{}".to_owned(), REQUEST_TIMEOUT)
                    .await
                    .is_ok_and(|reply| (200..300).contains(&reply.status))
                {
                    return true;
                }
            }
        }
        let Some(refresh_token) = tokens.refresh_token.as_deref() else {
            return false;
        };
        let Ok(key) = DpopKey::from_token_set(tokens) else {
            return false;
        };
        let Ok(auth) = auth_origin() else {
            return false;
        };
        let url = format!("{auth}{REVOKE_PATH}");
        let Ok(proof) = key.proof("POST", &url, None) else {
            return false;
        };
        let installation = installation_id_for(tokens);
        let mut owned = base_identity_pairs(Some(installation));
        owned.push(("Accept".to_owned(), "application/json".to_owned()));
        owned.push(("DPoP".to_owned(), proof));
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        http.post_form_with_timeout(
            &url,
            &refs,
            &[
                ("token", refresh_token),
                ("token_type_hint", "refresh_token"),
                ("client_id", CLIENT_ID),
            ],
            REQUEST_TIMEOUT,
        )
        .await
        .is_ok_and(|reply| (200..300).contains(&reply.status))
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let url = format!("{}{SESSION_PATH}", api_origin()?);
        let mut owned = signed_header_pairs(tokens, "GET", &url)?;
        owned.push(("Accept".to_owned(), "application/json".to_owned()));
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let http = Http::new()?;
        let reply = http.get_with_timeout(&url, &refs, REQUEST_TIMEOUT).await?;
        ServerClock::global().observe_reply(&reply);
        if !(200..300).contains(&reply.status) {
            return Err(classify_oauth_error(&reply));
        }
        parse_session_identity(&reply.body)
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let installation = installation_id_for(tokens);
        base_identity_pairs(Some(installation))
            .into_iter()
            .filter_map(|(k, v)| {
                let name = HeaderName::from_bytes(k.as_bytes()).ok()?;
                let val = HeaderValue::from_str(&v).ok()?;
                Some((name, val))
            })
            .collect()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &FINGERPRINT_HEADERS
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(120)
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        Ok(self.device_start_with_secret().await?.0)
    }

    async fn device_start_with_secret(&self) -> Result<(DeviceAuthorization, Option<String>)> {
        let auth = auth_origin()?;
        let api = api_origin()?;
        let url = format!("{auth}{DEVICE_PATH}");
        let flow = FlowSecret::new()?;
        let proof = flow.key.proof("POST", &url, None)?;
        let body = json!({
            "client_id": CLIENT_ID,
            "scope": SCOPE,
            "resource": api,
        })
        .to_string();
        let mut owned = base_identity_pairs(Some(&flow.installation));
        owned.push(("Accept".to_owned(), "application/json".to_owned()));
        owned.push(("DPoP".to_owned(), proof));
        let refs: Vec<(&str, &str)> = owned
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        let http = Http::new()?;
        let reply = http
            .post_json_with_timeout(&url, &refs, body, REQUEST_TIMEOUT)
            .await?;
        ServerClock::global().observe_reply(&reply);
        if !(200..300).contains(&reply.status) {
            return Err(classify_oauth_error(&reply));
        }
        let parsed: Value = serde_json::from_str(&reply.body)
            .map_err(|e| oauth_error(format!("Freecode device response is not JSON: {e}")))?;
        let req_str = |key: &str| -> Result<String> {
            parsed
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| oauth_error(format!("Freecode device response omitted {key}")))
        };
        let device_code = req_str("device_code")?;
        let user_code = req_str("user_code")?;
        let verification_uri = req_str("verification_uri")?;
        let verification_uri_complete = parsed
            .get("verification_uri_complete")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let interval = parsed
            .get("interval")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(5);
        let expires_in = parsed
            .get("expires_in")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .ok_or_else(|| oauth_error("Freecode device response omitted expires_in"))?;
        Ok((
            DeviceAuthorization {
                device_code,
                user_code,
                verification_uri,
                verification_uri_complete,
                expires_in: Duration::from_secs(expires_in),
                interval: Duration::from_secs(interval),
            },
            Some(flow.encode()?),
        ))
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        self.device_poll_with_secret(authorization, None).await
    }

    async fn device_poll_with_secret(
        &self,
        authorization: &DeviceAuthorization,
        secret: Option<&str>,
    ) -> Result<DevicePoll> {
        let flow = match secret {
            Some(encoded) => FlowSecret::decode(encoded)?,
            None => FlowSecret::new()?,
        };
        let http = Http::new()?;
        let reply = post_token_with_dpop(
            &http,
            &flow.key,
            Some(&flow.installation),
            &[
                ("grant_type", GRANT_DEVICE),
                ("device_code", &authorization.device_code),
                ("client_id", CLIENT_ID),
            ],
            REQUEST_TIMEOUT,
        )
        .await?;
        if (200..300).contains(&reply.status) {
            return Ok(DevicePoll::Success(parse_token_reply(
                &reply,
                &flow.key,
                Some(flow.installation),
                None,
            )?));
        }
        let code = serde_json::from_str::<Value>(&reply.body)
            .ok()
            .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_owned))
            .unwrap_or_default()
            .to_ascii_lowercase();
        match code.as_str() {
            "authorization_pending" => Ok(DevicePoll::Waiting {
                interval_seconds: 5,
                slow_down: false,
            }),
            "slow_down" => Ok(DevicePoll::Waiting {
                interval_seconds: 10,
                slow_down: true,
            }),
            "access_denied" => Ok(DevicePoll::AccessDenied),
            "expired_token" | "invalid_grant" => Ok(DevicePoll::ExpiredToken),
            _ => Err(classify_oauth_error(&reply)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpop_proof_binds_method_normalized_url_and_token_hash() {
        let key = DpopKey::generate().unwrap();
        let mut tokens = TokenSet::new("access_tok_123");
        tokens.extra.insert(KEY_FIELD.into(), key.to_jwk());
        let inst = mint_installation_id();
        assert!(valid_installation_id(&inst));
        tokens
            .extra
            .insert(INSTALLATION_FIELD.into(), Value::String(inst.clone()));

        let headers = request_headers(
            &tokens,
            "POST",
            "https://api.freecode.sh/api/workspace/inference/v1/messages?foo=bar#frag",
        )
        .unwrap();
        let map: std::collections::HashMap<String, String> = headers
            .into_iter()
            .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
            .collect();

        assert_eq!(map["authorization"], "DPoP access_tok_123");
        assert_eq!(map[INSTALLATION_HEADER], inst);
        assert_eq!(map["x-freecode-device-label"], DEVICE_LABEL_DESKTOP);
        assert_eq!(map["sec-fetch-site"], "none");
        assert_eq!(map["sec-fetch-mode"], "no-cors");
        assert_eq!(map["sec-fetch-dest"], "empty");
        assert_eq!(map["accept-language"], "en-US");

        let inf: std::collections::HashMap<String, String> =
            inference_headers("free", &HeaderMap::new())
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
                .collect();
        assert_eq!(inf[ATTENTION_HEADER], ATTENTION_WATCHING);
        assert_eq!(inf["sec-fetch-site"], "none");
        assert_eq!(inf["sec-fetch-mode"], "no-cors");
        assert_eq!(inf["sec-fetch-dest"], "empty");
        assert_eq!(inf["accept-language"], "en-US");
        assert!(inf[CONVERSATION_HEADER].starts_with("ses_"));
        assert_eq!(inf[CONVERSATION_HEADER].len(), 30);

        let mut raw_client = HeaderMap::new();
        raw_client.insert("x-session-id", HeaderValue::from_static("client-conv-1"));
        let mapped_a: std::collections::HashMap<String, String> =
            inference_headers("free", &raw_client)
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
                .collect();
        let mapped_b: std::collections::HashMap<String, String> =
            inference_headers("free", &raw_client)
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
                .collect();
        assert!(mapped_a[CONVERSATION_HEADER].starts_with("ses_"));
        assert_eq!(mapped_a[CONVERSATION_HEADER], mapped_b[CONVERSATION_HEADER]);

        let mut ses_client = HeaderMap::new();
        ses_client.insert(
            CONVERSATION_HEADER,
            HeaderValue::from_static("ses_019b6a8c123470008000abcdef"),
        );
        let kept: std::collections::HashMap<String, String> =
            inference_headers("free", &ses_client)
                .into_iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.to_str().unwrap().to_owned()))
                .collect();
        assert_eq!(kept[CONVERSATION_HEADER], "ses_019b6a8c123470008000abcdef");

        let parts: Vec<&str> = map["dpop"].split('.').collect();
        assert_eq!(parts.len(), 3);
        let hdr: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let payload: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(hdr["typ"], "dpop+jwt");
        assert_eq!(hdr["alg"], "ES256");
        assert_eq!(hdr["jwk"]["crv"], "P-256");
        assert_eq!(payload["htm"], "POST");
        assert_eq!(
            payload["htu"],
            "https://api.freecode.sh/api/workspace/inference/v1/messages"
        );
        assert_eq!(payload["ath"], sha256_b64url("access_tok_123"));
    }

    #[test]
    fn dpop_key_decodes_both_jwk_and_pkcs8_vault_formats() {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let encoded = URL_SAFE_NO_PAD.encode(pkcs8.as_ref());

        let mut legacy = TokenSet::new("tok");
        legacy
            .extra
            .insert(KEY_FIELD.into(), Value::String(encoded));
        let from_pkcs8 = DpopKey::from_token_set(&legacy).unwrap();

        let mut modern = TokenSet::new("tok");
        modern.extra.insert(KEY_FIELD.into(), from_pkcs8.to_jwk());
        let from_jwk = DpopKey::from_token_set(&modern).unwrap();

        assert_eq!(from_pkcs8, from_jwk);
        assert!(from_jwk
            .proof("POST", "https://api.freecode.sh/api/workspace/inference/v1/messages", Some("tok"))
            .is_ok());
    }

    #[test]
    fn machine_identity_encodes_expected_v1_envelope() {
        let encoded = compute_machine_identity().unwrap();
        let decoded: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded).unwrap()).unwrap();
        assert_eq!(decoded["v"], 1);
        assert_eq!(decoded["f"].as_str().unwrap().len(), 43);
        assert!(matches!(
            decoded["q"].as_str().unwrap(),
            "strong" | "medium" | "weak"
        ));
        assert!(decoded["c"].is_object());
    }
}
