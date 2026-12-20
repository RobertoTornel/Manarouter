//! Freecode device authorization and proof-of-possession credentials.
//!
//! The installed desktop client uses a device grant, with an ES256 DPoP key bound to
//! both the refresh token and inference requests. The private key remains in the vault.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use http::{HeaderName, HeaderValue};
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    flow::Http, header, oauth_error, AccountIdentity, DeviceAuthorization, DevicePoll,
    OAuthPlatform, Pkce, RedirectPorts, TokenSet,
};
use crate::config::config_dir;
use crate::error::Result;

const AUTH: &str = "https://auth.freecode.sh";
const API: &str = "https://api.freecode.sh";
const TOKEN_URL: &str = "https://auth.freecode.sh/api/auth/oauth2/token";
const INFERENCE_URL: &str = "https://api.freecode.sh/api/workspace/inference/v1/messages";
/// Authenticated model catalogue used by the desktop client.
pub const MODELS_URL: &str = "https://api.freecode.sh/api/workspace/funded-models";
const KEY_FIELD: &str = "freecode_dpop_key";
const CLIENT: &str = "freecode-cli";
const VERSION: &str = "0.1.0-rc.2024";
const USER_AGENT: &str = "FreeCode/0.1.0-rc.2024";
const INSTALLATION_VERSION: u64 = 1;
const INSTALLATION_HEADER: &str = "x-freecode-installation";
const MACHINE_IDENTITY_HEADER: &str = "x-freecode-machine-identity";
const RUNTIME_NODE_VERSION: &str = "v24.22.0";
const CLIENT_HEADERS: [(&str, &str); 5] = [
    ("User-Agent", USER_AGENT),
    ("x-freecode-version", VERSION),
    ("x-freecode-platform", "linux"),
    ("x-freecode-architecture", "x64"),
    ("x-freecode-device-label", "Free Code on Linux"),
];

pub struct Freecode;

struct IdentityHeaders {
    installation: &'static str,
    machine: Option<&'static str>,
}

impl IdentityHeaders {
    fn current() -> Self {
        Self {
            installation: installation_id(),
            machine: machine_identity_header(),
        }
    }

    fn pairs(&self) -> Vec<(&'static str, &'static str)> {
        let mut headers: Vec<_> = CLIENT_HEADERS.to_vec();
        headers.push((INSTALLATION_HEADER, self.installation));
        if let Some(machine) = self.machine {
            headers.push((MACHINE_IDENTITY_HEADER, machine));
        }
        headers
    }
}

fn installation_path(dir: &Path) -> PathBuf {
    dir.join("freecode").join("installation.json")
}

