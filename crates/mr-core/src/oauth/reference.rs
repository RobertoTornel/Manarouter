use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use aes_gcm::aead::consts::U16;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::aes::Aes256;
use aes_gcm::AesGcm;
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

const CIPHER_PREFIX: &str = "enc:v1:";

const STATIC_SALT: &[u8] = b"omniroute-field-encryption-v1";

const SCRYPT_LOG_N: u8 = 14;
const SCRYPT_R: u32 = 8;
const SCRYPT_P: u32 = 1;
const KEY_LEN: usize = 32;

type Nonce16 = aes_gcm::Nonce<U16>;

type OmniCipher = AesGcm<Aes256, U16>;

#[derive(Clone, PartialEq, Eq)]
pub enum StoredField {
    Absent,
    Plain(String),
    Encrypted(String),
}

impl fmt::Debug for StoredField {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Absent => f.write_str("Absent"),
            Self::Plain(value) => write!(f, "Plain(***(redacted, {} bytes))", value.len()),
            Self::Encrypted(value) => write!(f, "Encrypted(***(redacted, {} bytes))", value.len()),
        }
    }
}

impl StoredField {
    pub fn classify(value: Option<&str>) -> Self {
        match value {
            None | Some("") => Self::Absent,
            Some(v) if v.starts_with(CIPHER_PREFIX) => Self::Encrypted(v.to_owned()),
            Some(v) => Self::Plain(v.to_owned()),
        }
    }

    pub fn is_present(&self) -> bool {
        !matches!(self, Self::Absent)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct DecryptedToken {
    value: String,
    fingerprint: String,
}

impl DecryptedToken {
    pub fn new(value: String) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(value.as_bytes());
        let digest = hasher.finalize();
        let fingerprint = digest[..6].iter().map(|b| format!("{b:02x}")).collect();
        Self { value, fingerprint }
    }

    pub fn expose(&self) -> &str {
        &self.value
    }

    pub fn fingerprint(&self) -> &str {
        &self.fingerprint
    }

    pub fn len(&self) -> usize {
        self.value.len()
    }

    pub fn is_empty(&self) -> bool {
        self.value.is_empty()
    }
}

impl fmt::Debug for DecryptedToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecryptedToken")
            .field(
                "value",
                &format_args!("***(redacted, {} bytes)", self.value.len()),
            )
            .field("fingerprint", &self.fingerprint)
            .finish()
    }
}

pub struct ReferenceKey {
    primary: [u8; KEY_LEN],
    legacy: [u8; KEY_LEN],
}

impl fmt::Debug for ReferenceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReferenceKey")
            .field("primary", &"***(redacted)")
            .field("legacy", &"***(redacted)")
            .finish()
    }
}

impl ReferenceKey {
    pub fn from_secret(secret: &str) -> Result<Self> {
        if secret.trim().is_empty() {
            return Err(Error::InvalidState(
                "reference storage encryption key is empty; set STORAGE_ENCRYPTION_KEY in the \
                 reference .env before migrating"
                    .into(),
            ));
        }
        let primary = derive(secret, STATIC_SALT)?;
        let dynamic = Sha256::digest(secret.as_bytes());
        let legacy = derive(secret, &dynamic[..16])?;
        Ok(Self { primary, legacy })
    }

