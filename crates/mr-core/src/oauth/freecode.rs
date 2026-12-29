//! Freecode browser/device authorization and DPoP credentials.
//!
//! The installed client signs in through the Freecode auth service (`auth.freecode.sh`) using
//! either a loopback authorization code with PKCE or an RFC 8628 device grant, and presents an
//! ES256 DPoP proof bound to each request on top of the access token. Every flow binds a fresh
//! P-256 key; the private JWK travels alongside the refresh token as an `fcv3:` credential and
//! stays in the vault.
//!
//! Origins come from `FREECODE_AUTH_URL` and `FREECODE_API_URL` (defaulting to the public
//! Freecode hosts), matching the desktop/terminal client's own environment handling.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use http::{HeaderName, HeaderValue};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use url::Url;
use uuid::Uuid;

use super::{
    flow::{url_encode, Http, HttpReply, OAuthHttp},
    header, oauth_error,
    refresh::oauth_failure,
    AccountIdentity, DeviceAuthorization, DevicePoll, OAuthPlatform, Pkce, RedirectPorts, TokenSet,
};
use crate::error::{Error, Result};

const DEFAULT_AUTH: &str = "https://auth.freecode.sh";
const DEFAULT_API: &str = "https://api.freecode.sh";
const TOKEN_PATH: &str = "/api/auth/oauth2/token";
const SESSION_PATH: &str = "/api/auth/get-session";
const DEVICE_PATH: &str = "/api/auth/device/code";
const TIME_PATH: &str = "/api/auth/freecode/time";
const REVOKE_PATH: &str = "/api/auth/oauth2/revoke";
const SIGN_OUT_PATH: &str = "/api/auth/sign-out";
const AUTHORIZE_PATH: &str = "/api/auth/oauth2/authorize";
const FUNDED_MODELS_PATH: &str = "/api/workspace/funded-models";

const CLIENT: &str = "freecode-cli";
const SCOPE: &str = "openid profile email offline_access freecode:inference";
const GRANT_DEVICE: &str = "urn:ietf:params:oauth:grant-type:device_code";
const KEY_FIELD: &str = "freecode_dpop_key";
/// Per-account `x-freecode-installation` id minted at login and preserved across refreshes.
pub const INSTALLATION_FIELD: &str = "freecode_installation_id";
#[cfg(test)]
const CREDENTIAL_PREFIX: &str = "fcv3:";

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REFRESH_TIMEOUT: Duration = Duration::from_secs(60);
const REFRESH_RETRY_DELAY: Duration = Duration::from_secs(2);
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

const INSTALLATION_VERSION: u64 = 1;
const INSTALLATION_HEADER: &str = "x-freecode-installation";
const MACHINE_IDENTITY_HEADER: &str = "x-freecode-machine-identity";
const SERVER_TIME_HEADER: &str = "x-freecode-server-time";
const RUNTIME_NODE_VERSION: &str = "v24.22.0";
const DEVICE_LOCKED_INTERVAL: u64 = 5;
const DEVICE_SLOW_DOWN_INTERVAL: u64 = 10;

/// Release version of the Freecode Desktop app used as the default wire identity when
/// `FREECODE_RELEASE_VERSION` is not set in the environment.
pub const DEFAULT_RELEASE_VERSION: &str = "0.1.0-rc.2045";
/// User-Agent sent by Freecode Desktop's bundled engine (`opencode.exe`, engineVersion 2.5.1)
/// through the desktop loopback proxy (`uue`) onto `POST /api/workspace/inference/v1/messages`,
/// where `Ne()` re-applies it over the base `FreeCode/<version>` identity header.
pub const INFERENCE_USER_AGENT: &str = "opencode/latest/2.5.1/cli";
/// Default device label sent by Freecode Desktop (`local/runtime.mjs`).
pub const DEVICE_LABEL_DESKTOP: &str = "Freecode desktop";
/// Surface header sent by Freecode Desktop on workspace inference and turn requests.
pub const SURFACE_HEADER: &str = "x-freecode-surface";
/// Surface value sent by Freecode Desktop.
pub const SURFACE_DESKTOP: &str = "desktop";
/// Funded catalog capability header sent by Freecode Desktop on `/api/workspace/inference/v1/messages`.
pub const DESKTOP_FUNDED_CATALOG_HEADER: &str = "x-freecode-desktop-funded-catalog";
/// Conversation correlation header sent by Freecode Desktop on inference and gravity-index requests.
pub const CONVERSATION_HEADER: &str = "x-freecode-conversation";
/// Conversation creation timestamp header sent by Freecode Desktop on inference requests.
pub const CONVERSATION_CREATED_AT_HEADER: &str = "x-freecode-conversation-created-at";
/// Account turn slot header forwarded when supplied by a desktop caller.
pub const ACCOUNT_TURN_HEADER: &str = "x-freecode-account-turn";
/// Streaming progress capability header the desktop proxy sets on every inference request whose
/// connection is still open (`(Ht||nn)` in `bue`: reconnectable or long-lived).
pub const INFERENCE_PROGRESS_HEADER: &str = "x-freecode-inference-progress";
/// Resumable-inference capability header the desktop proxy sets on every desktop inference
/// request (`ER` in `bue`: primary POST `/messages` on the desktop surface).
pub const RESUMABLE_HEADER: &str = "x-freecode-resumable";
/// Ember fallback capability header sent on `/api/workspace/funded-models` and `muse-ember` inference.
pub const EMBER_FALLBACK_HEADER: &str = "x-freecode-ember-fallback-v1";
/// Turn correlation header sent alongside `x-freecode-ember-fallback-v1` on `muse-ember` inference.
pub const EMBER_TURN_HEADER: &str = "x-freecode-ember-turn-id";
/// Utility request marker header forwarded on `/api/workspace/inference/v1/messages`.
pub const UTILITY_MODEL_HEADER: &str = "x-freecode-utility-model-request";
/// Model id that carries `x-freecode-ember-fallback-v1` on inference requests.
pub const EMBER_MODEL: &str = "muse-ember";
/// Legacy/non-desktop headers that older persisted configs may carry but Freecode Desktop's `Hn`
/// never sends on inference requests.
pub const STRIP_LEGACY_PROVIDER_HEADERS: [&str; 2] =
    ["x-freecode-architecture", "x-freecode-timezone"];

/// Static client identity matching the Freecode Desktop app's release wiring.
///
/// The live headers are built per request from `FREECODE_RELEASE_VERSION`, the host platform
/// (`linux`, `darwin`, `win32`), and `FREECODE_CLIENT`; this list is the platform-neutral floor
/// the catalogue advertises and the contract test checks.
pub const FINGERPRINT_HEADERS: [(&str, &str); 3] = [
    ("User-Agent", "FreeCode/0.1.0-rc.2045"),
    ("x-freecode-version", DEFAULT_RELEASE_VERSION),
    ("x-freecode-device-label", DEVICE_LABEL_DESKTOP),
];

/// Authenticated model catalogue used by the desktop client.
pub const MODELS_PATH: &str = FUNDED_MODELS_PATH;

pub struct Freecode;

// ---------------------------------------------------------------------------------------------
// Origins and URLs
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Origins {
    auth: String,
    api: String,
}

fn is_loopback_host(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost" || host == "127.0.0.1",
        Some(url::Host::Ipv4(addr)) => addr == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(addr)) => addr == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    }
}

fn is_allowed_web_scheme(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => is_loopback_host(url),
        _ => false,
    }
}

/// The origin normalizer (`xW`): trim, strip one trailing slash, reject credentials/query/hash
/// and any non-loopback plain HTTP, and return the URL without a trailing slash.
fn normalize_origin(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_suffix('/').unwrap_or(trimmed);
    let url = Url::parse(stripped).map_err(|_| oauth_error("invalid_auth_url"))?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(oauth_error("invalid_auth_url"));
    }
    if !is_allowed_web_scheme(&url) {
        return Err(oauth_error("invalid_auth_url"));
    }
    let text = url.to_string();
    Ok(text.strip_suffix('/').unwrap_or(&text).to_owned())
}

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default.to_owned())
}

fn origins_from_env() -> Result<Origins> {
    let auth = env_or("FREECODE_AUTH_URL", DEFAULT_AUTH);
    let api = env_or("FREECODE_API_URL", DEFAULT_API);
    Ok(Origins {
        auth: normalize_origin(&auth)?,
        api: normalize_origin(&api)?,
    })
}

fn origins() -> Result<Origins> {
    origins_from_env()
}

/// A provider-supplied web URL (`aA`) that the client is willing to show or store.
fn validated_web_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw.trim()).ok()?;
    is_allowed_web_scheme(&url).then(|| url.to_string())
}

/// The exact `htu` a DPoP proof signs (`Eye`): origin plus pathname, refusing credentials and
/// fragments.
fn dpop_htu(raw: &str) -> Result<String> {
    let url = Url::parse(raw).map_err(|_| oauth_error("invalid_dpop_url"))?;
    if !matches!(url.scheme(), "https" | "http")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(oauth_error("invalid_dpop_url"));
    }
    Ok(format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path()
    ))
}

