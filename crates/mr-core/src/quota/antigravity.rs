use std::cmp::Ordering;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use serde_json::Value;

use crate::quota::http::{HyperQuotaHttp, QuotaHttp, QuotaRequest};

pub const IDE_RELEASE_FEED_URL: &str =
    "https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/releases";
pub const CLI_RELEASE_URL: &str =
    "https://api.github.com/repos/google-antigravity/antigravity-cli/releases/latest";
pub const VERSION_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const VERSION_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION_RETRY: Duration = Duration::from_secs(5 * 60);

pub const IDE_FALLBACK_VERSION: &str = "2.6.0";
pub const CLI_FALLBACK_VERSION: &str = "1.5.3";

static IDE_VERSION_CACHE: OnceLock<RwLock<Option<String>>> = OnceLock::new();
static CLI_VERSION_CACHE: OnceLock<RwLock<Option<String>>> = OnceLock::new();

fn version_cache(
    cell: &'static OnceLock<RwLock<Option<String>>>,
) -> &'static RwLock<Option<String>> {
    cell.get_or_init(|| RwLock::new(None))
}

fn cached_version(cell: &'static OnceLock<RwLock<Option<String>>>, fallback: &str) -> String {
    version_cache(cell)
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
        .unwrap_or_else(|| fallback.to_owned())
}

fn store_version(cell: &'static OnceLock<RwLock<Option<String>>>, version: String) {
    *version_cache(cell)
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(version);
}

pub fn ide_version() -> String {
    cached_version(&IDE_VERSION_CACHE, IDE_FALLBACK_VERSION)
}

pub fn cli_version() -> String {
    cached_version(&CLI_VERSION_CACHE, CLI_FALLBACK_VERSION)
}

fn version_parts(version: &str) -> Option<Vec<u64>> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = Vec::with_capacity(3);
    for part in core.split('.') {
        parts.push(part.parse::<u64>().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

fn version_cmp(left: &str, right: &str) -> Ordering {
    let mut left = version_parts(left).unwrap_or_default();
    let mut right = version_parts(right).unwrap_or_default();
    let width = left.len().max(right.len());
    left.resize(width, 0);
    right.resize(width, 0);
    left.cmp(&right)
}

fn parse_ide_feed(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    value
        .as_array()?
        .iter()
        .filter_map(|entry| entry.get("version").and_then(Value::as_str))
        .filter(|version| version_parts(version).is_some())
        .max_by(|left, right| version_cmp(left, right))
        .map(|version| version.trim_start_matches('v').to_owned())
}

fn parse_cli_release(body: &str) -> Option<String> {
    let value: Value = serde_json::from_str(body).ok()?;
    for key in ["tag_name", "name"] {
        let Some(text) = value.get(key).and_then(Value::as_str) else {
            continue;
        };
        let version = text.trim().trim_start_matches('v');
        if version_parts(version).is_some() {
            return Some(version.to_owned());
        }
    }
    None
}

async fn fetch_version(
    http: &dyn QuotaHttp,
    url: &str,
    accept: &str,
    parse: fn(&str) -> Option<String>,
) -> Option<String> {
    let request = QuotaRequest::get(url)
        .header("Accept", accept)
        .header(
            "User-Agent",
            concat!("manarouter/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(VERSION_FETCH_TIMEOUT);
    let response = http.request(request).await.ok()?;
    response.is_success().then(|| parse(&response.body_str()))?
}

async fn refresh_versions(http: &dyn QuotaHttp) -> (bool, bool) {
    let ide = fetch_version(http, IDE_RELEASE_FEED_URL, "application/json", parse_ide_feed).await;
    if let Some(version) = &ide {
        tracing::info!(version = %version, "resolved the Antigravity IDE client version");
        store_version(&IDE_VERSION_CACHE, version.clone());
    }
    let cli = fetch_version(
        http,
        CLI_RELEASE_URL,
        "application/vnd.github+json",
        parse_cli_release,
    )
    .await;
    if let Some(version) = &cli {
        tracing::debug!(version = %version, "resolved the Antigravity CLI client version");
        store_version(&CLI_VERSION_CACHE, version.clone());
    }
    (ide.is_some(), cli.is_some())
}

pub fn spawn_version_refresher() {
    if std::env::var("MANAROUTER_SKIP_VERSION_LOOKUP").as_deref() == Ok("1") {
        return;
    }
    tokio::spawn(async {
        loop {
            let (ide, cli) = match HyperQuotaHttp::new() {
                Ok(http) => refresh_versions(&http).await,
                Err(error) => {
                    tracing::debug!(%error, "the Antigravity version probe has no HTTP client");
                    (false, false)
                }
            };
            let delay = if ide && cli {
                VERSION_CACHE_TTL
            } else {
                VERSION_RETRY
            };
            tokio::time::sleep(delay).await;
        }
    });
}

pub fn user_agent_with_current_ide_version(value: &str) -> Option<String> {
    const MARKER: &str = "Antigravity/";
    let start = value.find(MARKER)? + MARKER.len();
    let rest = &value[start..];
    let end = rest
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(rest.len());
    let found = &rest[..end];
    if found.is_empty() {
        return None;
    }
    let current = ide_version();
    (found != current).then(|| format!("{}{}{}", &value[..start], current, &rest[end..]))
}