    pub fn from_env_file(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|e| {
            Error::InvalidState(format!(
                "cannot read the reference .env at {}: {e}",
                path.display()
            ))
        })?;
        let secret = parse_env_value(&text, "STORAGE_ENCRYPTION_KEY").ok_or_else(|| {
            Error::InvalidState(format!(
                "{} has no STORAGE_ENCRYPTION_KEY assignment; if the reference was run without \
                 encryption its tokens are plaintext and no key is needed",
                path.display()
            ))
        })?;
        Self::from_secret(&secret)
    }

    pub fn decrypt(&self, stored: &StoredField) -> Result<Option<DecryptedToken>> {
        let ciphertext = match stored {
            StoredField::Absent => return Ok(None),
            StoredField::Plain(value) => return Ok(Some(DecryptedToken::new(value.clone()))),
            StoredField::Encrypted(value) => value,
        };

        let (iv, body, tag) = split_ciphertext(ciphertext)?;
        for key in [&self.primary, &self.legacy] {
            let cipher = OmniCipher::new_from_slice(key)
                .map_err(|_| Error::InvalidState("reference key length is not 32 bytes".into()))?;
            let mut sealed = body.clone();
            sealed.extend_from_slice(&tag);
            if let Ok(plain) = cipher.decrypt(Nonce16::from_slice(&iv), sealed.as_ref()) {
                let text = String::from_utf8(plain).map_err(|_| {
                    Error::InvalidState(
                        "a reference credential decrypted to bytes that are not UTF-8".into(),
                    )
                })?;
                return Ok(Some(DecryptedToken::new(text)));
            }
        }
        Err(Error::InvalidState(
            "a reference credential could not be decrypted with either the current or the legacy \
             key derivation; STORAGE_ENCRYPTION_KEY does not match the key that encrypted this \
             database"
                .into(),
        ))
    }
}

fn split_ciphertext(value: &str) -> Result<(Vec<u8>, Vec<u8>, Vec<u8>)> {
    let body = value.strip_prefix(CIPHER_PREFIX).ok_or_else(|| {
        Error::InvalidState("a reference credential lacks the enc:v1: prefix".into())
    })?;
    let parts: Vec<&str> = body.split(':').collect();
    if parts.len() != 3 {
        return Err(Error::InvalidState(format!(
            "a reference credential has {} colon-separated parts, expected 3 (iv:ciphertext:tag)",
            parts.len()
        )));
    }
    let decode = |s: &str, what: &str| {
        decode_hex(s).ok_or_else(|| {
            Error::InvalidState(format!(
                "a reference credential has a malformed {what} field"
            ))
        })
    };
    let iv = decode(parts[0], "initialisation vector")?;
    if iv.len() != 16 {
        return Err(Error::InvalidState(format!(
            "a reference credential has a {}-byte nonce, expected 16",
            iv.len()
        )));
    }
    Ok((
        iv,
        decode(parts[1], "ciphertext")?,
        decode(parts[2], "authentication tag")?,
    ))
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(s.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn derive(secret: &str, salt: &[u8]) -> Result<[u8; KEY_LEN]> {
    let params = scrypt::Params::new(SCRYPT_LOG_N, SCRYPT_R, SCRYPT_P, KEY_LEN)
        .map_err(|e| Error::InvalidState(format!("scrypt parameters rejected: {e}")))?;
    let mut out = [0u8; KEY_LEN];
    scrypt::scrypt(secret.as_bytes(), salt, &params, &mut out)
        .map_err(|e| Error::InvalidState(format!("scrypt derivation failed: {e}")))?;
    Ok(out)
}

pub fn parse_env_value(text: &str, name: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix(name) else {
            continue;
        };
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let value = rest.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(value);
        if !unquoted.is_empty() {
            return Some(unquoted.to_owned());
        }
    }
    None
}

#[derive(Debug, Clone)]
pub struct ReferenceConnection {
    pub id: String,
    pub provider: String,
    pub auth_type: String,
    pub is_active: bool,
    pub email: Option<String>,
    pub access_token: Option<DecryptedToken>,
    pub refresh_token: Option<DecryptedToken>,
    pub id_token: Option<DecryptedToken>,
    pub api_key: Option<DecryptedToken>,
    pub expires_at_ms: Option<i64>,
    pub provider_data: serde_json::Value,
}

impl ReferenceConnection {
    pub fn credential_fingerprint(&self) -> Option<String> {
        let source = self
            .refresh_token
            .as_ref()
            .or(self.access_token.as_ref())
            .or(self.api_key.as_ref())?;
        Some(source.fingerprint().to_owned())
    }
}

pub struct ReferenceDb {
    connection: rusqlite::Connection,
}

impl fmt::Debug for ReferenceDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReferenceDb").finish_non_exhaustive()
    }
}

