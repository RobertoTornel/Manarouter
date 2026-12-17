//! Google Antigravity (Gemini Code Assist) usage.
//!
//! Ported from OmniRoute's per-provider usage fetcher (MIT, © 2026 diegosouzapw):
//! `open-sse/services/usage/antigravity.ts` (`getAntigravityUsage`, the per-model
//! `retrieveUserQuota` / `fetchAvailableModels` reads), `open-sse/services/usage/antigravityWeeklyQuota.ts`
//! (the weekly `retrieveUserQuotaSummary` reader), `open-sse/services/antigravityQuotaFamily.ts`
//! (Gemini vs Claude/GPT allowance scoping) and `open-sse/services/antigravityHeaders.ts` /
//! `open-sse/config/antigravityUpstream.ts` (endpoints, client profile and the IDE/CLI
//! `User-Agent`).
//!
//! What matters most here is the same sentinel rule as everywhere else, and it bites hardest on
//! this provider:
//!
//! * **A spent bucket is not always spelled `remainingFraction: 0`.** `retrieveUserQuota` says it
//!   that way, but the catalog endpoint (`fetchAvailableModels`) drops the zero and keeps only the
//!   `resetTime` for the same model. A reader that trusts the fraction alone therefore reports an
//!   untouched window for an account whose every chat model answers `429 RESOURCE_EXHAUSTED` —
//!   and the operator is sent looking for a request-shape bug that does not exist.
//!   [`reported_fraction`] is the one place that resolves both spellings, and it is what every
//!   bucket reader below goes through.
//! * **A bucket with neither a fraction nor a reset instant is "unknown", never "exhausted".** The
//!   reset instant only exists for a window that has been consumed and will refill, so its absence
//!   is the honest "nothing was measured" case. Upstream sets `fractionReported = false` and the
//!   zero that lands in `remaining` is a sentinel; this port uses
//!   [`UsageQuota::from_usage_unreported`] for exactly that case.
//! * **A reported `1.0` with no `resetTime` is unlimited**, not a full bucket with a missing
//!   reset.
//! * **`total` is the normalised `1000` base**, so `remaining = round(1000 × fraction)`. That is
//!   upstream's own normalisation, kept so a cached row means the same thing in both programs.
//! * **`source` says how stale a row may be.** `retrieveUserQuota` is the live consumption signal;
//!   `fetchAvailableModels` is the older catalog view, and a consumer needs to know which answered.
//! * **The window type is inferred from text.** The summary RPC has no window-type field, so a
//!   bucket counts as weekly only when its `bucketId`+`displayName` text matches `\bweekly\b`.
//!
//! Every call is a `POST` with `{project: <id>}`; the base URLs are walked in order, treating any
//! non-success other than 401/403 as "try the next", exactly as upstream does. `retrieveUserQuota`
//! and `retrieveUserQuotaSummary` are best-effort (upstream returns `null` on any failure);
//! `fetchAvailableModels` is the hard dependency, and its failure is an `Err`.
//!
//! Two OmniRoute pieces are deliberately **not** ported, because the account model here does not
//! have what they need: the local-usage-history fallback (it reads OmniRoute's own database) and
//! the credits probe `antigravityCredits.ts` (it spends a credit-bearing inference call after a
//! forced refresh). The hard-coded public-model allowlist in `antigravityModelAliases.ts` is also
//! not reproduced: the authenticated catalog is already subscription-gated, and this port keeps
//! every non-internal model the account actually sees rather than a pinned list that would go
//! stale.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{OnceLock, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::{HyperQuotaHttp, QuotaHttp, QuotaRequest};
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

/// The runtime base URLs, in the order OmniRoute tries them.
pub const RUNTIME_BASE_URLS: [&str; 2] = [
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
];

/// The discovery base URLs. Model discovery also lists the sandbox host.
pub const DISCOVERY_BASE_URLS: [&str; 3] = [
    "https://daily-cloudcode-pa.googleapis.com",
    "https://cloudcode-pa.googleapis.com",
    "https://daily-cloudcode-pa.sandbox.googleapis.com",
];

/// The catalog + `quotaInfo` read (hard dependency).
pub const FETCH_AVAILABLE_MODELS_PATH: &str = "/v1internal:fetchAvailableModels";
/// The live per-model consumption read (best-effort).
pub const RETRIEVE_USER_QUOTA_PATH: &str = "/v1internal:retrieveUserQuota";
/// The per-family weekly summary read (best-effort).
pub const RETRIEVE_USER_QUOTA_SUMMARY_PATH: &str = "/v1internal:retrieveUserQuotaSummary";