/// The authenticated funded-models URL and the signed headers for it, using the configured
/// API origin. Matches the desktop app's `cR("/funded-models")`: DPoP authorization, proof,
/// `accept: application/json`, client/installation/machine identity, and
/// `x-freecode-ember-fallback-v1: 1`.
pub fn models_request(tokens: &TokenSet) -> Result<(String, Vec<(String, String)>)> {
    let origins = origins()?;
    let url = format!("{}{MODELS_PATH}", origins.api);
    let mut headers: Vec<(String, String)> = headers_for(tokens, "GET", &url)?
        .into_iter()
        .map(|(name, value)| {
            (
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    headers.push((EMBER_FALLBACK_HEADER.to_owned(), "1".to_owned()));
    Ok((url, headers))
}

/// The authenticated funded-models URL for the configured API origin.
pub fn models_url() -> Result<String> {
    Ok(format!("{}{MODELS_PATH}", origins()?.api))
}

/// The configured API origin, without a trailing slash.
pub fn api_origin() -> Result<String> {
    Ok(origins()?.api)
}

/// The workspace inference endpoint base for the configured API origin.
pub fn inference_base_url() -> Result<String> {
    Ok(format!("{}/api/workspace/inference/v1", origins()?.api))
}

/// The workspace inference Messages endpoint for the configured API origin.
pub fn inference_url() -> Result<String> {
    Ok(format!(
        "{}/api/workspace/inference/v1/messages",
        origins()?.api
    ))
}

// ---------------------------------------------------------------------------------------------
// Credential codec and DPoP keys
// ---------------------------------------------------------------------------------------------

/// The private JWK shape the Freecode client validates and stores (`VI`).
#[derive(Debug, Clone, PartialEq, Eq)]
struct DpopKey {
    x: String,
    y: String,
    d: String,
}

impl DpopKey {
    fn from_value(value: &Value) -> Result<Self> {
        let object = value
            .as_object()
            .ok_or_else(|| oauth_error("invalid_dpop_private_key"))?;
        let mut fields = [""; 5];
        for (slot, key) in fields.iter_mut().zip(["kty", "crv", "x", "y", "d"]) {
            *slot = object
                .get(key)
                .and_then(Value::as_str)
                .ok_or_else(|| oauth_error("invalid_dpop_private_key"))?
                .trim();
        }
        let [kty, crv, x, y, d] = fields;
        if kty != "EC" || crv != "P-256" {
            return Err(oauth_error("invalid_dpop_private_key"));
        }
        let valid = |value: &str| {
            (40..=90).contains(&value.len())
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        };
        if !valid(x) || !valid(y) || !valid(d) {
            return Err(oauth_error("invalid_dpop_private_key"));
        }
        Ok(Self {
            x: x.to_owned(),
            y: y.to_owned(),
            d: d.to_owned(),
        })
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

    fn generate() -> Result<Self> {
        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .map_err(|_| oauth_error("could not generate Freecode signing key"))?;
        Self::from_pkcs8_der(pkcs8.as_ref())
    }

    /// Extract the raw scalar and public point from the PKCS#8 document `ring` emits.
    fn from_pkcs8_der(der: &[u8]) -> Result<Self> {
        const PRIVATE_OFFSET: usize = 0x24;
        const PRIVATE_LEN: usize = 32;
        const PUBLIC_LEN: usize = 65;
        if der.len() < PRIVATE_OFFSET + PRIVATE_LEN + PUBLIC_LEN {
            return Err(oauth_error("invalid Freecode signing key"));
        }
        let private = &der[PRIVATE_OFFSET..PRIVATE_OFFSET + PRIVATE_LEN];
        let public = &der[der.len() - PUBLIC_LEN..];
        if public[0] != 0x04 {
            return Err(oauth_error("invalid Freecode signing key"));
        }
        Ok(Self {
            x: URL_SAFE_NO_PAD.encode(&public[1..33]),
            y: URL_SAFE_NO_PAD.encode(&public[33..65]),
            d: URL_SAFE_NO_PAD.encode(private),
        })
    }

    /// Legacy PKCS#8 base64url key material, converted once to the JWK shape.
    fn from_legacy_pkcs8(encoded: &str) -> Result<Self> {
        let der = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| oauth_error("invalid Freecode signing key"))?;
        Self::from_pkcs8_der(&der)
    }
}

fn decode_scalar(raw: &str) -> Result<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| oauth_error("invalid Freecode signing key"))?;
    if bytes.is_empty() || bytes.len() > 32 {
        return Err(oauth_error("invalid Freecode signing key"));
    }
    let mut out = [0u8; 32];
    out[32 - bytes.len()..].copy_from_slice(&bytes);
    Ok(out)
}

fn keypair_from_jwk(key: &DpopKey) -> Result<EcdsaKeyPair> {
    let d = decode_scalar(&key.d)?;
    let x = decode_scalar(&key.x)?;
    let y = decode_scalar(&key.y)?;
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
    .map_err(|_| oauth_error("invalid Freecode signing key"))
}

/// Encode a credential in the `fcv3:` wire format the client stores.
#[cfg(test)]
fn encode_credential(refresh_token: &str, key: &DpopKey) -> String {
    let payload = json!({
        "refreshToken": refresh_token,
        "dpopPrivateJwk": key.to_jwk(),
    });
    format!("{CREDENTIAL_PREFIX}{payload}")
}

#[cfg(test)]
struct ParsedCredential {
    refresh_token: String,
    key: DpopKey,
}

#[cfg(test)]
fn decode_credential(raw: &str) -> Option<ParsedCredential> {
    let body = raw.strip_prefix(CREDENTIAL_PREFIX)?;
    let value: Value = serde_json::from_str(body).ok()?;
    let refresh = value.get("refreshToken")?.as_str()?;
    if refresh.trim().is_empty() {
        return None;
    }
    let key = DpopKey::from_value(value.get("dpopPrivateJwk")?).ok()?;
    Some(ParsedCredential {
        refresh_token: refresh.trim().to_owned(),
        key,
    })
}

fn key_from_tokens(tokens: &TokenSet) -> Result<DpopKey> {
    match tokens.extra.get(KEY_FIELD) {
        Some(Value::String(legacy)) => DpopKey::from_legacy_pkcs8(legacy),
        Some(value) => DpopKey::from_value(value),
        None => Err(oauth_error("Freecode signing key is missing")),
    }
}

// ---------------------------------------------------------------------------------------------
// Client identity and installation / machine headers
// ---------------------------------------------------------------------------------------------

fn client_version() -> String {
    std::env::var("FREECODE_RELEASE_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_RELEASE_VERSION.to_owned())
}

fn client_device_label() -> &'static str {
    match std::env::var("FREECODE_CLIENT").as_deref() {
        Ok("terminal") => "Freecode terminal",
        _ => DEVICE_LABEL_DESKTOP,
    }
}

fn client_headers() -> Vec<(&'static str, String)> {
    let version = client_version();
    vec![
        ("user-agent", format!("FreeCode/{version}")),
        ("x-freecode-version", version),
        ("x-freecode-platform", node_platform().to_owned()),
        ("x-freecode-device-label", client_device_label().to_owned()),
    ]
}

fn installation_path_from_home(home: &Path) -> PathBuf {
    home.join(".config")
        .join("freecode")
        .join("installation.json")
}

/// Matches the client's installation store: `$HOME/.config/freecode/installation.json`.
fn installation_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    installation_path_from_home(&home)
}

fn valid_installation_id(id: &str) -> bool {
    id.strip_prefix("h1_").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

fn new_installation_id() -> String {
    let seed = Uuid::new_v4().to_string();
    format!("h1_{:x}", Sha256::digest(seed.as_bytes()))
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

/// Load or create the installation id at `path`'s directory (file named `installation.json`).
fn installation_id_at(path: &Path) -> String {
    if let Some(existing) = read_installation_id(path) {
        return existing;
    }
    let fresh = new_installation_id();
    let _ = write_installation_id(path, &fresh);
    fresh
}

#[cfg(test)]
fn installation_id_in(dir: &Path) -> String {
    installation_id_at(&installation_path_from_home(dir))
}

fn installation_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| installation_id_at(&installation_path()))
        .as_str()
}

fn installation_id_for(tokens: &TokenSet) -> &str {
    tokens
        .extra
        .get(INSTALLATION_FIELD)
        .and_then(Value::as_str)
        .filter(|id| valid_installation_id(id))
        .unwrap_or_else(|| installation_id())
}

#[derive(Default)]
struct RawSnapshot {
    machine_id: String,
    system_manufacturer: String,
    system_model: String,
    system_serial: String,
    system_uuid: String,
    cpu_manufacturer: String,
    cpu_brand: String,
    cpu_cores: u64,
    cpu_physical_cores: u64,
    os_platform: String,
    os_distro: String,
    os_arch: String,
    os_hostname: String,
    runtime_node_version: String,
    runtime_platform: String,
    runtime_arch: String,
    runtime_shell: String,
    runtime_cpu_count: u64,
    runtime_memory_bucket_gib: u64,
    mac_addresses: Vec<String>,
    interface_count: u64,
}

fn clean_signal(value: &str) -> String {
    let result = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if result.is_empty() {
        return String::new();
    }
    let lower = result.to_ascii_lowercase();
    let rejected = matches!(
        lower.as_str(),
        "unknown"
            | "none"
            | "null"
            | "default string"
            | "to be filled by o.e.m"
            | "to be filled by o.e.m."
            | "not specified"
            | "not applicable"
            | "n/a"
            | "system serial number"
            | "system product name"
    ) || result.chars().all(|character| character == '0');
    if rejected {
        String::new()
    } else {
        result
    }
}

fn hardware_uuid(value: &str) -> String {
    let hex: String = value
        .chars()
        .filter(|character| *character != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    let bytes = hex.as_bytes();
    let repeated = bytes.len() == 32
        && bytes.iter().all(|byte| byte.is_ascii_hexdigit())
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| *byte == bytes[index % 2]);
    let generic = matches!(
        hex.as_str(),
        "03000200040005000006000700080009"
            | "00020003000400050006000700080009"
            | "123456781234567890abcddeefaabbcc"
    );
    if repeated || generic {
        String::new()
    } else {
        value.to_owned()
    }
}

fn valid_mac(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    if lower == "00:00:00:00:00:00" {
        return false;
    }
    let parts: Vec<_> = lower.split(':').collect();
    parts.len() == 6
        && parts
            .iter()
            .all(|part| part.len() == 2 && part.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn number4(value: u64) -> u64 {
    if value <= 9_007_199_254_740_991 {
        value
    } else {
        0
    }
}

fn memory_bucket_gib(bytes: u64) -> u64 {
    let gib = bytes.max(1) as f64 / 1_073_741_824_f64;
    let bucket = 2_f64.powf(gib.max(1.0).log2().round()).max(1.0);
    if bucket.is_finite() && bucket <= 9_007_199_254_740_991_f64 {
        bucket as u64
    } else {
        0
    }
}

fn normalize_snapshot(raw: &RawSnapshot) -> Value {
    let mut macs = BTreeSet::new();
    for mac in &raw.mac_addresses {
        let mac = clean_signal(mac).to_ascii_lowercase();
        if !mac.is_empty() && valid_mac(&mac) {
            macs.insert(mac);
        }
    }
    let mac_addresses: Vec<Value> = macs.into_iter().map(Value::String).collect();
    let system_uuid = hardware_uuid(&clean_signal(&raw.system_uuid));
    json!({
        "machineId": clean_signal(&raw.machine_id),
        "system": {
            "manufacturer": clean_signal(&raw.system_manufacturer),
            "model": clean_signal(&raw.system_model),
            "serial": clean_signal(&raw.system_serial),
            "uuid": system_uuid,
        },
        "cpu": {
            "manufacturer": clean_signal(&raw.cpu_manufacturer),
            "brand": clean_signal(&raw.cpu_brand),
            "cores": number4(raw.cpu_cores),
            "physicalCores": number4(raw.cpu_physical_cores),
        },
        "os": {
            "platform": clean_signal(&raw.os_platform),
            "distro": clean_signal(&raw.os_distro),
            "arch": clean_signal(&raw.os_arch),
            "hostname": clean_signal(&raw.os_hostname),
        },
        "runtime": {
            "nodeVersion": clean_signal(&raw.runtime_node_version),
            "platform": clean_signal(&raw.runtime_platform),
            "arch": clean_signal(&raw.runtime_arch),
            "shell": clean_signal(&raw.runtime_shell),
            "cpuCount": number4(raw.runtime_cpu_count),
            "memoryBucketGiB": number4(raw.runtime_memory_bucket_gib),
        },
        "network": {
            "macAddresses": mac_addresses,
            "interfaceCount": number4(raw.interface_count),
        },
    })
}

fn stable_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let items: Vec<_> = items.iter().map(stable_json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(key, value)| {
                    let key = serde_json::to_string(key).unwrap_or_else(|_| "\"\"".into());
                    format!("{key}:{}", stable_json(value))
                })
                .collect();
            format!("{{{}}}", entries.join(","))
        }
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => serde_json::to_string(value).unwrap_or_else(|_| "\"\"".into()),
    }
}

fn sha256_base64url(input: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(input))
}

fn component_hash(kind: &str, value: &str) -> Option<String> {
    if value.is_empty() || value == "{}" {
        return None;
    }
    let input = format!("freecode:machine-component:v1:{kind}\0{value}");
    Some(sha256_base64url(input.as_bytes()))
}

fn insert_component(map: &mut Map<String, Value>, key: &str, kind: &str, value: &str) {
    if let Some(hash) = component_hash(kind, value) {
        map.insert(key.to_owned(), Value::String(hash));
    }
}