impl ReferenceDb {
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let connection = rusqlite::Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| {
            Error::Store(format!(
                "cannot open the reference database at {}: {e}",
                path.display()
            ))
        })?;
        Ok(Self { connection })
    }

    pub fn has_provider_connections(&self) -> Result<bool> {
        let count: i64 = self
            .connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' \
                 AND name = 'provider_connections'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| Error::Store(format!("cannot inspect the reference schema: {e}")))?;
        Ok(count > 0)
    }

    pub fn connections(&self, key: Option<&ReferenceKey>) -> Result<Vec<ReferenceConnection>> {
        let mut statement = self
            .connection
            .prepare(
                "SELECT id, provider, auth_type, is_active, email, access_token, refresh_token, \
                 id_token, api_key, token_expires_at, provider_specific_data \
                 FROM provider_connections",
            )
            .map_err(|e| Error::Store(format!("cannot read reference connections: {e}")))?;

        let rows = statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, Option<String>>(7)?,
                    row.get::<_, Option<String>>(8)?,
                    row.get::<_, Option<String>>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            })
            .map_err(|e| Error::Store(format!("cannot query reference connections: {e}")))?;

        let mut out = Vec::new();
        for row in rows {
            let (
                id,
                provider,
                auth_type,
                is_active,
                email,
                access,
                refresh,
                id_token,
                api_key,
                expires,
                provider_data,
            ) = row.map_err(|e| Error::Store(format!("cannot read a reference row: {e}")))?;

            let context = RowContext {
                id: &id,
                provider: &provider,
                key,
            };
            let access_token = decrypt_field(context, access)?;
            let refresh_token = decrypt_field(context, refresh)?;
            let id_token = decrypt_field(context, id_token)?;
            let api_key = decrypt_field(context, api_key)?;

            out.push(ReferenceConnection {
                id,
                provider,
                auth_type: auth_type.unwrap_or_else(|| "apikey".into()),
                is_active: is_active.unwrap_or(1) != 0,
                email,
                access_token,
                refresh_token,
                id_token,
                api_key,
                expires_at_ms: expires.as_deref().and_then(parse_reference_instant),
                provider_data: provider_data
                    .as_deref()
                    .and_then(|s| serde_json::from_str(s).ok())
                    .unwrap_or(serde_json::Value::Null),
            });
        }
        Ok(out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceModel {
    pub id: String,
    pub label: Option<String>,
    pub output_token_limit: Option<u32>,
    pub input_token_limit: Option<u32>,
    pub supported_efforts: Vec<String>,
}

impl ReferenceModel {
    const EFFORT_SUFFIXES: [&'static str; 7] =
        ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

    pub fn effort_variant_of<'a>(&self, siblings: &'a [ReferenceModel]) -> Option<&'a str> {
        if !self.supported_efforts.is_empty() {
            return None;
        }
        let (prefix, suffix) = self.id.rsplit_once('-')?;
        let declared_by_a_sibling = siblings
            .iter()
            .any(|s| s.supported_efforts.iter().any(|e| e == suffix));
        if !declared_by_a_sibling && !Self::EFFORT_SUFFIXES.contains(&suffix) {
            return None;
        }
        siblings
            .iter()
            .find(|s| s.id == prefix)
            .map(|s| s.id.as_str())
    }
}