/// The `source` recorded for a row that came from the live per-model read.
pub const SOURCE_LIVE: &str = "retrieveUserQuota";
/// The `source` recorded for a row that came from the catalog read.
pub const SOURCE_CATALOG: &str = "fetchAvailableModels";
/// The `source` recorded for a weekly summary row.
pub const SOURCE_WEEKLY: &str = "retrieveUserQuotaSummary";

/// The public release feed for the Antigravity IDE. It is the endpoint the IDE's own updater
/// polls, needs no credential, and answers with a JSON array of {version, execution_id, ...}.
pub const IDE_RELEASE_FEED_URL: &str =
    "https://antigravity-ide-auto-updater-974169037036.us-central1.run.app/releases";
/// The CLI's latest GitHub release; the CLI publishes no update feed of its own.
pub const CLI_RELEASE_URL: &str =
    "https://api.github.com/repos/google-antigravity/antigravity-cli/releases/latest";
/// How long a resolved version is trusted before the sources are polled again (upstream uses six
/// hours too).
pub const VERSION_CACHE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
/// A version probe must never be a reason a request waits.
const VERSION_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
/// How soon to retry a failed probe, so a boot without network recovers instead of waiting a full
/// interval with the fallback in place.
const VERSION_RETRY: Duration = Duration::from_secs(5 * 60);

/// The IDE client version until the release feed answers.
///
/// This is not decoration. The Cloud Code backend refuses clients below a rolling minimum with
/// "This version of Antigravity is no longer supported", and the same constant feeds the quota
/// reader and the login path, so a frozen literal breaks all three at once. It sat at 2.1.1
/// while the IDE moved to 2.6.0; ide_version() exists so that cannot silently happen again.
pub const IDE_FALLBACK_VERSION: &str = "2.6.0";
/// The CLI client version until GitHub answers.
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

/// The IDE version requests should present right now.
///
/// The last resolved value is kept even past its interval: an old-but-recent version is a better
/// guess than a constant, and the refresher replaces it as soon as a probe succeeds.
pub fn ide_version() -> String {
    cached_version(&IDE_VERSION_CACHE, IDE_FALLBACK_VERSION)
}

/// The CLI version requests should present right now.
pub fn cli_version() -> String {
    cached_version(&CLI_VERSION_CACHE, CLI_FALLBACK_VERSION)
}