fn machine_identity_header_from_raw(raw: RawSnapshot) -> Option<String> {
    let snapshot = normalize_snapshot(&raw);
    let machine_id = snapshot["machineId"].as_str().unwrap_or("");
    let system = &snapshot["system"];
    let hardware_uuid = system["uuid"].as_str().unwrap_or("");
    let mac_addresses: Vec<&str> = snapshot["network"]["macAddresses"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let quality = if !machine_id.is_empty() || !hardware_uuid.is_empty() {
        "strong"
    } else if !mac_addresses.is_empty() {
        "medium"
    } else {
        "weak"
    };
    let shape_source = json!({
        "manufacturer": system["manufacturer"].clone(),
        "model": system["model"].clone(),
        "cpu": snapshot["cpu"].clone(),
        "platform": snapshot["os"]["platform"].clone(),
        "distro": snapshot["os"]["distro"].clone(),
        "arch": snapshot["os"]["arch"].clone(),
        "memoryBucketGiB": snapshot["runtime"]["memoryBucketGiB"].clone(),
    });
    let shape = stable_json(&shape_source);
    let mut components = Map::new();
    insert_component(&mut components, "os_machine", "os_machine", machine_id);
    insert_component(
        &mut components,
        "hardware_uuid",
        "hardware_uuid",
        hardware_uuid,
    );
    insert_component(
        &mut components,
        "hardware_serial",
        "hardware_serial",
        system["serial"].as_str().unwrap_or(""),
    );
    insert_component(
        &mut components,
        "hostname",
        "hostname",
        snapshot["os"]["hostname"].as_str().unwrap_or(""),
    );
    insert_component(&mut components, "system_shape", "system_shape", &shape);
    let mac_hashes: Vec<Value> = mac_addresses
        .iter()
        .take(8)
        .filter_map(|mac| component_hash("mac", mac))
        .map(Value::String)
        .collect();
    if !mac_hashes.is_empty() {
        components.insert("mac".to_owned(), Value::Array(mac_hashes));
    }
    let fingerprint = sha256_base64url(
        format!(
            "freecode:machine-fingerprint:v1\0{}",
            stable_json(&snapshot)
        )
        .as_bytes(),
    );
    if fingerprint.len() != 43
        || !fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
    {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("v".to_owned(), json!(1));
    payload.insert("f".to_owned(), Value::String(fingerprint));
    payload.insert("q".to_owned(), Value::String(quality.to_owned()));
    payload.insert("c".to_owned(), Value::Object(components));
    let encoded = serde_json::to_string(&Value::Object(payload)).ok()?;
    Some(URL_SAFE_NO_PAD.encode(encoded.as_bytes()))
}

fn machine_identity_header() -> Option<&'static str> {
    static HEADER: OnceLock<Option<String>> = OnceLock::new();
    HEADER
        .get_or_init(|| machine_identity_header_from_raw(host_raw_snapshot()))
        .as_deref()
}

#[cfg(target_os = "linux")]
fn read_trimmed(path: &str) -> String {
    fs::read_to_string(path)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
fn first_readable(paths: &[&str]) -> String {
    for path in paths {
        if let Ok(text) = fs::read_to_string(path) {
            return text.trim().to_owned();
        }
    }
    String::new()
}

#[cfg(target_os = "linux")]
fn os_release_value(contents: &str, key: &str) -> String {
    let prefix = format!("{key}=");
    let mut value = contents
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .unwrap_or("")
        .to_owned();
    if value.starts_with('\'') || value.starts_with('"') {
        value.remove(0);
    }
    if value.ends_with('\'') || value.ends_with('"') {
        value.pop();
    }
    value
}

#[cfg(target_os = "linux")]
fn distro_name() -> String {
    if let Ok(contents) = fs::read_to_string("/etc/os-release") {
        let value = os_release_value(&contents, "PRETTY_NAME");
        if !value.is_empty() {
            return value;
        }
    }
    let release = read_trimmed("/proc/sys/kernel/osrelease");
    if release.is_empty() {
        "Linux".to_owned()
    } else {
        format!("Linux {release}")
    }
}

fn cpu_info() -> (String, u64) {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    let mut brand = String::new();
    let mut count = 0_u64;
    for line in text.lines() {
        if let Some((key, value)) = line.split_once(':') {
            if key.trim() == "processor" {
                count = count.saturating_add(1);
            } else if brand.is_empty() && key.trim() == "model name" {
                let value = value.trim();
                if !value.is_empty() {
                    brand = value.to_owned();
                }
            }
        }
    }
    if count == 0 {
        count = std::thread::available_parallelism()
            .map(|count| count.get() as u64)
            .unwrap_or(1);
    }
    (brand, count)
}

fn cpu_manufacturer(model: &str) -> String {
    let lower = model.to_ascii_lowercase();
    if lower.contains("apple") {
        "Apple Inc.".to_owned()
    } else if lower.contains("intel") {
        "Intel".to_owned()
    } else if lower.contains("amd") {
        "AMD".to_owned()
    } else {
        String::new()
    }
}

fn hostname() -> String {
    #[cfg(unix)]
    unsafe {
        let mut buffer = [0_u8; 256];
        if libc::gethostname(buffer.as_mut_ptr().cast::<libc::c_char>(), buffer.len()) == 0 {
            let end = buffer
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(buffer.len());
            return String::from_utf8_lossy(&buffer[..end]).into_owned();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_default()
}

fn shell_name() -> String {
    let raw = std::env::var("SHELL")
        .or_else(|_| std::env::var("ComSpec"))
        .unwrap_or_default();
    Path::new(&raw)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn node_platform() -> &'static str {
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

fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        "arm" => "arm",
        other => other,
    }
}

fn memory_bucket_gib_host() -> u64 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let bytes = text
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|value| value.parse::<u64>().ok())
        .map(|kb| kb.saturating_mul(1024))
        .unwrap_or(0);
    memory_bucket_gib(bytes)
}

fn host_network() -> (Vec<String>, u64) {
    let mut macs = BTreeSet::new();
    let mut interface_count = 0_u64;
    if let Ok(entries) = fs::read_dir("/sys/class/net") {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            interface_count = interface_count.saturating_add(1);
            let name = entry.file_name().to_string_lossy().into_owned();
            let flags = fs::read_to_string(path.join("flags"))
                .ok()
                .and_then(|text| u64::from_str_radix(text.trim().trim_start_matches("0x"), 16).ok())
                .unwrap_or(0);
            if name == "lo" || flags & 0x8 != 0 {
                continue;
            }
            if let Ok(address) = fs::read_to_string(path.join("address")) {
                let address = address.trim().to_ascii_lowercase();
                if valid_mac(&address) {
                    macs.insert(address);
                }
            }
        }
    }
    (macs.into_iter().collect(), interface_count)
}

fn host_raw_snapshot() -> RawSnapshot {
    #[cfg(target_os = "linux")]
    let (machine_id, manufacturer, model, serial, uuid, distro) = (
        first_readable(&["/etc/machine-id", "/var/lib/dbus/machine-id"]),
        read_trimmed("/sys/class/dmi/id/sys_vendor"),
        read_trimmed("/sys/class/dmi/id/product_name"),
        read_trimmed("/sys/class/dmi/id/product_serial"),
        read_trimmed("/sys/class/dmi/id/product_uuid"),
        distro_name(),
    );
    #[cfg(not(target_os = "linux"))]
    let (machine_id, manufacturer, model, serial, uuid, distro): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = Default::default();
    let (cpu_brand, cpu_count) = cpu_info();
    let (mac_addresses, interface_count) = host_network();
    let platform = node_platform().to_owned();
    let arch = node_arch().to_owned();
    RawSnapshot {
        machine_id,
        system_manufacturer: manufacturer,
        system_model: model,
        system_serial: serial,
        system_uuid: uuid,
        cpu_manufacturer: cpu_manufacturer(&cpu_brand),
        cpu_brand,
        cpu_cores: cpu_count,
        cpu_physical_cores: cpu_count,
        os_platform: platform.clone(),
        os_distro: distro,
        os_arch: arch.clone(),
        os_hostname: hostname(),
        runtime_node_version: RUNTIME_NODE_VERSION.to_owned(),
        runtime_platform: platform,
        runtime_arch: arch,
        runtime_shell: shell_name(),
        runtime_cpu_count: cpu_count,
        runtime_memory_bucket_gib: memory_bucket_gib_host(),
        mac_addresses,
        interface_count,
    }
}

/// Identity headers in the client's merge order: base identity, installation, machine identity.
fn identity_headers_with(installation: &str) -> Vec<(&'static str, String)> {
    let mut headers = client_headers();
    if !installation.is_empty() {
        headers.push((INSTALLATION_HEADER, installation.to_owned()));
    }
    if let Some(machine) = machine_identity_header() {
        headers.push((MACHINE_IDENTITY_HEADER, machine.to_owned()));
    }
    headers
}

// ---------------------------------------------------------------------------------------------
// Server-clock alignment
// ---------------------------------------------------------------------------------------------

struct ClockState {
    wall_anchor: i64,
    instant_anchor: Instant,
    server: Option<(i64, Instant)>,
}

struct ServerClock {
    state: Mutex<ClockState>,
}

fn wall_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl ServerClock {
    fn new() -> Self {
        Self {
            state: Mutex::new(ClockState {
                wall_anchor: wall_now_ms(),
                instant_anchor: Instant::now(),
                server: None,
            }),
        }
    }

    fn reset_wall(&self, state: &mut ClockState) {
        state.wall_anchor = wall_now_ms();
        state.instant_anchor = Instant::now();
    }

    fn set_server_time_at(&self, state: &mut ClockState, timestamp: i64) {
        self.reset_wall(state);
        state.server = Some((timestamp, state.instant_anchor));
    }

    /// Current best estimate: server-aligned when known, wall clock otherwise.
    fn now_ms(&self) -> i64 {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.server {
            Some((timestamp, received)) => timestamp + received.elapsed().as_millis() as i64,
            None => state.wall_anchor + state.instant_anchor.elapsed().as_millis() as i64,
        }
    }

    /// Accept a 13-digit server time only from a non-redirected reply (`le`).
    fn observe_server_time(&self, reply: &HttpReply) -> bool {
        if reply.redirected {
            return false;
        }
        let Some(value) = reply.header(SERVER_TIME_HEADER) else {
            return false;
        };
        if value.len() != 13 || !value.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        let Ok(timestamp) = value.parse::<i64>() else {
            return false;
        };
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.set_server_time_at(&mut state, timestamp);
        true
    }
}

fn server_clock() -> &'static ServerClock {
    static CLOCK: OnceLock<ServerClock> = OnceLock::new();
    CLOCK.get_or_init(ServerClock::new)
}

// ---------------------------------------------------------------------------------------------
// DPoP proofs
// ---------------------------------------------------------------------------------------------

/// Produce an RFC 9449 proof for the precise HTTP method and URL being sent.
///
/// `key` is the private JWK object (or a legacy PKCS#8 string).
pub fn proof(key: &Value, method: &str, url: &str, token: Option<&str>) -> Result<String> {
    let key = match key {
        Value::String(legacy) => DpopKey::from_legacy_pkcs8(legacy)?,
        other => DpopKey::from_value(other)?,
    };
    proof_with_key(&key, method, url, token, server_clock())
}

