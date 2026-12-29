use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::rental::{HuggingFaceToken, RentalAccount};

use crate::dialect::{InputModality, ReasoningLevel, WinnerFailMode};
use crate::error::{Error, Result};
use crate::ids::{OAuthCredentialId, ProviderId};
use crate::model::{Alias, ClientKey, Combo, KeyLimit, Provider};
use crate::quota::probe::{validate_probe_paths, QuotaProbeConfig};
use crate::{
    CONFIG_FORMAT_VERSION, DEFAULT_CONTROL_HOST, DEFAULT_CONTROL_PORT, DEFAULT_RELAY_HOST,
    DEFAULT_RELAY_PORT,
};

fn default_true() -> bool {
    true
}

pub fn is_loopback(host: &str) -> bool {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    match trimmed.parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        Err(_) => false,
    }
}

pub fn is_remote_exposed(host: &str) -> bool {
    !is_loopback(host)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RateLimitRetryConfig {
    pub enabled: bool,
    pub max_wait_ms: u64,
    pub max_stated_wait_ms: u64,
    pub poll_interval_ms: u64,
    pub max_total_hold_ms: u64,
}

impl Default for RateLimitRetryConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_wait_ms: 10_000,
            max_stated_wait_ms: 120_000,
            poll_interval_ms: 2_000,
            max_total_hold_ms: 120_000,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub format_version: u32,

    pub relay: Listener,

    pub control: ControlListener,

    pub providers: Vec<Provider>,

    pub combos: Vec<Combo>,

    pub aliases: Vec<Alias>,

    pub client_keys: Vec<ClientKey>,

    pub quota: QuotaConfig,

    pub rental_cooldown: RentalCooldownConfig,

    #[serde(rename = "quotaProbe", alias = "quota_probe")]
    pub quota_probe: QuotaProbeConfig,

    #[serde(rename = "rateLimitRetry", alias = "rate_limit_retry")]
    pub rate_limit_retry: RateLimitRetryConfig,

    #[serde(rename = "debugLogMessages", alias = "debug_log_messages")]
    pub debug_log_messages: bool,

    pub latency: LatencyConfig,

    pub routing: RoutingConfig,

    pub proxies: Vec<ProxyConfig>,

    pub people: Vec<PersonConfig>,

    pub proxy_strategy: ProxyStrategy,

    pub no_key_required: bool,

    pub allow_remote_without_key: bool,

    #[serde(default)]
    pub auto_start_rentals: bool,

    pub sync: SyncConfig,

    #[serde(default)]
    pub updates: UpdatesConfig,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rental_accounts: Vec<RentalAccount>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub huggingface_tokens: Vec<HuggingFaceToken>,

    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Listener {
    pub host: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
}

impl Default for Listener {
    fn default() -> Self {
        Self {
            host: DEFAULT_RELAY_HOST.to_string(),
            port: DEFAULT_RELAY_PORT,
            tls: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: String,
    pub key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ControlListener {
    pub host: String,
    pub port: u16,
    pub allow_remote_without_password: bool,
    pub password_hash: Option<String>,
    #[serde(default = "default_true")]
    pub require_password_for_cli: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
}

impl Default for ControlListener {
    fn default() -> Self {
        Self {
            host: DEFAULT_CONTROL_HOST.to_string(),
            port: DEFAULT_CONTROL_PORT,
            allow_remote_without_password: false,
            password_hash: None,
            require_password_for_cli: true,
            tls: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RentalCooldownConfig {
    pub enabled: bool,
    pub min_secs: u64,
    pub max_secs: u64,
    pub while_cooling: RentalCoolingAction,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum RentalCoolingAction {
    #[default]
    Hold,
    Reject,
}

impl Default for RentalCooldownConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            min_secs: 3 * 60 * 60,
            max_secs: 4 * 60 * 60,
            while_cooling: RentalCoolingAction::Hold,
        }
    }
}

impl RentalCooldownConfig {
    pub fn sample_secs(&self, roll: f64) -> u64 {
        let (low, high) = if self.min_secs <= self.max_secs {
            (self.min_secs, self.max_secs)
        } else {
            (self.max_secs, self.min_secs)
        };
        if high == low {
            return low;
        }
        let span = high - low;
        let clamped = if roll.is_finite() {
            roll.clamp(0.0, 1.0)
        } else {
            0.0
        };
        low + ((span as f64) * clamped) as u64
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct QuotaConfig {
    pub enabled: bool,
    pub live_signals_win: bool,
    pub default_cooldown_secs: u64,
    pub auth_failure_cooldown_secs: u64,
    pub failures_before_dead: u32,
    pub display: QuotaDisplayConfig,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for QuotaConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            live_signals_win: true,
            default_cooldown_secs: 60,
            auth_failure_cooldown_secs: 900,
            failures_before_dead: 3,
            display: QuotaDisplayConfig::default(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct QuotaDisplayConfig {
    pub mode: QuotaDisplayMode,
    pub chunks: u32,
    pub reset_on_load: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for QuotaDisplayConfig {
    fn default() -> Self {
        Self {
            mode: QuotaDisplayMode::default(),
            chunks: DEFAULT_QUOTA_CHUNKS,
            reset_on_load: false,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuotaDisplayMode {
    #[default]
    Chunks,
    Percentage,
}

pub const DEFAULT_QUOTA_CHUNKS: u32 = 20;

pub const MAX_QUOTA_CHUNKS: u32 = 200;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingConfig {
    pub default_reasoning_level: ReasoningLevel,
    pub defaults: RoutingDefaults,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for RoutingConfig {
    fn default() -> Self {
        Self {
            default_reasoning_level: ReasoningLevel::High,
            defaults: RoutingDefaults::default(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RoutingDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl RoutingDefaults {
    pub fn for_modality(&self, modality: InputModality) -> Option<&str> {
        match modality {
            InputModality::Text => None,
            InputModality::Image => self.image.as_deref(),
            InputModality::Audio => self.audio.as_deref(),
            InputModality::Video => self.video.as_deref(),
            InputModality::Pdf => self.pdf.as_deref(),
            InputModality::File => self.file.as_deref(),
        }
    }

    pub fn configured(&self) -> Vec<(InputModality, &str)> {
        [
            (InputModality::Image, self.image.as_deref()),
            (InputModality::Audio, self.audio.as_deref()),
            (InputModality::Video, self.video.as_deref()),
            (InputModality::Pdf, self.pdf.as_deref()),
            (InputModality::File, self.file.as_deref()),
        ]
        .into_iter()
        .filter_map(|(modality, model)| model.map(|model| (modality, model)))
        .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProxyConfig {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_ref: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub priority: i32,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ProxyConfig {
    pub const SUPPORTED_SCHEMES: [&'static str; 5] =
        ["http", "https", "socks4", "socks5", "socks5h"];

    pub fn scheme(&self) -> Option<String> {
        let (scheme, rest) = self.url.split_once("://")?;
        if scheme.is_empty() || rest.is_empty() {
            return None;
        }
        Some(scheme.to_ascii_lowercase())
    }

    pub fn authority(&self) -> Option<&str> {
        let (_, rest) = self.url.split_once("://")?;
        let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
        let rest = match rest.rsplit_once('@') {
            Some((_, host)) => host,
            None => rest,
        };
        if rest.is_empty() {
            None
        } else {
            Some(rest)
        }
    }

    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        match self.scheme() {
            None => problems.push(format!(
                "proxy {}: `url` must include a scheme (one of {})",
                self.id,
                Self::SUPPORTED_SCHEMES.join(", ")
            )),
            Some(scheme) => {
                if !Self::SUPPORTED_SCHEMES.contains(&scheme.as_str()) {
                    problems.push(format!(
                        "proxy {}: unsupported scheme `{scheme}` (expected one of {})",
                        self.id,
                        Self::SUPPORTED_SCHEMES.join(", ")
                    ));
                }
                match self.authority() {
                    None => problems.push(format!("proxy {}: `url` names no host", self.id)),
                    Some(authority) if !authority.contains(':') => problems.push(format!(
                        "proxy {}: `{authority}` must include a port",
                        self.id
                    )),
                    Some(_) => {}
                }
            }
        }
        problems
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PersonConfig {
    pub tag: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub proxy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl PersonConfig {
    pub fn new(tag: impl Into<String>, proxy: impl Into<String>) -> Self {
        Self {
            tag: tag.into(),
            aliases: Vec::new(),
            proxy: proxy.into(),
            label: None,
            extra: Map::new(),
        }
    }

    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.tag)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProxyStrategy {
    #[default]
    Priority,
    LeastUsed,
    Random,
    RoundRobin,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct LatencyConfig {
    pub prewarm: bool,
    pub pool_idle_secs: u64,
    pub pool_max_idle_per_host: usize,
    pub tcp_nodelay: bool,
    pub hedge_width: usize,
    pub hedge_window_ms: u64,
    pub hedge_max_requests: usize,
    pub snapshot_swap_budget_ms: u64,
    pub upstream_http2: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for LatencyConfig {
    fn default() -> Self {
        Self {
            prewarm: true,
            pool_idle_secs: 90,
            pool_max_idle_per_host: 4,
            tcp_nodelay: true,
            hedge_width: 3,
            hedge_window_ms: 400,
            hedge_max_requests: 4,
            snapshot_swap_budget_ms: 50,
            upstream_http2: true,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PeerEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    pub priority: u32,
    pub last_seen_at: Option<i64>,
    pub version: Option<String>,
    pub config_rev: u64,
}

impl Default for PeerEntry {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            url: String::new(),
            priority: 100,
            last_seen_at: None,
            version: None,
            config_rev: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum PeerRole {
    Lead,
    #[default]
    Member,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SyncConfig {
    pub instance_id: Option<String>,
    pub record_oplog: bool,
    pub enabled: bool,
    pub label: Option<String>,
    pub advertise_url: Option<String>,
    pub role: PeerRole,
    pub lead_peer_id: Option<String>,
    pub lead_url: Option<String>,
    pub lead_epoch: u64,
    pub config_rev: u64,
    pub sync_interval_secs: u64,
    pub failover_timeout_secs: u64,
    pub members: Vec<PeerEntry>,
}

impl Default for SyncConfig {
    fn default() -> Self {
        Self {
            instance_id: None,
            record_oplog: true,
            enabled: false,
            label: None,
            advertise_url: None,
            role: PeerRole::Member,
            lead_peer_id: None,
            lead_url: None,
            lead_epoch: 0,
            config_rev: 0,
            sync_interval_secs: 30,
            failover_timeout_secs: 90,
            members: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct UpdatesConfig {
    pub enabled: bool,
    pub repo: String,
    pub check_interval_secs: u64,
}

impl Default for UpdatesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            repo: "RobertoTornel/Manarouter".to_owned(),
            check_interval_secs: 3600,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            format_version: CONFIG_FORMAT_VERSION,
            relay: Listener::default(),
            control: ControlListener::default(),
            providers: Vec::new(),
            combos: Vec::new(),
            aliases: Vec::new(),
            client_keys: Vec::new(),
            quota: QuotaConfig::default(),
            rental_cooldown: RentalCooldownConfig::default(),
            quota_probe: QuotaProbeConfig::default(),
            rate_limit_retry: RateLimitRetryConfig::default(),
            debug_log_messages: false,
            latency: LatencyConfig::default(),
            routing: RoutingConfig::default(),
            proxies: Vec::new(),
            people: Vec::new(),
            proxy_strategy: ProxyStrategy::default(),
            no_key_required: false,
            allow_remote_without_key: false,
            auto_start_rentals: false,
            sync: SyncConfig::default(),
            updates: UpdatesConfig::default(),
            rental_accounts: Vec::new(),
            huggingface_tokens: Vec::new(),
            extra: Map::new(),
        }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MANAROUTER_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(xdg).join("manarouter");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home).join(".config").join("manarouter");
    }
    PathBuf::from(".manarouter")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("MANAROUTER_STATE_DIR") {
        return PathBuf::from(dir);
    }
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(xdg).join("manarouter");
    }
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("manarouter");
    }
    PathBuf::from(".manarouter")
}

pub fn snapshot_path() -> PathBuf {
    state_dir().join("routes.snapshot")
}

pub fn database_path() -> PathBuf {
    state_dir().join("state.sqlite")
}

pub const MAX_KNOWN_FORMAT_VERSION: u32 = CONFIG_FORMAT_VERSION + 1;

pub const LEGACY_DIALECT_SPELLINGS: &[(&str, &str)] = &[
    ("command-code", "command-code-go"),
    ("commandcode", "command-code-go"),
    ("cmd", "command-code-go"),
    ("openai", "open-ai"),
];

pub const MIGRATION_BACKUP_SUFFIX: &str = ".pre-migration.bak";

fn migrate_document(text: &str, path: &Path) -> Result<Option<String>> {
    let mut document: Value = serde_json::from_str(text)
        .map_err(|e| Error::Config(format!("{} is not valid config JSON: {e}", path.display())))?;

    let dialects = migrate_dialect_spellings(&mut document);
    let auths = migrate_legacy_auth(&mut document);
    let aliases = migrate_generated_aliases(&mut document);
    if dialects.is_empty() && auths.is_empty() && aliases == 0 {
        return Ok(None);
    }
    if !dialects.is_empty() {
        tracing::info!(
            count = dialects.len(),
            "rewrote legacy dialect spellings in the config"
        );
    }
    if !auths.is_empty() {
        tracing::info!(
            count = auths.len(),
            "rewrote legacy auth spellings in the config"
        );
    }
    if aliases > 0 {
        tracing::info!(
            count = aliases,
            "removed generated model aliases; bare model names now resolve only as aliases or combos"
        );
    }

    let mut json = serde_json::to_string_pretty(&document)
        .map_err(|e| Error::Config(format!("cannot serialise migrated config: {e}")))?;
    json.push('\n');
    Ok(Some(json))
}

pub fn migrate_generated_aliases(document: &mut Value) -> usize {
    let Some(aliases) = document.get_mut("aliases").and_then(Value::as_array_mut) else {
        return 0;
    };
    let before = aliases.len();
    aliases.retain(|alias| {
        let generated = matches!(alias.get("generated").and_then(Value::as_bool), Some(true));
        if !generated {
            return true;
        }
        let from = alias.get("from").and_then(Value::as_str).unwrap_or("");
        crate::rental::generated_alias_is_live(from)
    });
    before - aliases.len()
}

pub fn migrate_dialect_spellings(document: &mut Value) -> Vec<usize> {
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut rewritten = Vec::new();
    for (index, provider) in providers.iter_mut().enumerate() {
        let Some(dialect) = provider.get_mut("dialect") else {
            continue;
        };
        let Some(spelling) = dialect.as_str() else {
            continue;
        };
        let canonical = LEGACY_DIALECT_SPELLINGS
            .iter()
            .find_map(|(legacy, canonical)| {
                legacy.eq_ignore_ascii_case(spelling).then_some(*canonical)
            });
        let Some(canonical) = canonical else {
            continue;
        };
        *dialect = Value::String(canonical.to_string());
        rewritten.push(index);
    }
    rewritten
}

pub fn migrate_legacy_auth(document: &mut Value) -> Vec<usize> {
    let Some(providers) = document.get_mut("providers").and_then(Value::as_array_mut) else {
        return Vec::new();
    };
    let mut rewritten = Vec::new();
    for (index, provider) in providers.iter_mut().enumerate() {
        let Some(auth) = provider.get_mut("auth") else {
            continue;
        };
        let Value::String(spelling) = auth else {
            continue;
        };
        let object = match spelling.to_ascii_lowercase().as_str() {
            "bearer" => serde_json::json!({"type": "bearer"}),
            _ => continue,
        };
        *auth = object;
        rewritten.push(index);
    }
    rewritten
}

fn closest_variant<'a>(typed: &str, accepted: &[&'a str]) -> Option<&'a str> {
    let scored: Vec<(usize, &str)> = accepted
        .iter()
        .filter(|candidate| !candidate.is_empty())
        .map(|candidate| (edit_distance(typed, candidate), *candidate))
        .collect();
    let mut best: Option<(usize, &str)> = None;
    for (distance, candidate) in scored.iter().copied() {
        match best {
            Some((best_distance, _)) if distance >= best_distance => {}
            _ => best = Some((distance, candidate)),
        }
    }
    let (best_distance, best_candidate) = best?;
    let longest = typed.chars().count().max(best_candidate.chars().count());
    if best_distance * 3 > longest.max(1) {
        return None;
    }
    let second = scored
        .iter()
        .filter(|(_, candidate)| *candidate != best_candidate)
        .map(|(distance, _)| *distance)
        .min()
        .unwrap_or(usize::MAX);
    (second > best_distance).then_some(best_candidate)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() {
        return b.len();
    }
    if b.is_empty() {
        return a.len();
    }
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    let mut current = vec![0usize; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + cost);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[b.len()]
}

fn backup_before_migration(path: &Path, original: &str) -> Result<()> {
    let mut base = path.as_os_str().to_os_string();
    base.push(MIGRATION_BACKUP_SUFFIX);
    let mut target = PathBuf::from(base);
    let mut attempt = 1u32;
    while target.exists() {
        attempt += 1;
        let mut next = path.as_os_str().to_os_string();
        next.push(MIGRATION_BACKUP_SUFFIX);
        next.push(format!(".{attempt}"));
        target = PathBuf::from(next);
    }
    std::fs::write(&target, original.as_bytes()).map_err(|e| {
        Error::Config(format!(
            "cannot write the pre-migration backup {}: {e}; the config was left unchanged",
            target.display()
        ))
    })
}

fn write_config_atomically(path: &Path, json: &str) -> Result<()> {
    static TEMP_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let temp_name = format!(
        ".{}.{}.{}.tmp",
        file_name_of(path),
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    let tmp = match path.parent().filter(|p| !p.as_os_str().is_empty()) {
        Some(parent) => parent.join(temp_name),
        None => PathBuf::from(temp_name),
    };
    let written = (|| -> Result<()> {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| Error::Config(format!("cannot write {}: {e}", tmp.display())))?;
        f.write_all(json.as_bytes())
            .map_err(|e| Error::Config(format!("cannot write {}: {e}", tmp.display())))?;
        f.sync_all()
            .map_err(|e| Error::Config(format!("cannot flush {}: {e}", tmp.display())))?;
        std::fs::rename(&tmp, path)
            .map_err(|e| Error::Config(format!("cannot replace {}: {e}", path.display())))
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("config.json")
        .to_owned()
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ConfigProblem {
    pub code: String,
    pub detail: String,
    pub path: Option<String>,
    pub value: Option<serde_json::Value>,
    pub fix: Option<String>,
    pub find: Option<String>,
}

impl ConfigProblem {
    fn report(code: &str, detail: String) -> Self {
        Self {
            code: code.to_owned(),
            detail,
            path: None,
            value: None,
            fix: None,
            find: None,
        }
    }

    fn repair(
        code: &str,
        detail: String,
        path: String,
        value: serde_json::Value,
        fix: String,
        find: String,
    ) -> Self {
        Self {
            code: code.to_owned(),
            detail,
            path: Some(path),
            value: Some(value),
            fix: Some(fix),
            find: Some(find),
        }
    }
}

impl Config {
    pub fn apply_fix(path: impl AsRef<Path>, problem: &ConfigProblem) -> Result<Config> {
        let path = path.as_ref();
        let (Some(find), Some(value)) = (problem.find.as_deref(), problem.value.as_ref()) else {
            return Err(Error::Config(
                "this problem has no suggested fix; edit the configuration by hand".to_owned(),
            ));
        };
        let text = std::fs::read_to_string(path)
            .map_err(|e| Error::Config(format!("cannot read {}: {e}", path.display())))?;
        let replacement = match value {
            Value::String(s) => serde_json::to_string(s),
            other => serde_json::to_string(other),
        }
        .map_err(|e| Error::Config(format!("cannot serialise the fix: {e}")))?;

        let occurrences = text.matches(find).count();
        if occurrences != 1 {
            return Err(Error::Config(format!(
                "the text to replace ({find}) appears {occurrences} times in {}; refusing an ambiguous fix",
                path.display()
            )));
        }
        let repaired = text.replacen(find, &replacement, 1);

        let parsed = Self::from_json(&repaired, path)?;
        backup_before_migration(path, &text)?;
        write_config_atomically(path, &repaired)?;
        Ok(parsed)
    }

    pub fn problems(&self) -> Vec<ConfigProblem> {
        self.validate()
            .into_iter()
            .map(|detail| ConfigProblem::report("invalid_config", detail))
            .collect()
    }

    pub fn problems_from_error(error: &Error) -> Vec<ConfigProblem> {
        let Error::Config(message) = error else {
            return Vec::new();
        };
        let mut out = Vec::new();

        if let Some(rest) = message.split("unknown variant").nth(1) {
            let typed = rest.split('`').nth(1).unwrap_or_default().to_owned();
            if !typed.is_empty() {
                let accepted: Vec<&str> = rest
                    .split('`')
                    .skip(3)
                    .step_by(2)
                    .map(str::trim)
                    .filter(|v| !v.is_empty() && !v.starts_with("at line"))
                    .collect();
                let detail = if accepted.is_empty() {
                    format!(
                        "the configuration names {typed:?}, which this build does not recognise"
                    )
                } else {
                    format!(
                        "the configuration names {typed:?}, which this build does not recognise; it accepts {}",
                        accepted.join(", ")
                    )
                };
                let suggestion = closest_variant(&typed, &accepted);
                out.push(match suggestion {
                    Some(value) if !value.is_empty() => ConfigProblem::repair(
                        "unknown_variant",
                        detail,
                        String::new(),
                        serde_json::Value::String(value.to_owned()),
                        format!("replace {typed:?} with {value:?}"),
                        format!("{typed:?}"),
                    ),
                    _ => ConfigProblem::report("unknown_variant", detail),
                });
            }
        }

        if out.is_empty() {
            out.push(ConfigProblem::report("unreadable_config", message.clone()));
        }
        out
    }
    pub fn load_default() -> Result<Self> {
        Self::load(config_path())
    }

    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(Error::Config(format!(
                    "cannot read {}: {e}",
                    path.display()
                )));
            }
        };
        if text.trim().is_empty() {
            return Ok(Self::default());
        }
        let Some(migrated) = migrate_document(&text, path)? else {
            return Self::from_json(&text, path);
        };
        let config = Self::from_json(&migrated, path)?;
        if config.is_writable() {
            backup_before_migration(path, &text)?;
            write_config_atomically(path, &migrated)?;
        }
        Ok(config)
    }

    pub fn from_json(text: &str, path: &Path) -> Result<Self> {
        serde_json::from_str(text)
            .map_err(|e| Error::Config(format!("{} is not valid config JSON: {e}", path.display())))
    }

    pub fn to_json(&self) -> Result<String> {
        let mut s = serde_json::to_string_pretty(self)
            .map_err(|e| Error::Config(format!("cannot serialise config: {e}")))?;
        s.push('\n');
        Ok(s)
    }

    pub fn save(&self, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        if !self.is_writable() {
            return Err(Error::Config(format!(
                "refusing to save: this configuration is format_version {}, newer than this \
                 binary understands ({}). Upgrade manarouter, or copy the file aside to start \
                 from a fresh configuration",
                self.format_version, MAX_KNOWN_FORMAT_VERSION
            )));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| Error::Config(format!("cannot create {}: {e}", parent.display())))?;
            restrict_directory(parent)?;
        }
        let json = self.to_json()?;
        write_config_atomically(path, &json)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RemoveProviderReport {
    pub dropped_steps: usize,
    pub dropped_combos: Vec<String>,
    pub dropped_aliases: usize,
    pub cleared_defaults: usize,
    #[serde(skip)]
    pub oauth_refs: Vec<OAuthCredentialId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RenameProviderReport {
    pub old_id: String,
    pub new_id: String,
    pub updated_steps: usize,
    pub updated_aliases: usize,
    pub updated_defaults: usize,
    pub updated_keys: usize,
    #[serde(skip)]
    pub vault_renames: Vec<(String, String)>,
}

fn rewrite_provider_ref(value: &str, old_id: &str, new_id: &str) -> Option<String> {
    if value == old_id {
        return Some(new_id.to_owned());
    }
    let rest = value.strip_prefix(old_id)?.strip_prefix('/')?;
    Some(format!("{new_id}/{rest}"))
}

fn rewrite_provider_vault_ref(vault_ref: &str, old_id: &str, new_id: &str) -> Option<String> {
    let old_exact = crate::secret::provider_secret_id(old_id);
    if vault_ref == old_exact {
        return Some(crate::secret::provider_secret_id(new_id));
    }
    let old_prefix = format!("provider/{old_id}/");
    let rest = vault_ref.strip_prefix(&old_prefix)?;
    Some(format!("provider/{new_id}/{rest}"))
}

fn prune_combo_steps(
    combo: &mut Combo,
    mut remove_step: impl FnMut(&crate::model::ComboStep) -> bool,
) -> usize {
    let mut index_map: Vec<Option<u16>> = Vec::with_capacity(combo.steps.len());
    let mut next_steps = Vec::with_capacity(combo.steps.len());
    let mut dropped = 0usize;
    for step in combo.steps.drain(..) {
        if remove_step(&step) {
            index_map.push(None);
            dropped += 1;
        } else {
            index_map.push(u16::try_from(next_steps.len()).ok());
            next_steps.push(step);
        }
    }
    combo.steps = next_steps;
    if dropped == 0 {
        return 0;
    }

    if !combo.steps.is_empty() && !combo.steps.iter().any(|s| s.enabled) {
        combo.steps[0].enabled = true;
    }

    if !combo.hedge.participants.is_empty() {
        let mut remapped = Vec::with_capacity(combo.hedge.participants.len());
        for old_idx in &combo.hedge.participants {
            if let Some(Some(new_idx)) = index_map.get(*old_idx as usize) {
                if !remapped.contains(new_idx) {
                    remapped.push(*new_idx);
                }
            }
        }
        combo.hedge.participants = remapped;
    }

    if let WinnerFailMode::StableFallback { step } = combo.hedge.on_winner_fail {
        match index_map.get(step as usize).copied().flatten() {
            Some(new_idx) if combo.steps.get(new_idx as usize).is_some_and(|s| s.enabled) => {
                combo.hedge.on_winner_fail = WinnerFailMode::StableFallback { step: new_idx };
            }
            _ => {
                combo.hedge.on_winner_fail = WinnerFailMode::default();
            }
        }
    }

    if combo.hedge.enabled {
        let participants = combo.hedge.resolved_participants(combo.steps.len());
        let all_enabled = participants
            .iter()
            .all(|idx| combo.steps.get(*idx as usize).is_some_and(|s| s.enabled));
        if participants.len() < 2 || !all_enabled {
            combo.hedge.enabled = false;
        }
    }

    dropped
}

impl Config {
    pub fn remove_provider(&mut self, id: &str) -> Option<RemoveProviderReport> {
        let pos = self.providers.iter().position(|p| p.id.as_str() == id)?;
        let removed = self.providers.remove(pos);

        let mut report = RemoveProviderReport {
            oauth_refs: removed
                .accounts
                .iter()
                .filter_map(|a| a.oauth_ref.clone())
                .collect(),
            ..Default::default()
        };

        for combo in &mut self.combos {
            report.dropped_steps +=
                prune_combo_steps(combo, |s| s.combo.is_none() && s.provider.as_str() == id);
        }

        let mut dropped_combo_keys: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        loop {
            let mut newly_dropped: Vec<(String, String)> = Vec::new();
            self.combos.retain(|combo| {
                if combo.steps.is_empty() {
                    newly_dropped.push((combo.id.as_str().to_owned(), combo.name.clone()));
                    false
                } else {
                    true
                }
            });
            if newly_dropped.is_empty() {
                break;
            }
            for (cid, cname) in newly_dropped {
                report.dropped_combos.push(cname.clone());
                dropped_combo_keys.insert(cid);
                dropped_combo_keys.insert(cname);
            }
            for combo in &mut self.combos {
                report.dropped_steps += prune_combo_steps(combo, |s| {
                    s.combo
                        .as_deref()
                        .is_some_and(|target| dropped_combo_keys.contains(target))
                });
            }
        }

        let prefix = format!("{id}/");
        let before_aliases = self.aliases.len();
        self.aliases.retain(|a| {
            a.to != id
                && !a.to.starts_with(&prefix)
                && !dropped_combo_keys.contains(a.to.as_str())
        });
        report.dropped_aliases = before_aliases - self.aliases.len();

        for slot in [
            &mut self.routing.defaults.image,
            &mut self.routing.defaults.audio,
            &mut self.routing.defaults.video,
            &mut self.routing.defaults.pdf,
            &mut self.routing.defaults.file,
        ] {
            if slot.as_deref().is_some_and(|target| {
                target == id
                    || target.starts_with(&prefix)
                    || dropped_combo_keys.contains(target)
            }) {
                *slot = None;
                report.cleared_defaults += 1;
            }
        }

        for key in &mut self.client_keys {
            key.allow_models
                .retain(|m| m != id && !m.starts_with(&prefix));
            if !dropped_combo_keys.is_empty() {
                key.allow_combos
                    .retain(|c| !dropped_combo_keys.contains(c.as_str()));
            }
        }

        Some(report)
    }

    pub fn rename_provider(
        &mut self,
        old_id: &str,
        new_id: &str,
    ) -> Result<RenameProviderReport> {
        let new_id = new_id.trim();
        if new_id.is_empty() {
            return Err(Error::Config("provider id must not be empty".into()));
        }
        if new_id.contains('/') || new_id.contains(char::is_whitespace) {
            return Err(Error::Config(format!(
                "provider id {new_id:?} must not contain '/' or whitespace"
            )));
        }
        let pos = self
            .providers
            .iter()
            .position(|p| p.id.as_str() == old_id)
            .ok_or_else(|| Error::NotFound(format!("no provider with id {old_id}")))?;
        if old_id == new_id {
            return Ok(RenameProviderReport {
                old_id: old_id.to_owned(),
                new_id: new_id.to_owned(),
                ..Default::default()
            });
        }
        if self.providers.iter().any(|p| p.id.as_str() == new_id) {
            return Err(Error::Config(format!(
                "provider id {new_id:?} already exists"
            )));
        }

        let mut report = RenameProviderReport {
            old_id: old_id.to_owned(),
            new_id: new_id.to_owned(),
            ..Default::default()
        };

        let provider = &mut self.providers[pos];
        provider.id = ProviderId::from(new_id.to_owned());
        for account in &mut provider.accounts {
            if let Some(old_ref) = account.secret_ref.clone() {
                if let Some(new_ref) = rewrite_provider_vault_ref(&old_ref, old_id, new_id) {
                    account.secret_ref = Some(new_ref.clone());
                    report.vault_renames.push((old_ref, new_ref));
                }
            }
        }

        for combo in &mut self.combos {
            for step in &mut combo.steps {
                if step.combo.is_none() && step.provider.as_str() == old_id {
                    step.provider = ProviderId::from(new_id.to_owned());
                    report.updated_steps += 1;
                }
            }
        }

        for alias in &mut self.aliases {
            if let Some(updated) = rewrite_provider_ref(&alias.to, old_id, new_id) {
                alias.to = updated;
                report.updated_aliases += 1;
            }
        }

        for slot in [
            &mut self.routing.defaults.image,
            &mut self.routing.defaults.audio,
            &mut self.routing.defaults.video,
            &mut self.routing.defaults.pdf,
            &mut self.routing.defaults.file,
        ] {
            if let Some(current) = slot.as_deref() {
                if let Some(updated) = rewrite_provider_ref(current, old_id, new_id) {
                    *slot = Some(updated);
                    report.updated_defaults += 1;
                }
            }
        }

        for key in &mut self.client_keys {
            let mut touched = false;
            for entry in &mut key.allow_models {
                if let Some(updated) = rewrite_provider_ref(entry, old_id, new_id) {
                    *entry = updated;
                    touched = true;
                }
            }
            if touched {
                report.updated_keys += 1;
            }
        }

        Ok(report)
    }
}

impl Config {
    pub fn validate_fatal(&self) -> Vec<String> {
        self.validate()
            .into_iter()
            .filter(|problem| !is_advisory(problem))
            .collect()
    }

    pub fn save_default(&self) -> Result<()> {
        self.save(config_path())
    }

    pub fn is_writable(&self) -> bool {
        self.format_version <= MAX_KNOWN_FORMAT_VERSION
    }

    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.format_version > MAX_KNOWN_FORMAT_VERSION {
            problems.push(format!(
                "config format_version {} is newer than this binary understands ({}); \
                 it will be loaded but never saved",
                self.format_version, MAX_KNOWN_FORMAT_VERSION
            ));
        }

        if self.relay.port == self.control.port && self.relay.host == self.control.host {
            problems.push(format!(
                "relay and control plane both want {}:{}, which cannot both bind",
                self.relay.host, self.relay.port
            ));
        }

        let mut seen = BTreeMap::new();
        for p in &self.providers {
            if seen.insert(p.id.as_str().to_string(), "provider").is_some() {
                problems.push(format!("duplicate provider id {}", p.id));
            }
            problems.extend(
                p.validate()
                    .into_iter()
                    .map(|m| format!("provider {}: {m}", p.id)),
            );
        }

        let provider_ids: Vec<crate::ProviderId> =
            self.providers.iter().map(|p| p.id.clone()).collect();
        let providers_by_id: BTreeMap<&str, &crate::Provider> =
            self.providers.iter().map(|p| (p.id.as_str(), p)).collect();
        let models_by_provider: BTreeMap<&str, std::collections::BTreeSet<&str>> = self
            .providers
            .iter()
            .map(|p| {
                (
                    p.id.as_str(),
                    p.models.iter().map(|m| m.id.as_str()).collect(),
                )
            })
            .collect();
        let accounts_by_provider: BTreeMap<&str, Vec<&crate::model::Account>> = self
            .providers
            .iter()
            .map(|p| (p.id.as_str(), p.accounts.iter().collect()))
            .collect();
        let mut combo_ids = BTreeMap::new();
        let mut combo_names = BTreeMap::new();
        for c in &self.combos {
            if combo_ids
                .insert(c.id.as_str().to_string(), "combo")
                .is_some()
            {
                problems.push(format!("duplicate combo id {}", c.id));
            }
            if c.name.trim().is_empty() {
                problems.push(format!("combo {} has an empty name", c.id));
            } else if combo_names.insert(c.name.as_str(), c.id.as_str()).is_some() {
                problems.push(format!("duplicate combo name {:?}", c.name));
            }
            problems.extend(
                c.validate(&provider_ids)
                    .into_iter()
                    .map(|m| format!("combo {}: {m}", c.id)),
            );
            for (index, step) in c.steps.iter().enumerate() {
                if let Some(target) = &step.combo {
                    if !target.trim().is_empty() && self.combo(target).is_none() {
                        problems.push(format!(
                            "combo {}: step {} routes to unknown combo {:?}",
                            c.id,
                            index + 1,
                            target
                        ));
                    }
                    continue;
                }
                let Some(provider) = providers_by_id.get(step.provider.as_str()) else {
                    continue;
                };
                let accounts = accounts_by_provider
                    .get(step.provider.as_str())
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                for selector in &step.accounts {
                    if let Some(problem) = account_selector_problem(selector, accounts) {
                        problems.push(format!("combo {}: step {} {problem}", c.id, index + 1));
                    }
                }
                if let Some(level) = step.level {
                    if let Some(reason) = provider.unsendable_level_reason(level) {
                        problems.push(format!(
                            "combo {}: step {} pins reasoning level {:?}, but {reason}",
                            c.id,
                            index + 1,
                            level.as_str(),
                        ));
                    }
                }
                let Some(models) = models_by_provider.get(step.provider.as_str()) else {
                    continue;
                };
                if models.is_empty() || models.contains(step.model.as_str()) {
                    continue;
                }
                problems.push(format!(
                    "combo {}: step {} names model {:?}, which provider {} does not offer \
                     (known models: {})",
                    c.id,
                    index + 1,
                    step.model,
                    step.provider,
                    models.iter().copied().collect::<Vec<_>>().join(", "),
                ));
            }
        }

        let mut settled: std::collections::BTreeSet<&str> = std::collections::BTreeSet::new();
        for combo in &self.combos {
            let mut chain = Vec::new();
            if let Some(cycle) = combo_cycle(self, combo, &mut chain, &mut settled) {
                problems.push(format!(
                    "combo {}: routing loop {}",
                    combo.id,
                    cycle.join(" -> ")
                ));
            }
        }

        let combo_addr: Vec<&str> = self
            .combos
            .iter()
            .flat_map(|c| [c.id.as_str(), c.name.as_str()])
            .collect();
        let mut seen_aliases: BTreeMap<&str, &str> = BTreeMap::new();
        let reachable_ids = self.reachable_model_ids();
        let qualified_ids = self.reachable_models();
        for a in &self.aliases {
            if !combo_addr.contains(&a.to.as_str())
                && !provider_ids.iter().any(|p| p.as_str() == a.to.as_str())
                && !reachable_ids.iter().any(|m| m == &a.to)
                && !qualified_ids.iter().any(|m| m == &a.to)
            {
                problems.push(format!(
                    "alias {} points at {}, which is neither a combo, a provider, nor a model",
                    a.from, a.to
                ));
            }
            if seen_aliases
                .insert(a.from.as_str(), a.to.as_str())
                .is_some()
            {
                problems.push(format!("duplicate alias name {}", a.from));
            }
        }

        let mut client_key_ids = BTreeMap::new();
        for k in &self.client_keys {
            if client_key_ids.insert(k.id.as_str(), ()).is_some() {
                problems.push(format!("duplicate client key id {}", k.id));
            }
        }

        if self.latency.hedge_width == 0 {
            problems.push("latency.hedge_width must be at least 1".to_string());
        }
        if self.latency.hedge_max_requests == 0 {
            problems.push("latency.hedge_max_requests must be at least 1".to_string());
        }
        if self.latency.pool_max_idle_per_host == 0 {
            problems.push("latency.pool_max_idle_per_host must be at least 1".to_string());
        }
        if self.latency.pool_idle_secs > 86_400 {
            problems.push("latency.pool_idle_secs must not exceed 86400 seconds".to_string());
        }

        problems.extend(self.validate_routing());
        problems.extend(self.validate_quota_probe());
        problems.extend(self.validate_proxies());
        problems.extend(self.validate_people());
        problems.extend(self.validate_keyless());

        problems
    }

    fn validate_quota_probe(&self) -> Vec<String> {
        validate_probe_paths("quotaProbe.paths", &self.quota_probe.paths)
    }

    fn validate_routing(&self) -> Vec<String> {
        let mut problems = Vec::new();

        for (modality, model) in self.routing.defaults.configured() {
            let named_provider = model.split_once('/').map(|(p, _)| p);
            let known = match named_provider {
                Some(provider) => self.providers.iter().any(|p| p.id.as_str() == provider),
                None => self.combo(model).is_some(),
            };
            if !known {
                problems.push(format!(
                    "routing.defaults.{} names `{model}`, which is not a provider/model pair or a combo",
                    modality.as_str()
                ));
            }
        }

        if self.quota.display.chunks == 0 {
            problems.push("quota.display.chunks must be at least 1".to_string());
        }
        if self.quota.display.chunks > MAX_QUOTA_CHUNKS {
            problems.push(format!(
                "quota.display.chunks must not exceed {MAX_QUOTA_CHUNKS}"
            ));
        }

        problems
    }

    fn validate_proxies(&self) -> Vec<String> {
        let mut problems = Vec::new();

        let mut seen: BTreeMap<&str, ()> = BTreeMap::new();
        for proxy in &self.proxies {
            if seen.insert(proxy.id.as_str(), ()).is_some() {
                problems.push(format!("duplicate proxy id {}", proxy.id));
            }
            if proxy.id.trim().is_empty() {
                problems.push("proxy id must not be empty".to_string());
            }
            problems.extend(proxy.validate());
        }

        for p in &self.providers {
            if let Some(id) = p.proxy.as_deref() {
                if self.proxy(id).is_none() {
                    problems.push(format!("provider {} names unknown proxy {id}", p.id));
                }
            }
            for a in &p.accounts {
                if let Some(id) = a.proxy.as_deref() {
                    if self.proxy(id).is_none() {
                        problems.push(format!(
                            "provider {} account {} names unknown proxy {id}",
                            p.id, a.id
                        ));
                    }
                }
            }
        }

        problems
    }

    fn validate_people(&self) -> Vec<String> {
        let mut problems = Vec::new();
        let mut seen = BTreeMap::new();
        for person in &self.people {
            let tag = person.tag.trim();
            if tag.is_empty() {
                problems.push("person with an empty tag".to_string());
                continue;
            }
            if seen.insert(tag.to_ascii_lowercase(), tag).is_some() {
                problems.push(format!("duplicate person tag {tag:?}"));
            }
            if !person.proxy.is_empty() && self.proxy(&person.proxy).is_none() {
                problems.push(format!(
                    "person {tag:?} egresses through unknown proxy {:?}",
                    person.proxy
                ));
            }
        }
        for person in &self.people {
            for alias in &person.aliases {
                let name = alias.trim().to_ascii_lowercase();
                if name.is_empty() {
                    problems.push(format!(
                        "account profile {:?} has an empty alias",
                        person.tag
                    ));
                } else if seen
                    .insert(name, person.tag.trim())
                    .is_some_and(|id| id != person.tag.trim())
                {
                    problems.push(format!(
                        "account profile alias {alias:?} matches multiple profiles"
                    ));
                }
            }
        }
        for provider in &self.providers {
            for account in &provider.accounts {
                if let Some(id) = account.owner.as_deref().filter(|id| !id.is_empty()) {
                    if self.person_for_tag(id).is_none() {
                        problems.push(format!(
                            "account {} names unknown profile {id:?}",
                            account.id
                        ));
                    }
                }
            }
        }
        for key in &self.client_keys {
            if let Some(id) = key.owner.as_deref() {
                if self.person_for_tag(id).is_none() {
                    problems.push(format!(
                        "client key {} names unknown profile {id:?}",
                        key.id
                    ));
                }
            }
        }
        problems
    }

    fn validate_keyless(&self) -> Vec<String> {
        let mut problems = Vec::new();

        if self.serves_keyless() && is_remote_exposed(&self.relay.host) {
            if self.no_key_required && self.allow_remote_without_key {
            } else {
                let because = if self.no_key_required {
                    "no_key_required is set"
                } else {
                    "no client keys are configured"
                };
                problems.push(format!(
                    "relay would listen on {}:{} with no authentication ({because}); \
                     create a key with `mr key create`, bind 127.0.0.1, or set \
                     relay.no_key_required and relay.allow_remote_without_key if that is truly intended",
                    self.relay.host, self.relay.port
                ));
            }
        }

        if self.allow_remote_without_key && !self.no_key_required {
            problems.push(
                "relay.allow_remote_without_key is set but relay.no_key_required is not; \
                 the allowance has no effect"
                    .to_string(),
            );
        }

        problems
    }

    pub fn resolve_alias<'a>(&'a self, requested: &'a str) -> &'a str {
        self.aliases
            .iter()
            .find(|a| a.from == requested)
            .map(|a| a.to.as_str())
            .unwrap_or(requested)
    }

    pub fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|p| p.id.as_str() == id)
    }

    pub fn combo(&self, id_or_name: &str) -> Option<&Combo> {
        self.combos
            .iter()
            .find(|c| c.id.as_str() == id_or_name || c.name == id_or_name)
    }

    pub fn proxy(&self, id: &str) -> Option<&ProxyConfig> {
        self.proxies.iter().find(|p| p.id == id)
    }

    pub fn person_for_tag(&self, tag: &str) -> Option<&PersonConfig> {
        let wanted = tag.trim();
        if wanted.is_empty() {
            return None;
        }
        self.people
            .iter()
            .find(|p| p.tag.trim().eq_ignore_ascii_case(wanted))
    }

    pub fn person_for_account(&self, account: &crate::model::Account) -> Option<&PersonConfig> {
        if let Some(owner) = account.owner.as_deref() {
            return self.person_for_tag(owner);
        }
        account
            .tags
            .iter()
            .find_map(|tag| self.person_for_tag(tag))
            .or_else(|| {
                [account.identity.as_deref(), account.label.as_deref()]
                    .into_iter()
                    .flatten()
                    .find_map(|identity| {
                        let identity = identity.trim();
                        if identity.is_empty() {
                            return None;
                        }
                        self.people.iter().find(|person| {
                            person.tag.trim().eq_ignore_ascii_case(identity)
                                || person
                                    .aliases
                                    .iter()
                                    .any(|alias| alias.trim().eq_ignore_ascii_case(identity))
                        })
                    })
            })
    }

    pub fn enabled_proxies(&self) -> Vec<&ProxyConfig> {
        self.proxies.iter().filter(|p| p.enabled).collect()
    }

    pub fn assigned_proxy<'a>(
        &'a self,
        provider: &'a Provider,
        account: Option<&'a crate::model::Account>,
    ) -> Option<&'a str> {
        account
            .and_then(|a| a.proxy.as_deref())
            .or_else(|| {
                account
                    .and_then(|a| self.person_for_account(a))
                    .map(|person| person.proxy.as_str())
                    .filter(|proxy| !proxy.is_empty())
            })
            .or(provider.proxy.as_deref())
    }

    pub fn effective_proxy(
        &self,
        provider: &Provider,
        account: Option<&crate::model::Account>,
    ) -> Option<&ProxyConfig> {
        self.proxy(self.assigned_proxy(provider, account)?)
            .filter(|proxy| proxy.enabled)
    }

    pub fn serves_keyless(&self) -> bool {
        self.no_key_required || self.client_keys.is_empty()
    }

    pub fn reachable_models(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for c in &self.combos {
            for s in &c.steps {
                if s.combo.is_some() {
                    continue;
                }
                let q = format!("{}/{}", s.provider, s.model);
                if seen.insert(q.clone()) {
                    out.push(q);
                }
            }
        }
        for p in &self.providers {
            for m in &p.models {
                let q = format!("{}/{}", p.id, m.id);
                if seen.insert(q.clone()) {
                    out.push(q);
                }
            }
        }
        out
    }

    pub fn reachable_model_ids(&self) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for c in &self.combos {
            for s in &c.steps {
                if s.combo.is_some() {
                    continue;
                }
                if seen.insert(s.model.clone()) {
                    out.push(s.model.clone());
                }
            }
        }
        for p in &self.providers {
            for m in &p.models {
                if seen.insert(m.id.clone()) {
                    out.push(m.id.clone());
                }
            }
        }
        out
    }

    pub fn routing_digest(&self) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        use std::hash::{Hash, Hasher};
        for (index, p) in self.providers.iter().enumerate() {
            index.hash(&mut hasher);
            if let Ok(authored) = serde_json::to_string(p) {
                authored.hash(&mut hasher);
            }
        }
        for c in &self.combos {
            c.id.as_str().hash(&mut hasher);
            c.signature().hash(&mut hasher);
        }
        for a in &self.aliases {
            a.from.hash(&mut hasher);
            a.to.hash(&mut hasher);
        }
        for (key_index, k) in self.client_keys.iter().enumerate() {
            key_index.hash(&mut hasher);
            k.id.as_str().hash(&mut hasher);
            k.key_hash.hash(&mut hasher);
            k.enabled.hash(&mut hasher);
            k.allow_models.hash(&mut hasher);
            k.allow_routes.hash(&mut hasher);
            k.allow_combos.hash(&mut hasher);
            k.limit_requests.hash(&mut hasher);
            k.limits.rps.hash(&mut hasher);
            k.limits.rpm.hash(&mut hasher);
            k.limits.rpd.hash(&mut hasher);
            k.limits.rpw.hash(&mut hasher);
            k.limits.per_ip.hash(&mut hasher);
            hash_key_limit(k.limits.session_5h, &mut hasher);
            hash_key_limit(k.limits.weekly_1w, &mut hasher);
            hash_key_limit(k.limits.monthly_30d, &mut hasher);
        }
        self.proxy_strategy.hash(&mut hasher);
        for (person_index, person) in self.people.iter().enumerate() {
            person_index.hash(&mut hasher);
            person.tag.hash(&mut hasher);
            person.aliases.hash(&mut hasher);
            person.proxy.hash(&mut hasher);
            person.label.hash(&mut hasher);
        }
        for (proxy_index, proxy) in self.proxies.iter().enumerate() {
            proxy_index.hash(&mut hasher);
            proxy.id.hash(&mut hasher);
            proxy.url.hash(&mut hasher);
            proxy.label.hash(&mut hasher);
            proxy.username.hash(&mut hasher);
            proxy.secret_ref.hash(&mut hasher);
            proxy.enabled.hash(&mut hasher);
            proxy.priority.hash(&mut hasher);
        }
        self.quota.enabled.hash(&mut hasher);
        self.quota.live_signals_win.hash(&mut hasher);
        self.quota.failures_before_dead.hash(&mut hasher);
        self.latency.hedge_width.hash(&mut hasher);
        self.latency.hedge_window_ms.hash(&mut hasher);
        self.latency.hedge_max_requests.hash(&mut hasher);
        self.routing.default_reasoning_level.hash(&mut hasher);
        self.routing.defaults.image.hash(&mut hasher);
        self.routing.defaults.audio.hash(&mut hasher);
        self.routing.defaults.video.hash(&mut hasher);
        self.routing.defaults.pdf.hash(&mut hasher);
        self.routing.defaults.file.hash(&mut hasher);
        hasher.finish()
    }
}

fn account_selector_problem(selector: &str, accounts: &[&crate::model::Account]) -> Option<String> {
    let trimmed = selector.trim();
    if trimmed.is_empty() {
        return Some("has an empty account selector".to_string());
    }
    if accounts
        .iter()
        .any(|account| crate::model::account_selector_matches(trimmed, account))
    {
        return None;
    }
    let known: Vec<&str> = accounts.iter().map(|a| a.id.as_str()).collect();
    Some(format!(
        "selects {trimmed:?}, which matches no account of this provider (accounts: {})",
        if known.is_empty() {
            "none".to_string()
        } else {
            known.join(", ")
        }
    ))
}

fn combo_cycle<'a>(
    config: &'a Config,
    combo: &'a crate::model::Combo,
    chain: &mut Vec<String>,
    settled: &mut std::collections::BTreeSet<&'a str>,
) -> Option<Vec<String>> {
    if chain.iter().any(|seen| seen == &combo.name) {
        let mut loop_chain = chain.clone();
        loop_chain.push(combo.name.clone());
        return Some(loop_chain);
    }
    if settled.contains(combo.id.as_str()) {
        return None;
    }
    chain.push(combo.name.clone());
    for step in &combo.steps {
        let Some(target) = step.combo.as_deref() else {
            continue;
        };
        let Some(next) = config.combo(target) else {
            continue;
        };
        if let Some(loop_chain) = combo_cycle(config, next, chain, settled) {
            return Some(loop_chain);
        }
    }
    chain.pop();
    settled.insert(combo.id.as_str());
    None
}

fn hash_key_limit<H: std::hash::Hasher>(limit: Option<KeyLimit>, hasher: &mut H) {
    use std::hash::Hash;

    match limit {
        Some(limit) => {
            true.hash(hasher);
            limit.tokens.hash(hasher);
            limit.requests.hash(hasher);
        }
        None => false.hash(hasher),
    }
}

pub fn restrict_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        std::fs::set_permissions(path, perms)
            .map_err(|e| Error::Config(format!("cannot restrict {}: {e}", path.display())))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

pub fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    use std::io::Write;

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| Error::Config(format!("cannot create {}: {e}", path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = std::fs::File::create(path)
        .map_err(|e| Error::Config(format!("cannot create {}: {e}", path.display())))?;

    file.write_all(contents)
        .map_err(|e| Error::Config(format!("cannot write {}: {e}", path.display())))?;
    file.sync_all()
        .map_err(|e| Error::Config(format!("cannot flush {}: {e}", path.display())))?;
    Ok(())
}

pub fn is_advisory(problem: &str) -> bool {
    problem.contains("has no accounts")
        || problem.contains("has no credential attached")
        || problem.contains("has no OAuth platform")
        || problem.contains("does not offer (known models:")
}