fn valid_installation_id(id: &str) -> bool {
    id.strip_prefix("h1_").is_some_and(|hex| {
        hex.len() == 64
            && hex
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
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

fn installation_id_in(dir: &Path) -> String {
    let path = installation_path(dir);
    if let Some(existing) = read_installation_id(&path) {
        return existing;
    }
    let fresh = new_installation_id();
    let _ = write_installation_id(&path, &fresh);
    fresh
}

fn installation_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| installation_id_in(&config_dir()))
        .as_str()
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
        let mac = clean_signal(mac);
        if !mac.is_empty() {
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

fn keypair(pkcs8: &str) -> Result<EcdsaKeyPair> {
    let der = URL_SAFE_NO_PAD
        .decode(pkcs8)
        .map_err(|_| oauth_error("invalid Freecode signing key"))?;
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &SystemRandom::new())
        .map_err(|_| oauth_error("invalid Freecode signing key"))
}

fn new_key() -> Result<String> {
    let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
        .map_err(|_| oauth_error("could not generate Freecode signing key"))?;
    Ok(URL_SAFE_NO_PAD.encode(key.as_ref()))
}

/// Produce an RFC 9449 proof for the precise HTTP method and URL being sent.
pub fn proof(key: &str, method: &str, url: &str, token: Option<&str>) -> Result<String> {
    let uri: http::Uri = url
        .parse()
        .map_err(|_| oauth_error("invalid Freecode request URL"))?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| oauth_error("missing Freecode URL scheme"))?;
    let authority = uri
        .authority()
        .ok_or_else(|| oauth_error("missing Freecode URL host"))?;
    if !matches!(scheme, "http" | "https") || authority.as_str().contains('@') {
        return Err(oauth_error("invalid Freecode request URL"));
    }
    let htu = format!("{}://{}{}", scheme, authority, uri.path());
    let key = keypair(key)?;
    let public = key.public_key().as_ref();
    if public.len() != 65 || public[0] != 4 {
        return Err(oauth_error("invalid Freecode public key"));
    }
    let hdr = json!({"typ":"dpop+jwt","alg":"ES256","jwk":{"kty":"EC","crv":"P-256","x":URL_SAFE_NO_PAD.encode(&public[1..33]),"y":URL_SAFE_NO_PAD.encode(&public[33..65])}});
    let mut claims = json!({"htm":method.to_ascii_uppercase(),"htu":htu,"iat":crate::ids::Millis::now().as_millis() / 1000,"jti":Uuid::new_v4().to_string()});
    if let Some(token) = token {
        claims["ath"] = json!(URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes())));
    }
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(hdr.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .sign(&SystemRandom::new(), input.as_bytes())
        .map_err(|_| oauth_error("could not sign Freecode request"))?;
    Ok(format!(
        "{}.{}",
        input,
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

fn request_headers_with_identity(
    tokens: &TokenSet,
    method: &str,
    url: &str,
    installation: &str,
    machine: Option<&str>,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    let key = tokens
        .extra_str(KEY_FIELD)
        .ok_or_else(|| oauth_error("Freecode signing key is missing"))?;
    let signed = proof(key, method, url, Some(&tokens.access_token))?;
    let authorization = header("authorization", &format!("DPoP {}", tokens.access_token))
        .ok_or_else(|| oauth_error("invalid Freecode access token"))?;
    let proof = header("dpop", &signed).ok_or_else(|| oauth_error("invalid Freecode proof"))?;
    let mut headers = vec![authorization, proof];
    if let Some(header) = header(INSTALLATION_HEADER, installation) {
        headers.push(header);
    }
    if let Some(machine) = machine {
        if let Some(header) = header(MACHINE_IDENTITY_HEADER, machine) {
            headers.push(header);
        }
    }
    Ok(headers)
}

/// Bind the authorization, proof, and device identity to the actual request.
pub fn request_headers(
    tokens: &TokenSet,
    method: &str,
    url: &str,
) -> Result<Vec<(HeaderName, HeaderValue)>> {
    request_headers_with_identity(
        tokens,
        method,
        url,
        installation_id(),
        machine_identity_header(),
    )
}

fn credentials(body: &str, key: &str) -> Result<TokenSet> {
    let value: Value =
        serde_json::from_str(body).map_err(|_| oauth_error("invalid Freecode token response"))?;
    let access = value
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| oauth_error("Freecode token response has no access token"))?;
    let refresh = value
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| oauth_error("Freecode token response has no refresh token"))?;
    let expires = value.get("expires_in").and_then(Value::as_i64).unwrap_or(0);
    let mut tokens = TokenSet::new(access);
    tokens.refresh_token = Some(refresh.to_owned());
    tokens.expires_at = super::expires_at_from_secs(expires);
    tokens.token_type = "DPoP".into();
    tokens.extra.insert(KEY_FIELD.into(), json!(key));
    Ok(tokens)
}

fn parse_poll(status: u16, body: &str, key: &str) -> Result<DevicePoll> {
    if (200..300).contains(&status) {
        return credentials(body, key).map(DevicePoll::Success);
    }
    let value: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    Ok(match value.get("error").and_then(Value::as_str) {
        Some("authorization_pending") => DevicePoll::Pending,
        Some("slow_down") => DevicePoll::SlowDown,
        Some("access_denied") => DevicePoll::AccessDenied,
        Some("expired_token" | "invalid_grant") => DevicePoll::ExpiredToken,
        _ if status >= 500 => DevicePoll::Pending,
        _ => DevicePoll::Failed {
            message: format!("Freecode token endpoint returned HTTP {status}"),
        },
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
        "Sign in to Freecode using a device code."
    }
    fn begins_with_loopback(&self) -> bool {
        false
    }
    fn redirect_ports(&self) -> RedirectPorts {
        RedirectPorts {
            host: "",
            primary: 0,
            fallback: None,
            path: "",
        }
    }
    fn requires_pkce(&self) -> bool {
        false
    }
    fn validates_redirect_port(&self) -> bool {
        false
    }
    fn authorization_url(&self, _: &str, _: Option<&Pkce>, _: u16) -> Result<String> {
        Err(oauth_error("Freecode uses device authorization"))
    }
    async fn exchange_code(&self, _: &str, _: Option<&Pkce>, _: u16) -> Result<TokenSet> {
        Err(oauth_error("Freecode uses device authorization"))
    }
    async fn device_start(&self) -> Result<DeviceAuthorization> {
        let identity = IdentityHeaders::current();
        let headers = identity.pairs();
        let reply = Http::shared()?
            .post_json(
                &format!("{AUTH}/api/auth/device/code"),
                &headers,
                json!({"client_id":CLIENT,"scope":"openid profile email offline_access freecode:inference","resource":API}).to_string(),
            )
            .await?;
        if !(200..300).contains(&reply.status) {
            return Err(oauth_error(format!(
                "Freecode device authorization returned HTTP {}",
                reply.status
            )));
        }
        let body: Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("invalid Freecode device response"))?;
        let field = |key| {
            body.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| oauth_error("incomplete Freecode device response"))
        };
        let device = field("device_code")?;
        let key = new_key()?;
        Ok(DeviceAuthorization {
            // Kept only in the server-side OAuth session; the API exposes user_code and URI only.
            device_code: json!({"device":device,"key":key}).to_string(),
            user_code: field("user_code")?,
            verification_uri: field("verification_uri")?,
            verification_uri_complete: body
                .get("verification_uri_complete")
                .and_then(Value::as_str)
                .map(str::to_owned),
            expires_in: Duration::from_secs(
                body.get("expires_in")
                    .and_then(Value::as_u64)
                    .unwrap_or(600)
                    .min(3600),
            ),
            interval: Duration::from_secs(
                body.get("interval")
                    .and_then(Value::as_u64)
                    .unwrap_or(5)
                    .clamp(1, 60),
            ),
        })
    }
    async fn device_poll(&self, authorization: &DeviceAuthorization) -> Result<DevicePoll> {
        let state: Value = serde_json::from_str(&authorization.device_code)
            .map_err(|_| oauth_error("invalid Freecode device session"))?;
        let key = state
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| oauth_error("missing Freecode device key"))?;
        let device = state
            .get("device")
            .and_then(Value::as_str)
            .ok_or_else(|| oauth_error("missing Freecode device code"))?;
        let proof = proof(key, "POST", TOKEN_URL, None)?;
        let identity = IdentityHeaders::current();
        let mut headers = identity.pairs();
        headers.push(("DPoP", proof.as_str()));
        let reply = Http::shared()?
            .post_form(
                TOKEN_URL,
                &headers,
                &[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
                    ("device_code", device),
                    ("client_id", CLIENT),
                ],
            )
            .await?;
        parse_poll(reply.status, &reply.body, key)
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
        let key = previous
            .extra_str(KEY_FIELD)
            .ok_or_else(|| oauth_error("Freecode signing key is missing"))?;
        let proof = proof(key, "POST", TOKEN_URL, None)?;
        let identity = IdentityHeaders::current();
        let mut headers = identity.pairs();
        headers.push(("DPoP", proof.as_str()));
        let reply = Http::shared()?
            .post_form(
                TOKEN_URL,
                &headers,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", refresh_token),
                    ("client_id", CLIENT),
                ],
            )
            .await?;
        if !(200..300).contains(&reply.status) {
            return Err(oauth_error(format!(
                "Freecode refresh returned HTTP {}",
                reply.status
            )));
        }
        credentials(&reply.body, key)
    }
    async fn account_identity(&self, tokens: &TokenSet) -> Result<AccountIdentity> {
        let key = tokens
            .extra_str(KEY_FIELD)
            .ok_or_else(|| oauth_error("Freecode signing key is missing"))?;
        let url = format!("{API}/api/auth/get-session");
        let proof = proof(key, "GET", &url, Some(&tokens.access_token))?;
        let authorization = format!("DPoP {}", tokens.access_token);
        let identity = IdentityHeaders::current();
        let mut headers = identity.pairs();
        headers.push(("Authorization", authorization.as_str()));
        headers.push(("DPoP", proof.as_str()));
        let reply = Http::shared()?.get(&url, &headers).await?;
        if !(200..300).contains(&reply.status) {
            return Err(oauth_error(format!(
                "Freecode identity returned HTTP {}",
                reply.status
            )));
        }
        let value: Value = serde_json::from_str(&reply.body)
            .map_err(|_| oauth_error("invalid Freecode identity response"))?;
        let user = &value["user"];
        let id = user
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| oauth_error("Freecode identity has no user id"))?;
        let email = user.get("email").and_then(Value::as_str).map(str::to_owned);
        let label = user
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        Ok(AccountIdentity {
            id: id.into(),
            label,
            email,
            plan: None,
        })
    }
    fn apply_credential(&self, tokens: &TokenSet) -> Vec<(HeaderName, HeaderValue)> {
        request_headers(tokens, "POST", INFERENCE_URL).unwrap_or_default()
    }
    fn fingerprint_headers(&self) -> &'static [(&'static str, &'static str)] {
        &CLIENT_HEADERS
    }
    fn refresh_lead(&self) -> Duration {
        Duration::from_secs(300)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};
    #[test]
    fn proof_binds_key_method_url_and_access_token() {
        let key = new_key().unwrap();
        let signed = proof(
            &key,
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
        assert_eq!(claims["htm"], "POST");
        assert_eq!(claims["htu"], INFERENCE_URL);
        assert_eq!(
            claims["ath"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(b"test-token"))
        );
        let keypair = keypair(&key).unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, keypair.public_key().as_ref())
            .verify(
                format!("{}.{}", parts[0], parts[1]).as_bytes(),
                &URL_SAFE_NO_PAD.decode(parts[2]).unwrap(),
            )
            .unwrap();
        assert_ne!(
            signed,
            proof(&key, "POST", INFERENCE_URL, Some("test-token")).unwrap()
        );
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
            runtime_platform: "linux".to_owned(),
            runtime_arch: "x64".to_owned(),
            runtime_shell: "bash".to_owned(),
            runtime_cpu_count: 32,
            runtime_memory_bucket_gib: 32,
            mac_addresses: macs.iter().map(|mac| (*mac).to_owned()).collect(),
            interface_count: 3,
        }
    }

    fn decode_machine_identity(header: &str) -> Value {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).unwrap()).unwrap()
    }

    #[test]
    fn machine_identity_matches_desktop_encoding_and_filters_signals() {
        let header = machine_identity_header_from_raw(snapshot_fixture(
            "0123456789abcdef0123456789abcdef",
            "5f0e7c62-1234-4abc-9def-001122334455",
            &["2c:f0:5d:74:69:e3", "2c:f0:5d:74:69:e3"],
        ))
        .unwrap();
        assert_eq!(
            header,
            "eyJ2IjoxLCJmIjoiTllkU2RiUXcwLWdfd1g5anpJYUJCaXhxX28tZ08wRzRGc3ItdDV2d29FYyIsInEiOiJzdHJvbmciLCJjIjp7Im9zX21hY2hpbmUiOiJ6a3VLU25rZGtsSFJMOVo4Y0lFMXEtbEE0cmVrR3RjYUppTzM0ZmFEM1NRIiwiaGFyZHdhcmVfdXVpZCI6IkFHRTJqa29UZkI0LVVIaHdBZ2RmVFlrSG8xUVRsT29xcjNLbUh5SGNBeFEiLCJoYXJkd2FyZV9zZXJpYWwiOiJRODZpWXpEYUJadkZKLTNYNnN5S0tFNmotZXk4TFgxdW5kdzdYLTlKenk4IiwiaG9zdG5hbWUiOiJLQzFWUU5Vbnc1ejNXMkVmLVBUNDhrYzMwaHB0ck1UYm0wNndkQVZJTkYwIiwic3lzdGVtX3NoYXBlIjoiMFhkVGJmTUw0OHR3Ti1JU0Z0VmRCM1lmaTV6dGZ2bGg5aWtPVGdyNTRpOCIsIm1hYyI6WyJ0VThOU2VWUi1ZNlpoVHAwS3ozV0E2d18xaXVXWTFPNEc5N3JPcVY2Wl84Il19fQ"
        );
        assert_eq!(clean_signal("  Unknown "), "");
        assert_eq!(clean_signal("000000"), "");
        assert_eq!(clean_signal("  ACME   Box  "), "ACME Box");
        assert_eq!(solid_guid("11111111-1111-1111-1111-111111111111"), "");
        assert_eq!(solid_guid("03000200-0400-0500-0006-000700080009"), "");
        assert!(valid_mac("2c:f0:5d:74:69:e3"));
        assert!(!valid_mac("00:00:00:00:00:00"));
    }

    fn solid_guid(value: &str) -> String {
        hardware_uuid(&clean_signal(value))
    }

    #[test]
    fn weak_identity_uses_mac_quality_and_absent_weak_becomes_weak() {
        let medium =
            machine_identity_header_from_raw(snapshot_fixture("", "", &["2c:f0:5d:74:69:e3"]))
                .unwrap();
        let payload = decode_machine_identity(&medium);
        assert_eq!(payload["q"], "medium");
        assert_eq!(payload["v"], 1);
        assert_eq!(payload["c"]["mac"].as_array().unwrap().len(), 1);
        let weak = machine_identity_header_from_raw(snapshot_fixture("", "", &[])).unwrap();
        assert_eq!(decode_machine_identity(&weak)["q"], "weak");
    }

    #[test]
    fn installation_id_persists_privately_and_ignores_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let first = installation_id_in(dir);
        let second = installation_id_in(dir);
        assert!(valid_installation_id(&first));
        assert_eq!(first, second);
        let path = installation_path(dir);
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
        let link_path = installation_path(other.path());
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

    #[test]
    fn headers_include_proof_installation_and_machine_identity() {
        let tokens = TokenSet {
            access_token: "access".into(),
            refresh_token: None,
            expires_at: crate::ids::Millis(0),
            scopes: Vec::new(),
            token_type: "DPoP".into(),
            extra: [("freecode_dpop_key".to_owned(), json!(new_key().unwrap()))]
                .into_iter()
                .collect(),
        };
        let installation = "h1_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let headers = request_headers_with_identity(
            &tokens,
            "POST",
            INFERENCE_URL,
            installation,
            Some("machine"),
        )
        .unwrap();
        let map: std::collections::HashMap<_, _> = headers
            .into_iter()
            .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
            .collect();
        assert_eq!(map.get("authorization").unwrap(), "DPoP access");
        assert!(map.get("dpop").unwrap().split('.').count() == 3);
        assert_eq!(map.get("x-freecode-installation").unwrap(), installation);
        assert_eq!(map.get("x-freecode-machine-identity").unwrap(), "machine");
        let no_machine =
            request_headers_with_identity(&tokens, "POST", INFERENCE_URL, installation, None)
                .unwrap();
        assert!(!no_machine
            .iter()
            .any(|(name, _)| name.as_str() == MACHINE_IDENTITY_HEADER));
    }

    #[test]
    fn poll_distinguishes_pending_denied_and_rotating_credentials() {
        assert_eq!(
            parse_poll(400, r#"{"error":"authorization_pending"}"#, "key").unwrap(),
            DevicePoll::Pending
        );
        assert_eq!(
            parse_poll(400, r#"{"error":"access_denied"}"#, "key").unwrap(),
            DevicePoll::AccessDenied
        );
        let DevicePoll::Success(tokens) = parse_poll(
            200,
            r#"{"access_token":"access","refresh_token":"refresh","expires_in":3600}"#,
            "key",
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(tokens.refresh_token.as_deref(), Some("refresh"));
        assert_eq!(tokens.extra_str(KEY_FIELD), Some("key"));
    }
}