fn proof_with_key(
    key: &DpopKey,
    method: &str,
    url: &str,
    token: Option<&str>,
    clock: &ServerClock,
) -> Result<String> {
    let htu = dpop_htu(url)?;
    let keypair = keypair_from_jwk(key)?;
    let header = json!({
        "typ": "dpop+jwt",
        "alg": "ES256",
        "jwk": {
            "kty": "EC",
            "crv": "P-256",
            "x": key.x,
            "y": key.y,
        },
    });
    let mut claims = Map::new();
    claims.insert("htm".to_owned(), Value::String(method.to_ascii_uppercase()));
    claims.insert("htu".to_owned(), Value::String(htu));
    claims.insert("iat".to_owned(), json!(clock.now_ms().div_euclid(1000)));
    claims.insert("jti".to_owned(), Value::String(Uuid::new_v4().to_string()));
    if let Some(token) = token {
        claims.insert(
            "ath".to_owned(),
            Value::String(sha256_base64url(token.as_bytes())),
        );
    }
    let signing_input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(Value::Object(claims).to_string())
    );
    let signature = keypair
        .sign(&SystemRandom::new(), signing_input.as_bytes())
        .map_err(|_| oauth_error("could not sign Freecode request"))?;
    Ok(format!(
        "{signing_input}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

// ---------------------------------------------------------------------------------------------
// Request headers
// ---------------------------------------------------------------------------------------------

fn headers_for(
    tokens: &TokenSet,
    method: &str,
    url: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let key = key_from_tokens(tokens)?;
    let signed = proof_with_key(
        &key,
        method,
        url,
        Some(&tokens.access_token),
        server_clock(),
    )?;
    let authorization = header("authorization", &format!("DPoP {}", tokens.access_token))
        .ok_or_else(|| oauth_error("invalid Freecode access token"))?;
    let dpop = header("dpop", &signed).ok_or_else(|| oauth_error("invalid Freecode proof"))?;
    let mut out = vec![
        (
            HeaderName::from_static("accept"),
            HeaderValue::from_static("application/json"),
        ),
        authorization,
        dpop,
    ];
    for (name, value) in identity_headers_with(installation_id_for(tokens)) {
        if let Some(pair) = header(name, &value) {
            out.push(pair);
        }
    }
    Ok(out)
}

/// Bind the authorization, proof, and device identity to the actual request.
pub fn request_headers(
    tokens: &TokenSet,
    method: &str,
    url: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    headers_for(tokens, method, url)
}

/// Whether `value` matches the Freecode Desktop conversation / turn id grammar (`Io`):
/// `/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,100}$/`.
pub fn valid_conversation_id(value: &str) -> bool {
    let mut bytes = value.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    first.is_ascii_alphanumeric()
        && value.len() <= 101
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Desktop wire headers attached to `POST /api/workspace/inference/v1/messages`, matching
/// `opencode.exe` + `@freecode/tui-v2` + `uue` + `Wt` + `Ne` in Freecode Desktop (`0.1.0-rc.2045`).
///
/// The desktop app's engine sends `user-agent: opencode/latest/2.5.1/cli` (which `Ne()` re-applies
/// over `FreeCode/<version>`), along with `accept: application/json`, `accept-encoding: identity`,
/// `x-freecode-surface: desktop`, `x-freecode-desktop-funded-catalog: 1`, a non-empty
/// `x-freecode-conversation` and `x-freecode-conversation-created-at`, plus
/// `x-freecode-ember-fallback-v1: 1` (and `x-freecode-ember-turn-id`) when targeting `muse-ember`.
pub fn inference_headers(
    model: &str,
    client_headers: &http::HeaderMap,
) -> Vec<(HeaderName, HeaderValue)> {
    let mut out = vec![
        (
            HeaderName::from_static("user-agent"),
            HeaderValue::from_static(INFERENCE_USER_AGENT),
        ),
        (
            HeaderName::from_static("accept"),
            HeaderValue::from_static("application/json"),
        ),
        (
            HeaderName::from_static("accept-encoding"),
            HeaderValue::from_static("identity"),
        ),
        (
            HeaderName::from_static(SURFACE_HEADER),
            HeaderValue::from_static(SURFACE_DESKTOP),
        ),
        (
            HeaderName::from_static(DESKTOP_FUNDED_CATALOG_HEADER),
            HeaderValue::from_static("1"),
        ),
    ];

    let conversation = client_headers
        .get(CONVERSATION_HEADER)
        .or_else(|| client_headers.get("session-id"))
        .or_else(|| client_headers.get("x-session-id"))
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| valid_conversation_id(v))
        .map(str::to_owned)
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if let Ok(value) = HeaderValue::from_str(&conversation) {
        out.push((HeaderName::from_static(CONVERSATION_HEADER), value));
    }

    let created_at = client_headers
        .get(CONVERSATION_CREATED_AT_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit()))
        .map(str::to_owned)
        .unwrap_or_else(|| wall_now_ms().max(0).to_string());
    if let Ok(value) = HeaderValue::from_str(&created_at) {
        out.push((
            HeaderName::from_static(CONVERSATION_CREATED_AT_HEADER),
            value,
        ));
    }

    if let Some(turn) = client_headers
        .get(ACCOUNT_TURN_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| Uuid::parse_str(v).is_ok_and(|id| id.get_version_num() == 4))
    {
        if let Ok(value) = HeaderValue::from_str(turn) {
            out.push((HeaderName::from_static(ACCOUNT_TURN_HEADER), value));
        }
    }

    // Streaming progress and resumability capability markers. The desktop proxy sets
    // `x-freecode-inference-progress: 1` whenever the request connection stays open and
    // `x-freecode-resumable: 1` on every desktop primary inference POST (`bue` in
    // `local/runtime.mjs`); the upstream rejects desktop clients that omit them.
    out.push((
        HeaderName::from_static(INFERENCE_PROGRESS_HEADER),
        HeaderValue::from_static("1"),
    ));
    out.push((
        HeaderName::from_static(RESUMABLE_HEADER),
        HeaderValue::from_static("1"),
    ));

    // Chromium's network stack (the desktop app's native transport) adds fetch-metadata and
    // accept-language headers on every request it sends. Match the captured desktop wire values
    // verbatim (`sec-fetch-site: none`, `sec-fetch-mode: no-cors`, `sec-fetch-dest: empty`,
    // `accept-language: en-US`).
    out.push((
        HeaderName::from_static("sec-fetch-site"),
        HeaderValue::from_static("none"),
    ));
    out.push((
        HeaderName::from_static("sec-fetch-mode"),
        HeaderValue::from_static("no-cors"),
    ));
    out.push((
        HeaderName::from_static("sec-fetch-dest"),
        HeaderValue::from_static("empty"),
    ));
    out.push((
        HeaderName::from_static("accept-language"),
        HeaderValue::from_static("en-US"),
    ));

    let is_utility = client_headers
        .get(UTILITY_MODEL_HEADER)
        .and_then(|v| v.to_str().ok())
        == Some("1");
    if is_utility {
        out.push((
            HeaderName::from_static(UTILITY_MODEL_HEADER),
            HeaderValue::from_static("1"),
        ));
    }

    let is_ember = model == EMBER_MODEL || model == format!("freecode/{EMBER_MODEL}");
    if is_ember {
        out.push((
            HeaderName::from_static(EMBER_FALLBACK_HEADER),
            HeaderValue::from_static("1"),
        ));
        if !is_utility {
            let turn_id = client_headers
                .get(EMBER_TURN_HEADER)
                .and_then(|v| v.to_str().ok())
                .map(str::trim)
                .filter(|v| valid_conversation_id(v))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("msg_{}", Uuid::new_v4().simple()));
            if let Ok(value) = HeaderValue::from_str(&turn_id) {
                out.push((HeaderName::from_static(EMBER_TURN_HEADER), value));
            }
        }
    }

    out
}

/// DPoP-only headers for open (unauthenticated) requests such as the token/device/authorize
/// endpoints. Returns `authorization` when a session token is supplied.
fn open_request_headers(
    key: &DpopKey,
    installation: &str,
    method: &str,
    url: &str,
    session_token: Option<&str>,
    content_type: Option<&str>,
    extra: &[(&str, &str)],
) -> Result<Vec<(String, String)>> {
    let mut out: Vec<(String, String)> = vec![("accept".to_owned(), "application/json".to_owned())];
    if let Some(content_type) = content_type {
        out.push(("content-type".to_owned(), content_type.to_owned()));
    }
    for (name, value) in extra {
        out.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        out.push((name.to_string(), value.to_string()));
    }
    if let Some(token) = session_token {
        out.retain(|(existing, _)| existing != "authorization");
        out.push(("authorization".to_owned(), format!("DPoP {token}")));
    }
    let proof_value = proof_with_key(key, method, url, session_token, server_clock())?;
    out.retain(|(existing, _)| existing != "dpop");
    out.push(("dpop".to_owned(), proof_value));
    for (name, value) in identity_headers_with(installation) {
        out.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
        out.push((name.to_owned(), value));
    }
    // The caller's `user-agent` wins over the identity default (`Ge` re-applies it last).
    for (name, value) in extra {
        if name.eq_ignore_ascii_case("user-agent") {
            out.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
            out.push((name.to_string(), value.to_string()));
        }
    }
    Ok(out)
}