/// The numeric parts of a version, ignoring a leading 'v' and any pre-release/build suffix.
fn version_parts(version: &str) -> Option<Vec<u64>> {
    let core = version.trim().trim_start_matches('v');
    let core = core.split(['-', '+']).next()?;
    let mut parts = Vec::with_capacity(3);
    for part in core.split('.') {
        parts.push(part.parse::<u64>().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

/// Compare two versions by their numeric parts, so 2.10.0 sorts above 2.6.0.
fn version_cmp(left: &str, right: &str) -> Ordering {
    let mut left = version_parts(left).unwrap_or_default();
    let mut right = version_parts(right).unwrap_or_default();
    let width = left.len().max(right.len());
    left.resize(width, 0);
    right.resize(width, 0);
    left.cmp(&right)
}

/// The highest version in an IDE release feed.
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

/// The tag of the CLI's latest GitHub release.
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

async fn fetch_ide_version(http: &dyn QuotaHttp) -> Option<String> {
    let request = QuotaRequest::get(IDE_RELEASE_FEED_URL)
        .header("Accept", "application/json")
        .header(
            "User-Agent",
            concat!("manarouter/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(VERSION_FETCH_TIMEOUT);
    let response = http.request(request).await.ok()?;
    if !response.is_success() {
        return None;
    }
    parse_ide_feed(&response.body_str())
}

async fn fetch_cli_version(http: &dyn QuotaHttp) -> Option<String> {
    let request = QuotaRequest::get(CLI_RELEASE_URL)
        .header("Accept", "application/vnd.github+json")
        .header(
            "User-Agent",
            concat!("manarouter/", env!("CARGO_PKG_VERSION")),
        )
        .timeout(VERSION_FETCH_TIMEOUT);
    let response = http.request(request).await.ok()?;
    if !response.is_success() {
        return None;
    }
    parse_cli_release(&response.body_str())
}

/// Read both sources and install what answered, reporting whether each one did.
async fn refresh_versions(http: &dyn QuotaHttp) -> (bool, bool) {
    let ide = fetch_ide_version(http).await;
    if let Some(version) = &ide {
        tracing::info!(version = %version, "resolved the Antigravity IDE client version");
        store_version(&IDE_VERSION_CACHE, version.clone());
    }
    let cli = fetch_cli_version(http).await;
    if let Some(version) = &cli {
        tracing::debug!(version = %version, "resolved the Antigravity CLI client version");
        store_version(&CLI_VERSION_CACHE, version.clone());
    }
    (ide.is_some(), cli.is_some())
}

/// Keep ide_version() and cli_version() current for the life of the process.
///
/// The relay starts this once; the request path only ever reads the cache. A failed probe retries
/// sooner than the normal interval because the first one often runs during boot, before the network
/// is up, and a six-hour wait from there would leave the fallback in place all day.
/// Set `MANAROUTER_SKIP_VERSION_LOOKUP=1` to use the bundled fallbacks in an offline run.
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

/// Rewrite the Antigravity/<version> token a recorded client User-Agent carries to the version
/// resolved from the release feed.
///
/// The catalogue records the browser string the IDE presents, but its version is a literal that
/// ages out exactly like the constants did. Rewriting the one token keeps an operator's recorded
/// fingerprint intact while making the version authoritative. None means the value is already
/// current or carries no token to rewrite.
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

/// The normalised quota base upstream divides a `0.0..=1.0` fraction into.
const NORMALIZED_BASE: f64 = 1000.0;
/// Five hours: a per-model bucket is the session window.
const SESSION_SECONDS: u64 = 5 * 60 * 60;
/// Seven days: a summary bucket named "weekly" is the weekly window.
const WEEKLY_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Provider ids this fetcher answers for. `agy` is upstream's alias.
const PROVIDER_IDS: [&str; 2] = ["antigravity", "agy"];

/// Where the Cloud Code project id is read from, in order.
///
/// `cloudcode_project_id` is the key Manarouter's own OAuth migration stores it under
/// (`crates/mr-core/src/oauth/migrate.rs`), and the relay reads the same key
/// (`manarouter-relay/src/server.rs`). The remaining spellings are OmniRoute's
/// (`providerSpecificData.projectId`, and the `project`/`project.id` the load-code-assist response
/// carries), kept so an account migrated from OmniRoute still resolves.
const PROJECT_ID_KEYS: [&str; 4] = ["cloudcode_project_id", "projectId", "project_id", "project"];

/// Google Antigravity quota, read from the Cloud Code `v1internal:*` RPCs.
#[derive(Debug, Clone, Copy, Default)]
pub struct Antigravity;

impl Antigravity {
    /// The registry id.
    pub const ID: &str = "antigravity";

    /// A fetcher instance, for `QuotaRegistry::register`.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Antigravity {
    fn id(&self) -> &'static str {
        Self::ID
    }

    /// Antigravity is an OAuth-only surface: the `v1internal:*` RPCs want a Google access token,
    /// so an API-key account is left to whatever fetcher claims its dialect.
    fn supports(&self, dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        account.oauth && (PROVIDER_IDS.contains(&provider_id) || dialect == Dialect::Antigravity)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(
                    "antigravity quota: the account has no OAuth credential to present".to_owned(),
                )
            })?;

        let project = project_id(&ctx.account);
        let bases = candidates(ctx.base_url.as_deref());

        // The catalog read is the hard dependency: without it there is nothing to report.
        let catalog = match walk(
            ctx,
            credential.expose(),
            &bases,
            FETCH_AVAILABLE_MODELS_PATH,
            project.as_deref(),
            &client_profile(&ctx.account),
        )
        .await?
        {
            Outcome::Answered { value, .. } => value,
            Outcome::Rejected(status) => return Err(status_error("fetchAvailableModels", status)),
            Outcome::Unavailable(last) => {
                return Err(unavailable_error("fetchAvailableModels", last))
            }
        };

        // Both of these are best-effort upstream; a failure means the rows they would have
        // contributed are simply absent, never fabricated.
        let live = optional(
            ctx,
            credential.expose(),
            &bases,
            RETRIEVE_USER_QUOTA_PATH,
            project.as_deref(),
            &client_profile(&ctx.account),
        )
        .await;
        let weekly = optional(
            ctx,
            credential.expose(),
            &bases,
            RETRIEVE_USER_QUOTA_SUMMARY_PATH,
            project.as_deref(),
            &client_profile(&ctx.account),
        )
        .await;

        parse(&catalog, live.as_ref(), weekly.as_ref()).ok_or_else(|| {
            Error::NotFound(
                "antigravity quota: the catalog carried no model with a quota bucket".to_owned(),
            )
        })
    }
}

/// Which client identity the request presents. Upstream reads this from the account's provider
/// data; here it is the `clientProfile` extra, defaulting to `ide` as upstream does.
fn client_profile(account: &QuotaAccount) -> String {
    account
        .extra
        .get("clientProfile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|profile| profile.eq_ignore_ascii_case("cli"))
        .map(|_| "cli".to_owned())
        .unwrap_or_else(|| "ide".to_owned())
}

/// The `User-Agent` for a profile. The platform token is pinned to the native desktop
/// fingerprint (`darwin/arm64`) because that is what the upstream backend expects, exactly as
/// OmniRoute pins it; the version is the one resolved from the release feed, so it cannot rot the
/// way a literal does.
fn user_agent(profile: &str) -> String {
    if profile == "cli" {
        format!(
            "antigravity/cli/{} (aidev_client; os_type=darwin; arch=arm64; cl=1030252320; auth_method=consumer)",
            cli_version()
        )
    } else {
        format!("antigravity/ide/{} darwin/arm64", ide_version())
    }
}

/// The Cloud Code project id an account declares, if any.
///
/// A malformed id is skipped rather than sent: the same validation the relay applies
/// (`manarouter-relay/src/server.rs`) is applied here, so a corrupt extra cannot produce a
/// nonsense upstream call.
pub fn project_id(account: &QuotaAccount) -> Option<String> {
    for key in PROJECT_ID_KEYS {
        let Some(value) = account.extra.get(key) else {
            continue;
        };
        if let Some(id) = project_id_value(value) {
            return Some(id);
        }
    }
    None
}

/// A project id from a bare string or from an object carrying an `id`.
fn project_id_value(value: &Value) -> Option<String> {
    let text = value
        .as_str()
        .or_else(|| value.get("id").and_then(Value::as_str))?;
    let trimmed = text.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 256
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    valid.then(|| trimmed.to_owned())
}

/// The base URLs to try: the operator's declared base first when there is one, then the defaults.
fn candidates(base_url: Option<&str>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(base) = base_url {
        let trimmed = base.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            out.push(trimmed.to_owned());
        }
    }
    for base in DISCOVERY_BASE_URLS {
        if !out.iter().any(|existing| existing == base) {
            out.push(base.to_owned());
        }
    }
    out
}

/// What walking the base-URL candidates produced.
enum Outcome {
    /// A candidate answered with a JSON body.
    Answered {
        /// The parsed body.
        value: Value,
    },
    /// A candidate answered `401`/`403`. No other base URL helps with that.
    Rejected(u16),
    /// No candidate answered; the last non-success status, when one was seen.
    Unavailable(Option<u16>),
}

/// `POST` one RPC, walking the candidate base URLs in order.
///
/// A transport failure propagates: the caller decides whether that is fatal (the catalog read) or
/// merely means the row is absent (the best-effort reads).
async fn walk(
    ctx: &QuotaFetchContext,
    credential: &str,
    bases: &[String],
    path: &str,
    project: Option<&str>,
    profile: &str,
) -> Result<Outcome> {
    let body = match project {
        Some(project) => json!({ "project": project }).to_string(),
        None => "{}".to_owned(),
    };

    let mut last = None;
    for base in bases {
        let request = QuotaRequest::post_json(format!("{base}{path}"), body.clone())
            .header("User-Agent", user_agent(profile))
            .bearer(credential)
            .timeout(Duration::from_secs(10));
        let response = ctx.http.request(request).await?;

        if response.is_success() {
            return Ok(Outcome::Answered {
                value: response.json()?,
            });
        }
        match response.status {
            401 | 403 => return Ok(Outcome::Rejected(response.status)),
            status => last = Some(status),
        }
    }
    Ok(Outcome::Unavailable(last))
}

/// A best-effort read: any failure, from any candidate, is `None`.
async fn optional(
    ctx: &QuotaFetchContext,
    credential: &str,
    bases: &[String],
    path: &str,
    project: Option<&str>,
    profile: &str,
) -> Option<Value> {
    match walk(ctx, credential, bases, path, project, profile).await {
        Ok(Outcome::Answered { value }) => Some(value),
        _ => None,
    }
}

/// One quota window before it is collapsed into an account-level quota.
#[derive(Debug, Clone, PartialEq)]
struct Window {
    /// The semantic key upstream uses: a model id, or `<group-slug>_weekly`.
    key: String,
    /// The operator-facing name.
    display_key: String,
    /// The duration band the window's real length implies.
    family: WindowFamily,
    /// Amount consumed on the normalised `1000` base.
    used: f64,
    /// The window's limit on the normalised base (`0` when no fraction was reported).
    total: f64,
    /// Whether the upstream reported `remainingFraction`.
    reported: bool,
    /// True when there is no `resetTime` and the reported fraction is `1.0`.
    unlimited: bool,
    /// The raw `resetTime`, handed to the `from_usage*` constructors.
    reset: Value,
    /// Which RPC answered this row.
    source: &'static str,
    /// The allowance family this row belongs to (`gemini`, `claude`, `other`).
    scope: &'static str,
}

impl Window {
    /// The normalised quota for this window, through the constructors so the sentinel rule holds.
    fn to_usage_quota(&self) -> UsageQuota {
        if self.unlimited {
            UsageQuota::unlimited().with_source(self.source)
        } else if self.reported {
            UsageQuota::from_usage(self.used, self.total, &self.reset).with_source(self.source)
        } else {
            UsageQuota::from_usage_unreported(self.used, self.total, &self.reset)
                .with_source(self.source)
        }
    }

    /// The detail-row name, carrying the source and allowance family a consumer needs.
    fn detail_name(&self) -> String {
        format!(
            "{} [source={} family={}]",
            self.display_key, self.source, self.scope
        )
    }
}

/// Every window the three payloads describe.
///
/// Exposed so a caller (or a test) can see each window individually, since [`UsageQuota`] itself
/// carries only the aggregate.
pub fn parse_windows(
    catalog: &Value,
    live: Option<&Value>,
    weekly: Option<&Value>,
) -> Vec<QuotaWindow> {
    let windows = all_windows(catalog, live, weekly);
    windows
        .into_iter()
        .map(|window| {
            let mut out = QuotaWindow::from_quota(window.family, &window.to_usage_quota())
                .with_key(window.key.clone());
            out.display_name = Some(window.display_key.clone());
            out
        })
        .collect()
}

/// The per-model windows from the catalog read, keyed by model id.
///
/// A model is skipped when it is marked internal or carries no `quotaInfo` at all (upstream's
/// "never started" case). When the live read has a bucket for the same model id, that bucket wins
/// and the row's `source` says so.
pub fn parse_catalog(catalog: &Value, live: Option<&Value>) -> Vec<QuotaWindow> {
    windows_from(catalog_windows(catalog, live))
}

/// The weekly windows from a `retrieveUserQuotaSummary` payload, keyed `<group-slug>_weekly`.
///
/// Both observed envelopes are accepted: `groups[]` at the top level, or nested under
/// `quotaSummary.groups[]`.
pub fn parse_weekly_summary(summary: &Value) -> Vec<QuotaWindow> {
    windows_from(weekly_windows(summary))
}

/// Collapse the three payloads into one account-level quota, or `None` when none of them carried a
/// usable bucket.
///
/// The per-model session windows win over the weekly ones, and among the candidates the most
/// constrained reported window is chosen. Every window is attached as a [`QuotaDetail`] so nothing
/// is dropped. The aggregate's `display_name` is the binding window's own name, and its `source`
/// is that window's source — there is no plan label here, because a plan label needs the
/// `loadCodeAssist` call this fetcher deliberately does not make.
pub fn parse(catalog: &Value, live: Option<&Value>, weekly: Option<&Value>) -> Option<UsageQuota> {
    let windows = all_windows(catalog, live, weekly);
    let primary = pick_primary(&windows)?;

    let mut quota = primary
        .to_usage_quota()
        .with_display_name(primary.display_key.clone());
    for window in &windows {
        quota = quota.with_detail(QuotaDetail {
            name: window.detail_name(),
            used: window.used,
        });
    }
    Some(quota.with_available_models(available_model_ids(catalog)))
}

fn all_windows(catalog: &Value, live: Option<&Value>, weekly: Option<&Value>) -> Vec<Window> {
    let mut out = catalog_windows(catalog, live);
    if let Some(weekly) = weekly {
        out.extend(weekly_windows(weekly));
    }
    out
}

/// The binding window: a session window when there is one, then the tightest reported window, then
/// an unlimited one, and only last an unreported one (unknown is not exhaustion).
fn pick_primary(windows: &[Window]) -> Option<&Window> {
    let session: Vec<&Window> = windows
        .iter()
        .filter(|window| window.family == WindowFamily::Session5h)
        .collect();
    let pool: Vec<&Window> = if session.is_empty() {
        windows.iter().collect()
    } else {
        session
    };
    pool.into_iter().min_by(|a, b| rank(a).total_cmp(&rank(b)))
}

/// Sort key for [`pick_primary`]: a reported remainder first, then unknown.
fn rank(window: &Window) -> f64 {
    if window.unlimited {
        2.0
    } else if window.reported && window.total > 0.0 {
        (window.remaining_fraction()).unwrap_or(2.0)
    } else {
        3.0
    }
}

impl Window {
    /// The reported **remainder**, as a fraction of the normalised base.
    ///
    /// `(total - used) / total`, never `used / total`: the latter is the *consumed* fraction, so
    /// ranking by it would make the least-constrained window look like the binding one.
    fn remaining_fraction(&self) -> Option<f64> {
        (self.reported && self.total > 0.0)
            .then(|| ((self.total - self.used) / self.total).clamp(0.0, 1.0))
    }
}

/// The model ids the account's catalog lists, for the availability filter.
///
/// This reads the `models` map **keyed by presence**, which is the whole point: an authenticated
/// catalog lists exactly what this credential can route, so a listed id is servable and an absent
/// one is not. It deliberately does not reuse [`catalog_windows`], because that reader filters on
/// `quotaInfo` and skips every model whose allowance was never measured — the models it drops are
/// precisely the ones an availability filter must keep. Conflating the two is what made a
/// servable-but-unmeasured model look unservable, and a model missing from one project look absent
/// from the portfolio.
///
/// `isInternal` entries are dropped, matching the window reader and the upstream contract that
/// marks them not-for-routing. Blank keys are dropped too; the length bound and de-duplication live
/// in [`UsageQuota::with_available_models`].
fn available_model_ids(catalog: &Value) -> Vec<String> {
    let Some(models) = catalog.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|(_, info)| info.get("isInternal").and_then(Value::as_bool) != Some(true))
        .map(|(model_id, _)| model_id.as_str())
        .filter(|model_id| !model_id.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// Build the model windows from the catalog, letting a live bucket override the catalog's.
fn catalog_windows(catalog: &Value, live: Option<&Value>) -> Vec<Window> {
    let live_buckets = live_buckets(live);
    let mut out = Vec::new();

    if let Some(models) = catalog.get("models").and_then(Value::as_object) {
        for (model_id, info) in models {
            let model_key = model_id.trim();
            if model_key.is_empty() || info.get("isInternal").and_then(Value::as_bool) == Some(true)
            {
                continue;
            }
            let quota_info = info.get("quotaInfo").filter(|value| value.is_object());
            let Some(quota_info) = quota_info else {
                continue;
            };
            if quota_info
                .as_object()
                .is_some_and(|object| object.is_empty())
            {
                continue;
            }

            // A live bucket that measured nothing at all — no fraction, no reset instant — means
            // "not started", not "empty": it must not overwrite a reported catalog row, or a
            // healthy account would read as unknown. Same rule the live-only loop below applies to
            // buckets the catalog never named.
            let live_bucket = live_buckets
                .get(model_key)
                .filter(|bucket| reported_fraction(bucket).is_some());
            let (source, bucket) = match live_bucket {
                Some(bucket) => (SOURCE_LIVE, bucket),
                None => (SOURCE_CATALOG, quota_info),
            };
            out.push(bucket_window(
                model_key,
                bucket,
                source,
                quota_family(model_key),
            ));
        }
    }

    // Live buckets the catalog has not caught up with yet. A bucket that measured nothing has not
    // started; upstream skips it rather than inventing a row.
    //
    // The keys are collected as owned strings rather than borrowed ones: the loop below pushes onto
    // `out`, and a borrow of `out` cannot coexist with that mutable borrow.
    let known: Vec<String> = out.iter().map(|window| window.key.clone()).collect();
    for (model_key, bucket) in &live_buckets {
        if known.iter().any(|key| key == model_key) {
            continue;
        }
        if reported_fraction(bucket).is_none() {
            continue;
        }
        out.push(bucket_window(
            model_key,
            bucket,
            SOURCE_LIVE,
            quota_family(model_key),
        ));
    }
    out
}

/// One model bucket as a window.
fn bucket_window(
    model_key: &str,
    bucket: &Value,
    source: &'static str,
    scope: &'static str,
) -> Window {
    let reported = reported_fraction(bucket);
    let reset = bucket.get("resetTime").cloned().unwrap_or(Value::Null);
    let reset_at = crate::quota::types::parse_reset_time(&reset);

    // A reported `1.0` with no reset instant is an unlimited bucket, not a missing reset. An
    // unreported fraction is never unlimited.
    let unlimited = reported.is_some() && reset_at.is_none() && reported.is_some_and(|f| f >= 1.0);
    let total = if reported.is_some() {
        NORMALIZED_BASE
    } else {
        0.0
    };
    let remaining = reported.map_or(0.0, |f| (total * f).round());
    let used = if unlimited {
        0.0
    } else {
        (total - remaining).max(0.0)
    };

    Window {
        key: model_key.to_owned(),
        display_key: model_key.to_owned(),
        family: WindowFamily::from_seconds(SESSION_SECONDS),
        used,
        total: if unlimited { 0.0 } else { total },
        reported: reported.is_some(),
        unlimited,
        reset,
        source,
        scope,
    }
}

/// The live per-model buckets, keyed by model id.
fn live_buckets(live: Option<&Value>) -> HashMap<String, Value> {
    let mut out = HashMap::new();
    let Some(buckets) = live
        .and_then(|value| value.get("buckets"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for bucket in buckets {
        let Some(model_id) = bucket.get("modelId").and_then(Value::as_str) else {
            continue;
        };
        let model_id = model_id.trim();
        if !model_id.is_empty() {
            out.insert(model_id.to_owned(), bucket.clone());
        }
    }
    out
}

/// The weekly windows from a summary payload, `groups[]` or `quotaSummary.groups[]`.
fn weekly_windows(summary: &Value) -> Vec<Window> {
    let groups = summary.get("groups").and_then(Value::as_array).or_else(|| {
        summary
            .get("quotaSummary")
            .and_then(|nested| nested.get("groups"))
            .and_then(Value::as_array)
    });

    let mut out = Vec::new();
    let Some(groups) = groups else {
        return out;
    };
    for group in groups {
        if let Some(window) = weekly_window(group) {
            out.push(window);
        }
    }
    out
}

/// One model-family group's weekly bucket.
fn weekly_window(group: &Value) -> Option<Window> {
    let buckets = group.get("buckets").and_then(Value::as_array)?;
    // The window type is inferred from the bucket's own text: there is no field for it.
    let bucket = buckets.iter().find(|bucket| {
        let text = format!(
            "{} {}",
            bucket.get("bucketId").and_then(Value::as_str).unwrap_or(""),
            bucket
                .get("displayName")
                .and_then(Value::as_str)
                .unwrap_or("")
        )
        .to_lowercase();
        text.split(|character: char| !character.is_ascii_alphanumeric())
            .any(|word| word == "weekly")
    })?;
    if bucket.get("disabled").and_then(Value::as_bool) == Some(true) {
        return None;
    }

    let display_name = group
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())?;
    let slug = slugify_group(display_name)?;

    // A bucket with no fraction and no reset instant has not started; upstream skips the row. One
    // that names a reset instant is spent and must be reported as such.
    let reported = reported_fraction(bucket)?;
    let reset = bucket.get("resetTime").cloned().unwrap_or(Value::Null);
    let reset_at = crate::quota::types::parse_reset_time(&reset);
    let unlimited = reset_at.is_none() && reported >= 1.0;
    let total = NORMALIZED_BASE;
    let remaining = (total * reported).round();
    let used = if unlimited {
        0.0
    } else {
        (total - remaining).max(0.0)
    };

    Some(Window {
        key: format!("{slug}_weekly"),
        display_key: display_name.to_owned(),
        family: WindowFamily::from_seconds(WEEKLY_SECONDS),
        used,
        total: if unlimited { 0.0 } else { total },
        reported: true,
        unlimited,
        reset,
        source: SOURCE_WEEKLY,
        scope: group_family(display_name),
    })
}

/// A finite `remainingFraction` clamped to `0.0..=1.0`.
fn fraction(bucket: &Value) -> Option<f64> {
    let value = bucket.get("remainingFraction")?;
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then(|| number.clamp(0.0, 1.0))
}

/// The remainder a bucket implies, in either spelling Google uses for a spent window.
///
/// An explicit `remainingFraction` is the measurement and is taken as given. Its absence is only
/// "unknown" when the bucket carries no `resetTime` either: a bucket that names a reset instant has
/// been consumed and will refill, and the catalog endpoint sends exactly that shape — `resetTime`
/// with the zero fraction dropped — for every model the account has used up. This was read as an
/// untouched window for a long time, which is why a fully spent free-tier account rendered as
/// `0/1000` while every inference call was refused with `429 RESOURCE_EXHAUSTED`.
fn reported_fraction(bucket: &Value) -> Option<f64> {
    fraction(bucket).or_else(|| {
        bucket
            .get("resetTime")
            .filter(|value| !value.is_null())
            .map(|_| 0.0)
    })
}

/// The group display name as a quota-key slug, upstream's `slugifyGroupWeeklyKey`.
fn slugify_group(display_name: &str) -> Option<String> {
    let slug = display_name
        .to_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty() && *word != "model" && *word != "models" && *word != "and")
        .collect::<Vec<_>>()
        .join("_");
    (!slug.is_empty()).then_some(slug)
}

/// The allowance family a model belongs to, from `antigravityQuotaFamily.ts`.
///
/// Gemini and Claude/GPT models draw on separate Antigravity allowances, so the family is carried
/// on every model row to keep them from being read as one pot. Unknown models stay `other`.
pub fn quota_family(model: &str) -> &'static str {
    let normalized = model.trim().to_lowercase();
    let normalized = normalized
        .strip_prefix("antigravity/")
        .or_else(|| normalized.strip_prefix("agy/"))
        .unwrap_or(&normalized);
    let bare = match normalized.split_once('/') {
        Some((_, bare)) => bare,
        None => normalized,
    };

    if bare.starts_with("gemini-") || bare.contains("/gemini-") || bare.contains("gemini") {
        "gemini"
    } else if bare.starts_with("claude-")
        || bare.starts_with("cloud-")
        || bare.contains("/claude-")
        || bare.contains("/cloud-")
        || bare.contains("anthropic")
    {
        "claude"
    } else {
        "other"
    }
}

/// The allowance family a weekly group describes, from its display name.
fn group_family(display_name: &str) -> &'static str {
    let lowered = display_name.to_lowercase();
    if lowered.contains("gemini") {
        "gemini"
    } else if lowered.contains("claude") || lowered.contains("gpt") {
        "claude"
    } else {
        "other"
    }
}

/// Build [`QuotaWindow`] views of parsed windows.
fn windows_from(windows: Vec<Window>) -> Vec<QuotaWindow> {
    windows
        .into_iter()
        .map(|window| {
            let mut out = QuotaWindow::from_quota(window.family, &window.to_usage_quota())
                .with_key(window.key.clone());
            out.display_name = Some(window.display_key.clone());
            out
        })
        .collect()
}

/// An upstream status as an error. Never invents a quota for a failed read.
fn status_error(path: &str, status: u16) -> Error {
    match status {
        401 | 403 => Error::Config(format!(
            "antigravity quota: the upstream rejected the credential for {path} (status {status})"
        )),
        _ => Error::Io(std::io::Error::other(format!(
            "antigravity quota: {path} returned status {status}"
        ))),
    }
}

/// No candidate for a required read answered.
fn unavailable_error(path: &str, last: Option<u16>) -> Error {
    match last {
        Some(status) => Error::NotFound(format!(
            "antigravity quota: no base URL answered {path} (last status {status})"
        )),
        None => Error::NotFound(format!("antigravity quota: no base URL answered {path}")),
    }
}