impl ReferenceDb {
    pub fn synced_models(&self) -> Result<HashMap<String, Vec<ReferenceModel>>> {
        let exists: i64 = self
            .connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table' AND name='key_value'",
                [],
                |row| row.get(0),
            )
            .map_err(|e| Error::Store(format!("cannot inspect the reference schema: {e}")))?;
        if exists == 0 {
            return Ok(HashMap::new());
        }
        let mut statement = self
            .connection
            .prepare("SELECT key, value FROM key_value WHERE namespace = 'syncedAvailableModels'")
            .map_err(|e| Error::Store(format!("cannot read reference model lists: {e}")))?;
        let rows = statement
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| Error::Store(format!("cannot query reference model lists: {e}")))?;
        let mut out = HashMap::new();
        for row in rows {
            let (key, value) = row.map_err(|e| Error::Store(format!("cannot read a row: {e}")))?;
            let parsed = serde_json::from_str::<serde_json::Value>(&value)
                .ok()
                .and_then(|outer| match outer {
                    serde_json::Value::String(inner) => serde_json::from_str(&inner).ok(),
                    other => Some(other),
                });
            let entries: Vec<ReferenceModel> = parsed
                .as_ref()
                .and_then(|v| v.as_array())
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            let id = item.get("id")?.as_str()?;
                            if id.is_empty() {
                                return None;
                            }
                            let label = item
                                .get("name")
                                .and_then(|n| n.as_str())
                                .filter(|n| !n.is_empty() && *n != id)
                                .map(str::to_owned);
                            let output_token_limit = item
                                .get("outputTokenLimit")
                                .and_then(|v| v.as_u64())
                                .filter(|v| *v > 0 && *v <= u32::MAX as u64)
                                .map(|v| v as u32);
                            let input_token_limit = item
                                .get("inputTokenLimit")
                                .and_then(|v| v.as_u64())
                                .filter(|v| *v > 0 && *v <= u32::MAX as u64)
                                .map(|v| v as u32);
                            let supported_efforts = item
                                .get("supportedThinkingEfforts")
                                .and_then(|v| v.as_array())
                                .map(|items| {
                                    items
                                        .iter()
                                        .filter_map(|e| e.as_str())
                                        .map(str::to_owned)
                                        .collect()
                                })
                                .unwrap_or_default();
                            Some(ReferenceModel {
                                id: id.to_owned(),
                                label,
                                output_token_limit,
                                input_token_limit,
                                supported_efforts,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if !entries.is_empty() {
                out.insert(key, entries);
            }
        }
        Ok(out)
    }
}

#[derive(Clone, Copy)]
struct RowContext<'a> {
    id: &'a str,
    provider: &'a str,
    key: Option<&'a ReferenceKey>,
}

fn decrypt_field(context: RowContext<'_>, value: Option<String>) -> Result<Option<DecryptedToken>> {
    match StoredField::classify(value.as_deref()) {
        StoredField::Absent => Ok(None),
        StoredField::Plain(plain) => Ok(Some(DecryptedToken::new(plain))),
        StoredField::Encrypted(ciphertext) => match context.key {
            Some(key) => key.decrypt(&StoredField::Encrypted(ciphertext)),
            None => Err(Error::InvalidState(format!(
                "reference connection {} has an encrypted {} credential but no \
                 STORAGE_ENCRYPTION_KEY was found; add the reference .env or pass --db next to it",
                context.id, context.provider
            ))),
        },
    }
}

fn parse_reference_instant(value: &str) -> Option<i64> {
    let parsed =
        time::OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339).ok()?;
    Some((parsed.unix_timestamp_nanos() / 1_000_000) as i64)
}

#[derive(Debug, Clone)]
pub struct ReferencePaths {
    pub data_dir: PathBuf,
    pub database: PathBuf,
    pub env_file: PathBuf,
}

impl ReferencePaths {
    pub fn under_home(home: &Path) -> Self {
        let data_dir = home.join(".omniroute");
        Self {
            database: data_dir.join("storage.sqlite"),
            env_file: data_dir.join(".env"),
            data_dir,
        }
    }

    pub fn discover() -> Self {
        match std::env::var_os("HOME") {
            Some(home) => Self::under_home(Path::new(&home)),
            None => Self::under_home(Path::new(".")),
        }
    }
}