fn pairs(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------------------------

fn clean_code(value: Option<&Value>) -> Option<String> {
    let text = value.and_then(Value::as_str)?.trim().to_ascii_lowercase();
    let valid = !text.is_empty()
        && text.len() <= 64
        && text.bytes().enumerate().all(|(index, byte)| {
            if index == 0 {
                byte.is_ascii_lowercase()
            } else {
                byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
            }
        });
    valid.then_some(text)
}

fn body_error_code(body: &Value) -> Option<String> {
    clean_code(body.get("error")).or_else(|| {
        (body.get("type").and_then(Value::as_str) == Some("error"))
            .then(|| clean_code(body.get("code")))
            .flatten()
    })
}

fn positive_int(value: Option<&Value>) -> Option<u64> {
    let number = match value? {
        Value::Number(number) => number.as_u64()?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    (number > 0).then_some(number)
}

fn valid_incident_id(value: Option<&Value>) -> Option<&str> {
    let text = value?.as_str()?;
    let mut bytes = text.bytes();
    let first = bytes.next()?;
    (first.is_ascii_alphanumeric()
        && text.len() <= 128
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'))
    .then_some(text)
}

fn signed_in_auth_error(
    reply_status: u16,
    reply_headers: &HttpReply,
    body: &Value,
    sign_in: bool,
) -> Error {
    let code = body_error_code(body).unwrap_or_else(|| {
        if reply_status == 401 {
            "invalid_session".to_owned()
        } else {
            "auth_request_failed".to_owned()
        }
    });
    let mut details = Vec::new();
    if let Some(request_id) = reply_headers.header("x-freecode-request-id") {
        details.push(format!("request_id={request_id}"));
    }
    if reply_headers.status == 504
        && code == "model_gateway_timeout"
        && reply_headers
            .header("x-freecode-request-id")
            .is_some_and(|id| id.starts_with("mdl_") && id.len() == 40)
        && reply_headers
            .header("x-freecode-neon-step-retry")
            .zip(reply_headers.header("x-freecode-request-id"))
            .is_some_and(|(a, b)| a == b)
    {
        if let Some(request_id) = reply_headers.header("x-freecode-request-id") {
            details.push(format!("neon_step_retry={request_id}"));
        }
    }
    if let Some(incident) = valid_incident_id(body.get("incident_id")) {
        details.push(format!("incident_id={incident}"));
    } else if sign_in {
        if let Some(ray) = reply_headers.header("cf-ray") {
            if let Some((prefix, _)) = ray.split_once('-') {
                if prefix.len() == 16 && prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                    details.push(format!("incident_id={prefix}"));
                }
            }
        }
    }
    if let Some(message) = body.get("message").and_then(Value::as_str) {
        details.push(format!("message={message}"));
    }
    if code == "funded_catalog_unavailable" {
        if let Some(class) = clean_code(body.get("underlying_error_class")) {
            details.push(format!("catalog_failure={class}"));
        }
    }
    if let Some(phase) = body.get("phase").and_then(Value::as_str) {
        if matches!(phase, "headers" | "response") {
            details.push(format!("phase={phase}"));
        }
    }
    if let Some(minimum) = body
        .get("minimum_supported_version")
        .and_then(Value::as_str)
    {
        details.push(format!("minimum_supported_version={minimum}"));
    }
    if let Some(command) = body.get("update_command").and_then(Value::as_str) {
        details.push(format!("update_command={command}"));
    }
    let retryable = if reply_headers.header("x-should-retry") == Some("false") {
        Some(false)
    } else {
        body.get("retryable").and_then(Value::as_bool)
    };
    if let Some(retryable) = retryable {
        details.push(format!("retryable={retryable}"));
    }
    let retry_after = positive_int(body.get("retry_after_seconds")).or_else(|| {
        reply_headers
            .header("retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|value| *value > 0)
    });
    if let Some(seconds) = retry_after {
        details.push(format!("retry_after_seconds={seconds}"));
    }
    let suffix = if details.is_empty() {
        String::new()
    } else {
        format!(" ({})", details.join(", "))
    };
    oauth_error(format!("{code}: HTTP {reply_status}{suffix}"))
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------------------------
// Token and identity helpers
// ---------------------------------------------------------------------------------------------

fn valid_token_text(value: &str) -> bool {
    !value.is_empty() && value.len() <= 8192 && !value.chars().any(char::is_whitespace)
}

fn trimmed_string(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .unwrap_or_default()
}

fn valid_email(raw: &str) -> Option<String> {
    let email = raw.trim().to_ascii_lowercase();
    let (local, domain) = email.split_once('@')?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return None;
    }
    let (_, domain_suffix) = domain.rsplit_once('.')?;
    if domain_suffix.is_empty() || email.contains(char::is_whitespace) {
        return None;
    }
    Some(email)
}

fn valid_timestamp(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let parsed = time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        .or_else(|_| httpdate::parse_http_date(text).map(time::OffsetDateTime::from));
    // `Date.parse` in JavaScript accepts more formats than RFC 3339, so accept bare ISO dates
    // too, but reject arbitrary text.
    if parsed.is_ok()
        || time::Date::parse(
            text,
            &time::format_description::well_known::Iso8601::DEFAULT,
        )
        .is_ok()
    {
        Some(text.to_owned())
    } else {
        None
    }
}

struct SessionUser {
    id: String,
    name: String,
    email: String,
    #[allow(dead_code)]
    image: Option<String>,
    #[allow(dead_code)]
    expires_at: String,
}

fn parse_session(body: &Value) -> Option<SessionUser> {
    let user = body.get("user")?;
    let session = body.get("session")?;
    let id = trimmed_string(user.get("id"));
    let name = trimmed_string(user.get("name"));
    let email = valid_email(user.get("email").and_then(Value::as_str).unwrap_or(""))?;
    let expires_at = valid_timestamp(
        session
            .get("expiresAt")
            .and_then(Value::as_str)
            .unwrap_or(""),
    )?;
    if id.is_empty() {
        return None;
    }
    let image = user
        .get("image")
        .and_then(Value::as_str)
        .and_then(validated_web_url);
    let name = if name.is_empty() {
        email
            .split_once('@')
            .map(|(local, _)| local.to_owned())
            .unwrap_or_else(|| email.clone())
    } else {
        name
    };
    Some(SessionUser {
        id,
        name,
        email,
        image,
        expires_at,
    })
}

/// The opaque server-side state a Freecode login flow carries between the begin, exchange/poll
/// and session-verify calls: the per-flow DPoP key and the fresh installation id minted when the
/// flow started. Keeping both in one payload lets every request in the flow present the same
/// identity from the very first authorize/device call through the token grant, the session read
/// that validates it, and the resulting credential.
struct FlowSecret {
    key: DpopKey,
    installation: String,
}

impl FlowSecret {
    fn new() -> Result<Self> {
        Ok(Self {
            key: DpopKey::generate()?,
            installation: new_installation_id(),
        })
    }

    fn encode(&self) -> Result<String> {
        serde_json::to_string(&json!({
            "dpop": self.key.to_jwk(),
            "installation": self.installation,
        }))
        .map_err(|_| oauth_error("could not encode Freecode flow secret"))
    }

    fn decode(raw: &str) -> Result<Self> {
        let value: Value =
            serde_json::from_str(raw).map_err(|_| oauth_error("missing Freecode flow key"))?;
        let key = value
            .get("dpop")
            .ok_or_else(|| oauth_error("missing Freecode flow key"))
            .and_then(DpopKey::from_value)?;
        let installation = value
            .get("installation")
            .and_then(Value::as_str)
            .filter(|id| valid_installation_id(id))
            .ok_or_else(|| oauth_error("missing Freecode flow installation id"))?
            .to_owned();
        Ok(Self { key, installation })
    }
}

fn tokens_from_grant(
    body: &Value,
    key: &DpopKey,
    previous_refresh: Option<&str>,
) -> Result<TokenSet> {
    tokens_from_grant_with_installation(body, key, previous_refresh, None)
}

fn tokens_from_grant_with_installation(
    body: &Value,
    key: &DpopKey,
    previous_refresh: Option<&str>,
    installation: Option<&str>,
) -> Result<TokenSet> {
    let access = trimmed_string(body.get("access_token"));
    let expires_in = positive_int(body.get("expires_in"));
    // A device/browser grant always needs both tokens; a refresh may omit the rotated refresh
    // token, in which case the previous one is preserved.
    let refresh = trimmed_string(body.get("refresh_token"));
    let refresh = if valid_token_text(&refresh) {
        refresh
    } else if let Some(previous) = previous_refresh {
        previous.to_owned()
    } else {
        return Err(oauth_error("invalid_auth_response: missing refresh token"));
    };
    let expires_in =
        expires_in.ok_or_else(|| oauth_error("invalid_auth_response: missing expires_in"))?;
    if !valid_token_text(&access) {
        return Err(oauth_error("invalid_auth_response: invalid access token"));
    }
    let mut tokens = TokenSet::new(access);
    tokens.refresh_token = Some(refresh);
    tokens.expires_at = super::expires_at_from_secs(expires_in.min(i64::MAX as u64) as i64);
    tokens.token_type = "DPoP".into();
    tokens.extra.insert(KEY_FIELD.into(), key.to_jwk());
    // A login flow mints one dedicated installation id when it starts and presents it on every
    // request in the flow. Carry that same id into the credential; only callers without a flow
    // (tests, legacy import paths) fall back to minting one here.
    if previous_refresh.is_none() {
        let id = installation
            .filter(|id| valid_installation_id(id))
            .map(str::to_owned)
            .unwrap_or_else(new_installation_id);
        tokens
            .extra
            .insert(INSTALLATION_FIELD.into(), Value::String(id));
    }
    Ok(tokens)
}

struct DeviceState {
    device: String,
    secret: FlowSecret,
}

fn parse_device_state(authorization: &DeviceAuthorization) -> Result<DeviceState> {
    let value: Value = serde_json::from_str(&authorization.device_code)
        .map_err(|_| oauth_error("invalid Freecode device session"))?;
    let device = value
        .get("device")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("missing Freecode device code"))?
        .to_owned();
    let secret = value
        .get("secret")
        .and_then(Value::as_str)
        .ok_or_else(|| oauth_error("missing Freecode device key"))
        .and_then(FlowSecret::decode)?;
    Ok(DeviceState { device, secret })
}

// ---------------------------------------------------------------------------------------------
// Flows
// ---------------------------------------------------------------------------------------------

fn sanitize_poll_body(body: &Value) -> Option<String> {
    clean_code(body.get("error"))
}

fn poll_device(
    status: u16,
    reply: &HttpReply,
    body: &Value,
    secret: &FlowSecret,
) -> Result<DevicePoll> {
    if (200..300).contains(&status) {
        let access = trimmed_string(body.get("access_token"));
        let refresh = trimmed_string(body.get("refresh_token"));
        if !valid_token_text(&access) || !valid_token_text(&refresh) {
            return Err(oauth_error("invalid_auth_response"));
        }
        return tokens_from_grant_with_installation(
            body,
            &secret.key,
            None,
            Some(&secret.installation),
        )
        .map(DevicePoll::Success);
    }
    match sanitize_poll_body(body).as_deref() {
        Some("authorization_pending") => Ok(DevicePoll::Waiting {
            interval_seconds: DEVICE_LOCKED_INTERVAL,
            slow_down: false,
        }),
        Some("slow_down") => Ok(DevicePoll::Waiting {
            interval_seconds: DEVICE_SLOW_DOWN_INTERVAL,
            slow_down: true,
        }),
        Some("access_denied") => Ok(DevicePoll::AccessDenied),
        Some("expired_token") | Some("invalid_grant") => Ok(DevicePoll::ExpiredToken),
        _ => Err(signed_in_auth_error(status, reply, body, true)),
    }
}

fn authorize_url(
    origins: &Origins,
    state: &str,
    pkce: &Pkce,
    redirect_uri: &str,
) -> Result<String> {
    let parsed = Url::parse(redirect_uri).map_err(|_| oauth_error("invalid_callback"))?;
    let is_exact_callback = parsed.scheme() == "http"
        && parsed.host_str() == Some("127.0.0.1")
        && parsed.port().is_some()
        && parsed.path() == "/callback"
        && parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none();
    if !is_exact_callback {
        return Err(oauth_error("invalid_callback"));
    }
    let state_valid = (43..=128).contains(&state.len())
        && state
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    let challenge = pkce.challenge();
    let challenge_valid = challenge.len() == 43
        && challenge
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if !state_valid || !challenge_valid {
        return Err(oauth_error("invalid_pkce"));
    }
    let pairs = [
        ("client_id", CLIENT),
        ("response_type", "code"),
        ("redirect_uri", redirect_uri),
        ("state", state),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("scope", SCOPE),
        ("resource", origins.api.as_str()),
    ];
    let mut query: Vec<String> = Vec::new();
    for (key, value) in pairs {
        query.push(format!("{}={}", url_encode(key), url_encode(value)));
    }
    Ok(format!(
        "{}{AUTHORIZE_PATH}?{}",
        origins.auth,
        query.join("&")
    ))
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
        "Sign in with Freecode through the browser or a device code. Requests carry an ES256 DPoP proof."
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

    fn authorization_url(&self, state: &str, _pkce: Option<&Pkce>, port: u16) -> Result<String> {
        Err(oauth_error(format!(
            "Freecode authorization requires a per-flow DPoP key (state {state} on port {port})"
        )))
    }

    fn authorization_url_with_secret(
        &self,
        state: &str,
        pkce: Option<&Pkce>,
        port: u16,
    ) -> Result<(String, Option<String>)> {
        let origins = origins()?;
        let pkce = pkce.ok_or_else(|| oauth_error("invalid_pkce"))?;
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        // Match the client's own check order: callback first, then PKCE/state.
        let url = authorize_url(&origins, state, pkce, &redirect_uri)?;
        let secret = FlowSecret::new()?.encode()?;
        Ok((url, Some(secret)))
    }

    async fn exchange_code(&self, _: &str, _: Option<&Pkce>, _: u16) -> Result<TokenSet> {
        Err(oauth_error(
            "Freecode authorization requires the per-flow DPoP key",
        ))
    }

    async fn exchange_code_with_secret(
        &self,
        code: &str,
        _state: &str,
        pkce: Option<&Pkce>,
        port: u16,
        secret: Option<&str>,
    ) -> Result<TokenSet> {
        let http = Http::shared()?;
        self.exchange_code_inner(http, code, pkce, port, secret)
            .await
    }

    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let http = Http::shared()?;
        self.device_start_inner(http)
            .await
            .map(|(authorization, _)| authorization)
    }

    async fn device_start_with_secret(&self) -> Result<(DeviceAuthorization, Option<String>)> {
        let http = Http::shared()?;
        self.device_start_inner(http).await
    }

    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let http = Http::shared()?;
        self.device_poll_inner(http, authorization, None).await
    }

    async fn device_poll_with_secret(
        &self,
        authorization: &DeviceAuthorization,
        secret: Option<&str>,
    ) -> Result<DevicePoll> {
        let http = Http::shared()?;
        self.device_poll_inner(http, authorization, secret).await
    }

    async fn logout(&self, tokens: &TokenSet) -> bool {
        let Ok(http) = Http::shared() else {
            return false;
        };
        logout_with_http(http, tokens).await
    }

    async fn refresh(&self, _: &str) -> Result<TokenSet> {
        Err(oauth_error(
            "Freecode refresh requires the bound signing key",
        ))
    }

    async fn refresh_with_context(
        &self,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let http = Http::shared()?;
        self.refresh_inner(http, refresh_token, previous).await
    }

    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let http = Http::shared()?;
        self.account_identity_inner(http, tokens).await
    }

    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        let Ok(origins) = origins() else {
            return Vec::new();
        };
        let url = format!("{}/api/workspace/inference/v1/messages", origins.api);
        headers_for(tokens, "POST", &url).unwrap_or_default()
    }

    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &FINGERPRINT_HEADERS
    }

    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
}

/// Remote sign-out (`Ec`): try the API `sign-out` with the session token and DPoP proof first,
/// then fall back to revoking the refresh token at the auth origin. Returns `true` when either
/// call was accepted. Network and HTTP failures are swallowed — the caller deletes the local
/// credential regardless.
async fn logout_with_http(http: &dyn OAuthHttp, tokens: &TokenSet) -> bool {
    let Ok(origins) = origins() else {
        return false;
    };
    let Ok(key) = key_from_tokens(tokens) else {
        return false;
    };
    let installation = installation_id_for(tokens);
    if valid_token_text(&tokens.access_token) {
        let url = format!("{}{SIGN_OUT_PATH}", origins.api);
        let request = open_request_headers(
            &key,
            installation,
            "POST",
            &url,
            Some(&tokens.access_token),
            Some("application/json"),
            &[],
        );
        if let Ok(headers) = request {
            if let Ok(reply) = http
                .post_json_with_timeout(&url, &pairs(&headers), "{}".to_owned(), REQUEST_TIMEOUT)
                .await
            {
                if (200..300).contains(&reply.status) {
                    return true;
                }
            }
        }
    }
    let Some(refresh_token) = tokens.refresh_token.as_deref() else {
        return false;
    };
    if !valid_token_text(refresh_token) {
        return false;
    }
    let url = format!("{}{REVOKE_PATH}", origins.auth);
    let Ok(headers) = open_request_headers(
        &key,
        installation,
        "POST",
        &url,
        None,
        Some("application/x-www-form-urlencoded"),
        &[],
    ) else {
        return false;
    };
    let form = [
        ("token", refresh_token),
        ("token_type_hint", "refresh_token"),
        ("client_id", CLIENT),
    ];
    match http
        .post_form_with_timeout(&url, &pairs(&headers), &form, REQUEST_TIMEOUT)
        .await
    {
        Ok(reply) => (200..300).contains(&reply.status),
        Err(_) => false,
    }
}

async fn refresh_attempt(
    http: &dyn OAuthHttp,
    url: &str,
    refresh_token: &str,
    key: &DpopKey,
    installation: &str,
) -> Result<(HttpReply, Value)> {
    let headers = open_request_headers(
        key,
        installation,
        "POST",
        url,
        None,
        Some("application/x-www-form-urlencoded"),
        &[],
    )?;
    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", CLIENT),
    ];
    let reply = http
        .post_form_with_timeout(url, &pairs(&headers), &form, REFRESH_TIMEOUT)
        .await?;
    let body = json_body(&reply.body);
    Ok((reply, body))
}

impl Freecode {
    async fn exchange_code_inner(
        &self,
        http: &dyn OAuthHttp,
        code: &str,
        pkce: Option<&Pkce>,
        port: u16,
        secret: Option<&str>,
    ) -> Result<TokenSet> {
        let origins = origins()?;
        let secret = secret
            .ok_or_else(|| oauth_error("missing Freecode flow key"))
            .and_then(FlowSecret::decode)?;
        let pkce = pkce.ok_or_else(|| oauth_error("invalid_pkce"))?;
        let redirect_uri = format!("http://127.0.0.1:{port}/callback");
        // Browser exchange probes server time first (`pe` -> `Se`).
        let probe_url = format!("{}{TIME_PATH}", origins.auth);
        if let Ok(reply) = http.head_with_timeout(&probe_url, &[], PROBE_TIMEOUT).await {
            if (200..300).contains(&reply.status) {
                server_clock().observe_server_time(&reply);
            }
        }
        let token_url = format!("{}{TOKEN_PATH}", origins.auth);
        let headers = open_request_headers(
            &secret.key,
            &secret.installation,
            "POST",
            &token_url,
            None,
            Some("application/x-www-form-urlencoded"),
            &[],
        )?;
        let header_pairs = pairs(&headers);
        let form = [
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT),
            ("code", code),
            ("code_verifier", pkce.verifier()),
            ("redirect_uri", redirect_uri.as_str()),
        ];
        let reply = http
            .post_form_with_timeout(&token_url, &header_pairs, &form, REQUEST_TIMEOUT)
            .await?;
        let body = json_body(&reply.body);
        if !(200..300).contains(&reply.status) {
            return Err(signed_in_auth_error(reply.status, &reply, &body, true));
        }
        let tokens = tokens_from_grant_with_installation(
            &body,
            &secret.key,
            None,
            Some(&secret.installation),
        )?;
        // `be` validates the grant by reading the session with the just-issued token.
        self.verify_session_identity(http, &origins, &tokens, &secret.key, true)
            .await?;
        Ok(tokens)
    }

    async fn device_start_inner(
        &self,
        http: &dyn OAuthHttp,
    ) -> Result<(DeviceAuthorization, Option<String>)> {
        let origins = origins()?;
        let secret = FlowSecret::new()?;
        let url = format!("{}{DEVICE_PATH}", origins.auth);
        let headers = open_request_headers(
            &secret.key,
            &secret.installation,
            "POST",
            &url,
            None,
            Some("application/json"),
            &[],
        )?;
        let body = json!({
            "client_id": CLIENT,
            "scope": SCOPE,
            "resource": origins.api,
        });
        let reply = http
            .post_json_with_timeout(&url, &pairs(&headers), body.to_string(), REQUEST_TIMEOUT)
            .await?;
        let parsed = json_body(&reply.body);
        if !(200..300).contains(&reply.status) {
            return Err(signed_in_auth_error(reply.status, &reply, &parsed, true));
        }
        let device_code = trimmed_string(parsed.get("device_code"));
        let user_code = trimmed_string(parsed.get("user_code"));
        let verification_uri = parsed
            .get("verification_uri")
            .and_then(Value::as_str)
            .and_then(validated_web_url);
        let verification_uri_complete = parsed
            .get("verification_uri_complete")
            .and_then(Value::as_str)
            .and_then(validated_web_url);
        let interval = positive_int(parsed.get("interval")).unwrap_or(5);
        let expires_in = positive_int(parsed.get("expires_in"));
        let (Some(verification_uri), Some(expires_in)) = (verification_uri, expires_in) else {
            return Err(oauth_error("invalid_auth_response"));
        };
        if device_code.is_empty() || user_code.is_empty() {
            return Err(oauth_error("invalid_auth_response"));
        }
        // `lt` records server time from the device-code response when it carries the header.
        server_clock().observe_server_time(&reply);
        let encoded = secret.encode()?;
        let authorization = DeviceAuthorization {
            device_code: json!({"device": device_code, "secret": encoded}).to_string(),
            user_code,
            verification_uri,
            verification_uri_complete,
            expires_in: Duration::from_secs(expires_in.min(3600)),
            interval: Duration::from_secs(interval.clamp(1, 3600)),
        };
        Ok((authorization, Some(encoded)))
    }

    async fn device_poll_inner(
        &self,
        http: &dyn OAuthHttp,
        authorization: &DeviceAuthorization,
        _secret: Option<&str>,
    ) -> Result<DevicePoll> {
        let origins = origins()?;
        let state = parse_device_state(authorization)?;
        let url = format!("{}{TOKEN_PATH}", origins.auth);
        let headers = open_request_headers(
            &state.secret.key,
            &state.secret.installation,
            "POST",
            &url,
            None,
            Some("application/x-www-form-urlencoded"),
            &[],
        )?;
        let form = [
            ("grant_type", GRANT_DEVICE),
            ("device_code", state.device.as_str()),
            ("client_id", CLIENT),
        ];
        let reply = http
            .post_form_with_timeout(&url, &pairs(&headers), &form, REQUEST_TIMEOUT)
            .await?;
        let body = json_body(&reply.body);
        let poll = poll_device(reply.status, &reply, &body, &state.secret)?;
        match &poll {
            DevicePoll::Success(tokens) => {
                self.verify_session_identity(http, &origins, tokens, &state.secret.key, true)
                    .await?;
            }
            DevicePoll::Failed { .. } => {}
            _ => {}
        }
        Ok(poll)
    }

    async fn refresh_inner(
        &self,
        http: &dyn OAuthHttp,
        refresh_token: &str,
        previous: &TokenSet,
    ) -> Result<TokenSet> {
        let origins = origins()?;
        let key = key_from_tokens(previous)?;
        let installation = installation_id_for(previous);
        let url = format!("{}{TOKEN_PATH}", origins.auth);
        let mut network_failed = false;
        let mut reply_body =
            match refresh_attempt(http, &url, refresh_token, &key, installation).await {
                Ok(reply) => reply,
                Err(_) => {
                    network_failed = true;
                    refresh_attempt(http, &url, refresh_token, &key, installation)
                        .await
                        .map_err(|_| {
                            oauth_failure(
                                super::refresh::FailureClass::Transient,
                                "freecode",
                                "auth_network_unavailable: refresh request failed",
                            )
                        })?
                }
            };
        // Clock-skew retry: the server accepted a server-time header and rejected the DPoP proof.
        if reply_body.0.status == 400
            && reply_body.1.get("error").and_then(Value::as_str) == Some("invalid_dpop_proof")
            && reply_body.1.get("dpop_reason").and_then(Value::as_str) == Some("clock_skew")
            && server_clock().observe_server_time(&reply_body.0)
        {
            reply_body = refresh_attempt(http, &url, refresh_token, &key, installation).await?;
        }
        // One retry after a network failure when the grant is reported invalid (the server may
        // have processed the rotation before the connection dropped).
        if !(200..300).contains(&reply_body.0.status)
            && clean_code(reply_body.1.get("error")).as_deref() == Some("invalid_grant")
            && network_failed
        {
            tokio::time::sleep(REFRESH_RETRY_DELAY).await;
            reply_body = refresh_attempt(http, &url, refresh_token, &key, installation).await?;
        }
        let (reply, body) = reply_body;
        if !(200..300).contains(&reply.status) {
            let error = signed_in_auth_error(reply.status, &reply, &body, false);
            let permanent = clean_code(body.get("error")).as_deref() == Some("invalid_grant");
            return Err(oauth_failure(
                if permanent {
                    super::refresh::FailureClass::Permanent
                } else {
                    super::refresh::FailureClass::Transient
                },
                "freecode",
                error,
            ));
        }
        tokens_from_grant(&body, &key, Some(refresh_token))
            .map(|mut refreshed| {
                // Preserve the account's installation id across token refreshes.
                if let Some(existing) = previous
                    .extra
                    .get(INSTALLATION_FIELD)
                    .and_then(Value::as_str)
                    .filter(|id| valid_installation_id(id))
                {
                    refreshed.extra.insert(
                        INSTALLATION_FIELD.into(),
                        Value::String(existing.to_owned()),
                    );
                }
                refreshed
            })
            .map_err(|_| {
                oauth_failure(
                    super::refresh::FailureClass::Transient,
                    "freecode",
                    "invalid_auth_response: refresh response validation failed",
                )
            })
    }

    async fn verify_session_identity(
        &self,
        http: &dyn OAuthHttp,
        origins: &Origins,
        tokens: &TokenSet,
        key: &DpopKey,
        sign_in: bool,
    ) -> Result<SessionUser> {
        let url = format!("{}{SESSION_PATH}", origins.api);
        let installation = installation_id_for(tokens);
        let headers = open_request_headers(
            key,
            installation,
            "GET",
            &url,
            Some(&tokens.access_token),
            None,
            &[],
        )?;
        let reply = http
            .get_with_timeout(&url, &pairs(&headers), REQUEST_TIMEOUT)
            .await?;
        let body = json_body(&reply.body);
        if !(200..300).contains(&reply.status) {
            return Err(signed_in_auth_error(reply.status, &reply, &body, sign_in));
        }
        let Some(user) = parse_session(&body) else {
            return Err(oauth_error("invalid_session: HTTP 401"));
        };
        Ok(user)
    }

    async fn account_identity_inner(
        &self,
        http: &dyn OAuthHttp,
        tokens: &TokenSet,
    ) -> Result<AccountIdentity> {
        let origins = origins()?;
        let key = key_from_tokens(tokens)?;
        let user = self
            .verify_session_identity(http, &origins, tokens, &key, false)
            .await?;
        Ok(AccountIdentity {
            id: user.id,
            label: user.name,
            email: Some(user.email),
            plan: Some("free".to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{KeyPair, UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
    use std::collections::HashMap;

    fn decode_machine_identity(header: &str) -> Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap()
    }

    fn snapshot_fixture(machine_id: &str, uuid: &str, macs: &[&str]) -> RawSnapshot {
        RawSnapshot {
            machine_id: machine_id.to_owned(),
            system_manufacturer: "ACME".to_owned(),
            system_model: "Box 1".to_owned(),
            system_serial: "SN-123".to_owned(),
            system_uuid: uuid.to_owned(),
            cpu_manufacturer: "AMD".to_owned(),
            cpu_brand: "AMD Ryzen 9 5900XT 16-Core Processor".to_owned(),
            cpu_cores: 32,
            cpu_physical_cores: 32,
            os_platform: "linux".to_owned(),
            os_distro: "Debian GNU/Linux 13 (trixie)".to_owned(),
            os_arch: "x64".to_owned(),
            os_hostname: "staging".to_owned(),
            runtime_node_version: String::new(),
            runtime_platform: "darwin".to_owned(),
            runtime_arch: "arm64".to_owned(),
            runtime_shell: "bash".to_owned(),
            runtime_cpu_count: 32,
            runtime_memory_bucket_gib: 32,
            mac_addresses: macs.iter().map(|mac| (*mac).to_owned()).collect(),
            interface_count: 3,
        }
    }

    #[test]
    fn origins_validate_and_strip_like_the_client() {
        assert_eq!(
            normalize_origin("https://api.freecode.sh/").unwrap(),
            "https://api.freecode.sh"
        );
        assert_eq!(
            normalize_origin(" http://127.0.0.1:8787/ ").unwrap(),
            "http://127.0.0.1:8787"
        );
        assert_eq!(
            normalize_origin("http://localhost:8787/base/").unwrap(),
            "http://localhost:8787/base"
        );
        assert_eq!(
            normalize_origin("http://[::1]:8787").unwrap(),
            "http://[::1]:8787"
        );
        for bad in [
            "http://example.com",
            "ftp://api.freecode.sh",
            "https://user:pass@api.freecode.sh",
            "https://api.freecode.sh?x=1",
            "https://api.freecode.sh#frag",
            "not a url",
        ] {
            assert!(normalize_origin(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn dpop_proof_binds_key_method_url_and_access_token() {
        let key = DpopKey::generate().unwrap();
        let jwk = key.to_jwk();
        let signed = proof(
            &jwk,
            "POST",
            "https://api.freecode.sh/api/workspace/inference/v1/messages?ignored=1",
            Some("test-token"),
        )
        .unwrap();
        let parts: Vec<_> = signed.split('.').collect();
        assert_eq!(parts.len(), 3);
        let hdr: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(hdr["typ"], "dpop+jwt");
        assert_eq!(hdr["alg"], "ES256");
        assert_eq!(hdr["jwk"]["x"], jwk["x"]);
        assert_eq!(claims["htm"], "POST");
        assert_eq!(
            claims["htu"],
            "https://api.freecode.sh/api/workspace/inference/v1/messages"
        );
        assert_eq!(
            claims["ath"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(b"test-token"))
        );
        let keypair = keypair_from_jwk(&key).unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, keypair.public_key().as_ref())
            .verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            )
            .unwrap();
        assert_ne!(
            signed,
            proof(
                &jwk,
                "POST",
                "https://api.freecode.sh/x",
                Some("test-token")
            )
            .unwrap()
        );
        assert!(proof(&jwk, "POST", "https://user@api.freecode.sh/x", None).is_err());
    }

    #[test]
    fn credential_round_trips_fcv3_and_accepts_legacy_pkcs8() {
        let key = DpopKey::generate().unwrap();
        let encoded = encode_credential("refresh-token", &key);
        assert!(encoded.starts_with("fcv3:"));
        let parsed = decode_credential(&encoded).unwrap();
        assert_eq!(parsed.refresh_token, "refresh-token");
        assert_eq!(parsed.key, key);

        let pkcs8 =
            EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
                .unwrap();
        let legacy = URL_SAFE_NO_PAD.encode(pkcs8.as_ref());
        let converted = DpopKey::from_legacy_pkcs8(&legacy).unwrap();
        let keypair = keypair_from_jwk(&converted).unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.encode(&keypair.public_key().as_ref()[1..33]),
            converted.x
        );
    }

    #[test]
    fn machine_identity_matches_desktop_encoding_and_filters_signals() {
        let header = machine_identity_header_from_raw(snapshot_fixture(
            "0123456789abcdef0123456789abcdef",
            "5f0e7c62-1234-4abc-9def-001122334455",
            &["2c:f0:5d:74:69:e3", "2c:f0:5d:74:69:e3"],
        ))
        .unwrap();
        let payload = decode_machine_identity(&header);
        assert_eq!(payload["q"], "strong");
        assert_eq!(payload["v"], 1);
        assert_eq!(payload["c"]["mac"].as_array().unwrap().len(), 1);
        assert_eq!(clean_signal("  Unknown "), "");
        assert_eq!(clean_signal("000000"), "");
        assert_eq!(clean_signal("  ACME   Box  "), "ACME Box");
        assert_eq!(
            hardware_uuid(&clean_signal("11111111-1111-1111-1111-111111111111")),
            ""
        );
        assert_eq!(
            hardware_uuid(&clean_signal("03000200-0400-0500-0006-000700080009")),
            ""
        );
        assert!(valid_mac("2c:f0:5d:74:69:e3"));
        assert!(!valid_mac("00:00:00:00:00:00"));
    }

    #[test]
    fn weak_identity_uses_mac_quality_and_absent_weak_becomes_weak() {
        let medium =
            machine_identity_header_from_raw(snapshot_fixture("", "", &["2c:f0:5d:74:69:e3"]))
                .unwrap();
        let payload = decode_machine_identity(&medium);
        assert_eq!(payload["q"], "medium");
        assert_eq!(payload["c"]["mac"].as_array().unwrap().len(), 1);
        let weak = machine_identity_header_from_raw(snapshot_fixture("", "", &[])).unwrap();
        assert_eq!(decode_machine_identity(&weak)["q"], "weak");
    }

    #[test]
    fn login_mints_distinct_installation_ids_and_headers_use_them() {
        let key = DpopKey::generate().unwrap();
        let body = serde_json::json!({
            "access_token": "tok_example_access",
            "refresh_token": "tok_example_refresh",
            "expires_in": 3600
        });
        let first = tokens_from_grant(&body, &key, None).unwrap();
        let second = tokens_from_grant(&body, &key, None).unwrap();
        let first_id = first
            .extra
            .get(INSTALLATION_FIELD)
            .and_then(Value::as_str)
            .unwrap();
        let second_id = second
            .extra
            .get(INSTALLATION_FIELD)
            .and_then(Value::as_str)
            .unwrap();
        assert!(valid_installation_id(first_id));
        assert!(valid_installation_id(second_id));
        assert_ne!(first_id, second_id);

        let headers = headers_for(
            &first,
            "POST",
            "https://api.freecode.sh/api/workspace/inference/v1/messages",
        )
        .unwrap();
        let sent = headers
            .iter()
            .find(|(name, _)| name.as_str() == INSTALLATION_HEADER)
            .and_then(|(_, val)| val.to_str().ok())
            .unwrap();
        assert_eq!(sent, first_id);

        // Legacy tokens without a per-account id fall back to the host installation id.
        let mut legacy = first.clone();
        legacy.extra.remove(INSTALLATION_FIELD);
        assert_eq!(installation_id_for(&legacy), installation_id());
    }

    #[test]
    fn installation_id_persists_privately_and_ignores_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let first = installation_id_in(dir);
        let second = installation_id_in(dir);
        assert!(valid_installation_id(&first));
        assert_eq!(first, second);
        let path = installation_path_from_home(dir);
        let stored: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["version"], 1);
        assert_eq!(stored["installationId"], first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::remove_file(&path).unwrap();
        fs::write(&path, "{\"version\":1,\"installationId\":\"bad\"}").unwrap();
        let replaced = installation_id_in(dir);
        assert!(valid_installation_id(&replaced));

        let other = tempfile::tempdir().unwrap();
        let target = other.path().join("outside.json");
        fs::write(
            &target,
            format!("{{\"version\":1,\"installationId\":\"{replaced}\"}}\n"),
        )
        .unwrap();
        let link_path = installation_path_from_home(other.path());
        fs::create_dir_all(link_path.parent().unwrap()).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&target, &link_path).unwrap();
            let generated = installation_id_in(other.path());
            assert!(valid_installation_id(&generated));
            assert_eq!(
                fs::read_to_string(&target).unwrap().matches("h1_").count(),
                1
            );
        }
    }

    type RecordedCall = (String, String, HashMap<String, String>);

    struct RecordingHttp {
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl RecordingHttp {
        fn new() -> Self {
            Self {
                calls: Mutex::new(Vec::new()),
            }
        }

        fn record(&self, method: &str, url: &str, headers: &[(&str, &str)]) {
            let captured = headers
                .iter()
                .map(|(name, value)| (name.to_ascii_lowercase(), (*value).to_owned()))
                .collect();
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), url.to_owned(), captured));
        }

        fn reply(&self, url: &str) -> HttpReply {
            let body = if url.ends_with(TIME_PATH) {
                String::new()
            } else if url.ends_with(DEVICE_PATH) {
                json!({
                    "device_code": "device-1",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": "https://auth.freecode.sh/device",
                    "expires_in": 600,
                    "interval": 5
                })
                .to_string()
            } else if url.ends_with(TOKEN_PATH) {
                json!({
                    "access_token": "tok_example_access",
                    "refresh_token": "tok_example_refresh",
                    "expires_in": 3600
                })
                .to_string()
            } else if url.ends_with(SESSION_PATH) {
                json!({
                    "user": {"id": "user_1", "name": "Tester", "email": "tester@example.com"},
                    "session": {"expiresAt": "2030-01-02T03:04:05.000Z"}
                })
                .to_string()
            } else {
                String::new()
            };
            HttpReply {
                status: 200,
                body,
                content_type: None,
                headers: Vec::new(),
                redirected: false,
            }
        }

        fn installation_for(&self, url_suffix: &str) -> String {
            let calls = self.calls.lock().unwrap();
            calls
                .iter()
                .find(|(_, url, _)| url.ends_with(url_suffix))
                .and_then(|(_, _, headers)| headers.get(INSTALLATION_HEADER).cloned())
                .unwrap_or_else(|| panic!("no request to {url_suffix}"))
        }
    }

    #[async_trait]
    impl OAuthHttp for RecordingHttp {
        async fn post_form(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            _pairs: &[(&str, &str)],
        ) -> Result<HttpReply> {
            self.record("POST", url, headers);
            Ok(self.reply(url))
        }
        async fn post_json(
            &self,
            url: &str,
            headers: &[(&str, &str)],
            _body: String,
        ) -> Result<HttpReply> {
            self.record("POST", url, headers);
            Ok(self.reply(url))
        }
        async fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            self.record("GET", url, headers);
            Ok(self.reply(url))
        }
        async fn head(&self, url: &str, headers: &[(&str, &str)]) -> Result<HttpReply> {
            self.record("HEAD", url, headers);
            Ok(self.reply(url))
        }
    }

    #[tokio::test]
    async fn browser_login_presents_one_installation_id_across_token_and_session() {
        let pkce = Pkce::generate();
        let secret = FlowSecret::new().unwrap();
        let encoded = secret.encode().unwrap();
        let http = RecordingHttp::new();
        let tokens = Freecode
            .exchange_code_inner(&http, "code-1", Some(&pkce), 1460, Some(&encoded))
            .await
            .unwrap();
        let token_installation = http.installation_for(TOKEN_PATH);
        let session_installation = http.installation_for(SESSION_PATH);
        assert_eq!(token_installation, secret.installation);
        assert_eq!(session_installation, secret.installation);
        assert_eq!(
            tokens.extra.get(INSTALLATION_FIELD).and_then(Value::as_str),
            Some(secret.installation.as_str())
        );

        // Two separate browser attempts mint different installation ids.
        let other = FlowSecret::new().unwrap();
        assert_ne!(other.installation, secret.installation);
        let url_first = Freecode
            .authorization_url_with_secret(&"A".repeat(43), Some(&pkce), 1460)
            .unwrap();
        let url_second = Freecode
            .authorization_url_with_secret(&"B".repeat(43), Some(&pkce), 1461)
            .unwrap();
        let first_id = FlowSecret::decode(url_first.1.as_deref().unwrap())
            .unwrap()
            .installation;
        let second_id = FlowSecret::decode(url_second.1.as_deref().unwrap())
            .unwrap()
            .installation;
        assert!(valid_installation_id(&first_id));
        assert!(valid_installation_id(&second_id));
        assert_ne!(first_id, second_id);
    }

    #[tokio::test]
    async fn device_login_presents_one_installation_id_from_start_through_session() {
        let http = RecordingHttp::new();
        let (authorization, secret) = Freecode.device_start_inner(&http).await.unwrap();
        let secret = FlowSecret::decode(secret.as_deref().unwrap()).unwrap();
        assert_eq!(http.installation_for(DEVICE_PATH), secret.installation);
        // The poll carries the same secret inside the opaque device authorization.
        let poll = Freecode
            .device_poll_inner(&http, &authorization, None)
            .await
            .unwrap();
        let DevicePoll::Success(tokens) = poll else {
            panic!("expected a completed device login");
        };
        assert_eq!(http.installation_for(TOKEN_PATH), secret.installation);
        assert_eq!(http.installation_for(SESSION_PATH), secret.installation);
        assert_eq!(
            tokens.extra.get(INSTALLATION_FIELD).and_then(Value::as_str),
            Some(secret.installation.as_str())
        );
    }

    #[tokio::test]
    async fn refresh_presents_and_preserves_the_accounts_installation_id() {
        let start = FlowSecret::new().unwrap();
        let mut previous = tokens_from_grant_with_installation(
            &json!({
                "access_token": "tok_old",
                "refresh_token": "tok_example_refresh",
                "expires_in": 3600
            }),
            &start.key,
            None,
            Some(&start.installation),
        )
        .unwrap();
        let http = RecordingHttp::new();
        let refreshed = Freecode
            .refresh_inner(&http, "tok_example_refresh", &previous)
            .await
            .unwrap();
        assert_eq!(http.installation_for(TOKEN_PATH), start.installation);
        assert_eq!(
            refreshed
                .extra
                .get(INSTALLATION_FIELD)
                .and_then(Value::as_str),
            Some(start.installation.as_str())
        );
        // A legacy credential with no stored installation id still refreshes, falling back to
        // the host installation id rather than failing.
        previous.extra.remove(INSTALLATION_FIELD);
        let legacy_http = RecordingHttp::new();
        let refreshed = Freecode
            .refresh_inner(&legacy_http, "tok_example_refresh", &previous)
            .await
            .unwrap();
        assert_eq!(legacy_http.installation_for(TOKEN_PATH), installation_id());
        assert!(refreshed.extra.get(INSTALLATION_FIELD).is_none());
    }

    #[test]
    fn headers_include_proof_and_identity() {
        let key = DpopKey::generate().unwrap();
        let tokens = TokenSet {
            access_token: "access".into(),
            refresh_token: None,
            expires_at: crate::ids::Millis(0),
            scopes: Vec::new(),
            token_type: "DPoP".into(),
            extra: [(KEY_FIELD.to_owned(), key.to_jwk())].into_iter().collect(),
        };
        let headers = checklist(
            &headers_for(
                &tokens,
                "POST",
                "https://api.freecode.sh/api/workspace/inference/v1/messages",
            )
            .unwrap(),
        );
        let expected_version = client_version();
        assert_eq!(headers.get("accept").unwrap(), "application/json");
        assert_eq!(headers.get("authorization").unwrap(), "DPoP access");
        assert_eq!(headers.get("dpop").unwrap().split('.').count(), 3);
        assert!(headers.contains_key("x-freecode-installation"));
        assert!(headers.contains_key("x-freecode-machine-identity"));
        assert_eq!(
            headers.get("user-agent").unwrap(),
            &format!("FreeCode/{expected_version}")
        );
        assert_eq!(headers.get("x-freecode-version").unwrap(), &expected_version);
        assert_eq!(headers.get("x-freecode-platform").unwrap(), node_platform());
        assert_eq!(
            headers.get("x-freecode-device-label").unwrap(),
            client_device_label()
        );
        let raw = host_raw_snapshot();
        assert_eq!(raw.runtime_platform, raw.os_platform);
        assert_eq!(raw.runtime_arch, raw.os_arch);
    }

    #[test]
    fn models_request_includes_accept_and_ember_fallback() {
        let key = DpopKey::generate().unwrap();
        let tokens = TokenSet {
            access_token: "access".into(),
            refresh_token: None,
            expires_at: crate::ids::Millis(0),
            scopes: Vec::new(),
            token_type: "DPoP".into(),
            extra: [(KEY_FIELD.to_owned(), key.to_jwk())].into_iter().collect(),
        };
        let (url, headers) = models_request(&tokens).unwrap();
        assert!(url.ends_with(MODELS_PATH), "{url}");
        let map: HashMap<String, String> = headers
            .into_iter()
            .map(|(k, v)| (k.to_ascii_lowercase(), v))
            .collect();
        assert_eq!(map.get("accept").map(String::as_str), Some("application/json"));
        assert_eq!(
            map.get(EMBER_FALLBACK_HEADER).map(String::as_str),
            Some("1")
        );
        assert_eq!(map.get("authorization").map(String::as_str), Some("DPoP access"));
        assert_eq!(map.get("x-freecode-platform").map(String::as_str), Some(node_platform()));
        assert_eq!(
            map.get("x-freecode-device-label").map(String::as_str),
            Some(client_device_label())
        );
    }

    #[test]
    fn inference_headers_match_desktop_wire_shape() {
        let empty = http::HeaderMap::new();
        let base = checklist(&inference_headers("free", &empty));
        assert_eq!(base.get("user-agent").unwrap(), INFERENCE_USER_AGENT);
        assert_eq!(base.get("accept").unwrap(), "application/json");
        assert_eq!(base.get("accept-encoding").unwrap(), "identity");
        assert_eq!(base.get(SURFACE_HEADER).unwrap(), SURFACE_DESKTOP);
        assert_eq!(base.get(DESKTOP_FUNDED_CATALOG_HEADER).unwrap(), "1");
        assert!(valid_conversation_id(
            base.get(CONVERSATION_HEADER).unwrap()
        ));
        let created_at = base.get(CONVERSATION_CREATED_AT_HEADER).unwrap();
        assert!(!created_at.is_empty() && created_at.bytes().all(|b| b.is_ascii_digit()));
        assert!(!base.contains_key(EMBER_FALLBACK_HEADER));
        assert!(!base.contains_key(UTILITY_MODEL_HEADER));

        let mut incoming = http::HeaderMap::new();
        incoming.insert(
            CONVERSATION_HEADER,
            HeaderValue::from_static("ses_abc123-xyz"),
        );
        incoming.insert(
            CONVERSATION_CREATED_AT_HEADER,
            HeaderValue::from_static("1766865000000"),
        );
        incoming.insert(EMBER_TURN_HEADER, HeaderValue::from_static("msg_turn1"));
        let ember = checklist(&inference_headers(EMBER_MODEL, &incoming));
        assert_eq!(ember.get(CONVERSATION_HEADER).unwrap(), "ses_abc123-xyz");
        assert_eq!(
            ember.get(CONVERSATION_CREATED_AT_HEADER).unwrap(),
            "1766865000000"
        );
        assert_eq!(ember.get(EMBER_FALLBACK_HEADER).unwrap(), "1");
        assert_eq!(ember.get(EMBER_TURN_HEADER).unwrap(), "msg_turn1");

        // Invalid conversation and non-numeric created-at are replaced with fresh valid values.
        let mut bad = http::HeaderMap::new();
        bad.insert(CONVERSATION_HEADER, HeaderValue::from_static("-bad/id"));
        bad.insert(
            CONVERSATION_CREATED_AT_HEADER,
            HeaderValue::from_static("not-a-timestamp"),
        );
        bad.insert(UTILITY_MODEL_HEADER, HeaderValue::from_static("1"));
        let sanitized = checklist(&inference_headers("freecode/muse-ember", &bad));
        assert!(valid_conversation_id(
            sanitized.get(CONVERSATION_HEADER).unwrap()
        ));
        assert_ne!(sanitized.get(CONVERSATION_HEADER).unwrap(), "-bad/id");
        let sanitized_ts = sanitized.get(CONVERSATION_CREATED_AT_HEADER).unwrap();
        assert!(!sanitized_ts.is_empty() && sanitized_ts.bytes().all(|b| b.is_ascii_digit()));
        assert_eq!(sanitized.get(UTILITY_MODEL_HEADER).unwrap(), "1");
        assert_eq!(sanitized.get(EMBER_FALLBACK_HEADER).unwrap(), "1");
        assert!(!sanitized.contains_key(EMBER_TURN_HEADER));

        // Chromium's transport headers match the captured desktop app wire verbatim.
        for headers in [&base, &ember, &sanitized] {
            assert_eq!(headers.get("sec-fetch-site").unwrap(), "none");
            assert_eq!(headers.get("sec-fetch-mode").unwrap(), "no-cors");
            assert_eq!(headers.get("sec-fetch-dest").unwrap(), "empty");
            assert_eq!(headers.get("accept-language").unwrap(), "en-US");
            assert_eq!(headers.get(INFERENCE_PROGRESS_HEADER).unwrap(), "1");
            assert_eq!(headers.get(RESUMABLE_HEADER).unwrap(), "1");
            assert!(!headers.contains_key(ACCOUNT_TURN_HEADER));
        }

        // Caller-supplied UUIDv4 account turn slots are forwarded; nothing is fabricated.
        let mut with_turn = http::HeaderMap::new();
        let turn_id = "681f3ece-fb04-4432-b69c-9e6405a9271f";
        with_turn.insert(ACCOUNT_TURN_HEADER, HeaderValue::from_static(turn_id));
        let forwarded = checklist(&inference_headers("free", &with_turn));
        assert_eq!(forwarded.get(ACCOUNT_TURN_HEADER).unwrap(), turn_id);
    }

    fn checklist(headers: &[(HeaderName, HeaderValue)]) -> HashMap<String, String> {
        headers
            .iter()
            .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
            .collect()
    }

    #[test]
    fn poll_distinguishes_waiting_denied_and_rotating_credentials() {
        let secret = FlowSecret::new().unwrap();
        let key = &secret.key;
        let reply = |status: u16, body: &str| HttpReply {
            status,
            body: body.to_owned(),
            content_type: None,
            headers: Vec::new(),
            redirected: false,
        };
        let pending = json_body(r#"{"error":"authorization_pending"}"#);
        assert_eq!(
            poll_device(400, &reply(400, ""), &pending, &secret).unwrap(),
            DevicePoll::Waiting {
                interval_seconds: 5,
                slow_down: false
            }
        );
        let slow = json_body(r#"{"error":"slow_down"}"#);
        assert_eq!(
            poll_device(400, &reply(400, ""), &slow, &secret).unwrap(),
            DevicePoll::Waiting {
                interval_seconds: 10,
                slow_down: true
            }
        );
        let denied = json_body(r#"{"error":"access_denied"}"#);
        assert_eq!(
            poll_device(400, &reply(400, ""), &denied, &secret).unwrap(),
            DevicePoll::AccessDenied
        );
        let success =
            json_body(r#"{"access_token":"access","refresh_token":"refresh","expires_in":3600}"#);
        let DevicePoll::Success(tokens) =
            poll_device(200, &reply(200, ""), &success, &secret).unwrap()
        else {
            panic!()
        };
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(
            tokens
                .extra
                .get(KEY_FIELD)
                .and_then(|v| v.get("d").and_then(Value::as_str)),
            Some(key.d.as_str())
        );
        assert_eq!(
            tokens.extra.get(INSTALLATION_FIELD).and_then(Value::as_str),
            Some(secret.installation.as_str())
        );
    }

    #[test]
    fn session_and_error_mapping_follow_the_capture() {
        let body = json_body(
            r#"{"user":{"id":" user_1 ","name":"","email":" User@Example.COM ","image":"http://127.0.0.1:1/a.png"},"session":{"expiresAt":"2030-01-02T03:04:05.000Z"}}"#,
        );
        let user = parse_session(&body).unwrap();
        assert_eq!(user.id, "user_1");
        assert_eq!(user.name, "user");
        assert_eq!(user.email, "user@example.com");
        assert_eq!(user.image.as_deref(), Some("http://127.0.0.1:1/a.png"));
        assert!(parse_session(&json_body(
            r#"{"user":{"id":"x","email":"x@y.co"},"session":{"expiresAt":"not a date"}}"#
        ))
        .is_none());

        let reply = HttpReply {
            status: 401,
            body: String::new(),
            content_type: None,
            headers: vec![("x-freecode-request-id".into(), "req_1".into())],
            redirected: false,
        };
        let error = signed_in_auth_error(401, &reply, &json_body("{}"), true).to_string();
        assert!(error.contains("invalid_session"));
        assert!(error.contains("request_id=req_1"));
    }

    #[test]
    fn authorize_url_matches_the_client_query_order() {
        let origins = Origins {
            auth: "https://auth.freecode.sh".into(),
            api: "https://api.freecode.sh".into(),
        };
        let pkce = Pkce::generate();
        let state = "A".repeat(43);
        let url = authorize_url(&origins, &state, &pkce, "http://127.0.0.1:1455/callback").unwrap();
        let prefix = "https://auth.freecode.sh/api/auth/oauth2/authorize?client_id=freecode-cli&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fcallback&state=";
        assert!(url.starts_with(prefix), "{url}");
        assert!(url.contains("&code_challenge_method=S256&scope=openid%20profile%20email%20offline_access%20freecode%3Ainference&resource=https%3A%2F%2Fapi.freecode.sh"));
        assert!(authorize_url(&origins, &state, &pkce, "http://localhost:1455/callback").is_err());
        assert!(authorize_url(&origins, "short", &pkce, "http://127.0.0.1:1455/callback").is_err());
    }
}
