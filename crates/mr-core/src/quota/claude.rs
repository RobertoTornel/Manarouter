//! Anthropic Claude (Claude Code OAuth) usage.
//!
//! Ported from OmniRoute's per-provider usage fetcher (MIT, © 2026 diegosouzapw):
//! `open-sse/services/usage/claude.ts` (`getClaudeUsage`) and
//! `open-sse/services/usage/claudeQuota.ts` (`normalizeClaudeUsageQuotas`). The endpoint is the
//! undocumented Claude Code OAuth usage read at `https://api.anthropic.com/api/oauth/usage`.
//!
//! Four details are deliberate, because they are what keeps the panel honest:
//!
//! * **The `anthropic-beta` header is not optional.** `oauth-2025-04-20` is what makes this
//!   undocumented endpoint answer at all. It is asserted in a test so a future refactor cannot
//!   quietly drop it.
//! * **`utilization` is a percentage used, not a count.** `total` is always `100`, so
//!   `remaining = max(0, 100 - used)`. The payload reports the fraction, so the reported
//!   constructor is used.
//! * **A missing percentage is a sentinel, not exhaustion.** The current `limits[]` shape may omit
//!   `percent`/`utilization`; that row becomes [`UsageQuota::from_usage_unreported`] with
//!   `fraction_reported = false`, never a fabricated `0%`. This is the whole point of the flag.
//! * **`isActive`/`severity` are kept.** Upstream, whether a window blocks routing is decided by
//!   those two fields, not by the percentage, so they ride along as detail rows.
//!
//! Both response shapes are accepted. The legacy shape is `five_hour` / `seven_day` /
//! `seven_day_<codename>`; the current shape is a `limits[]` array whose entries carry
//! `kind: session | weekly_all | weekly_scoped`. A payload may contain both; the `limits[]` entry
//! wins for a key it repeats, exactly as `normalizeClaudeUsageQuotas` does.
//!
//! Only the OAuth endpoint is ported. OmniRoute's legacy fallback (`/v1/settings` plus the
//! per-organization usage endpoint) needs an organization id that the account model here does not
//! carry, and the OAuth read is the surface a Claude Code account actually uses.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::dialect::Dialect;
use crate::error::{Error, Result};
use crate::quota::http::QuotaRequest;
use crate::quota::registry::{QuotaAccount, QuotaFetchContext, QuotaFetcher};
use crate::quota::types::{QuotaDetail, QuotaWindow, UsageQuota, WindowFamily};

/// The Claude Code OAuth usage read.
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// The beta flag the undocumented endpoint requires.
pub const OAUTH_BETA: &str = "oauth-2025-04-20";

/// The captured `claude-cli` release the `User-Agent` is pinned to, from OmniRoute's
/// `shared/constants/claudeCodeClient.ts`.
pub const CLAUDE_CODE_VERSION: &str = "2.1.280";

/// Which upstream call produced a row. Kept stable so a cached snapshot stays readable.
const SOURCE: &str = "oauthUsage";

/// Five hours, the real length of a `session` / `five_hour` window.
const SESSION_SECONDS: u64 = 5 * 60 * 60;
/// Seven days, the real length of a `weekly_*` / `seven_day*` window.
const WEEKLY_SECONDS: u64 = 7 * 24 * 60 * 60;

/// Provider ids this fetcher answers for. `claude` is the canonical id; the other two are the
/// spellings an operator is likely to have configured for the same Claude Code account.
const PROVIDER_IDS: [&str; 3] = ["claude", "anthropic", "claude-code"];

/// Anthropic Claude quota, read from the Claude Code OAuth usage endpoint.
#[derive(Debug, Clone, Copy, Default)]
pub struct Claude;

impl Claude {
    /// The registry id.
    pub const ID: &str = "claude";

    /// A fetcher instance, for `QuotaRegistry::register`.
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl QuotaFetcher for Claude {
    fn id(&self) -> &'static str {
        Self::ID
    }

    /// Claude Code's usage endpoint is OAuth-only, so an API-key account is left to whatever
    /// fetcher claims its dialect rather than being sent a request that can only 401.
    fn supports(&self, _dialect: Dialect, provider_id: &str, account: &QuotaAccount) -> bool {
        account.oauth && PROVIDER_IDS.contains(&provider_id)
    }

    async fn fetch(&self, ctx: &QuotaFetchContext) -> Result<UsageQuota> {
        let credential = ctx
            .credential
            .as_ref()
            .filter(|credential| !credential.is_empty())
            .ok_or_else(|| {
                Error::Config(
                    "claude quota: the account has no OAuth credential to present".to_owned(),
                )
            })?;

        let request = QuotaRequest::get(USAGE_URL)
            .header("Accept", "application/json, text/plain, */*")
            .header("Content-Type", "application/json")
            .header("User-Agent", format!("claude-code/{CLAUDE_CODE_VERSION}"))
            // The undocumented endpoint only answers when this beta is requested.
            .header("anthropic-beta", OAUTH_BETA)
            .bearer(credential.expose())
            .timeout(Duration::from_secs(10));

        let response = ctx.http.request(request).await?;
        if !response.is_success() {
            return Err(status_error(response.status));
        }

        let payload = response.json()?;
        parse(&payload).ok_or_else(|| {
            Error::NotFound(
                "claude quota: the response carried no recognisable usage window".to_owned(),
            )
        })
    }
}

/// One window as parsed from the payload, before it is collapsed into an account-level quota.
#[derive(Debug, Clone, PartialEq)]
struct Window {
    /// The semantic key: `session`, `weekly_all`, or `weekly_scoped:<scope>`.
    key: String,
    /// The operator-facing key, shaped as upstream: `session (5h)`, `weekly (7d)`,
    /// `weekly scoped (7d) [model:…]`.
    display_key: String,
    /// The duration band the real window length implies.
    family: WindowFamily,
    /// Percentage used, `0.0..=100.0`.
    used: f64,
    /// Whether the upstream actually reported the percentage.
    reported: bool,
    /// The raw reset value, handed to the `from_usage*` constructors.
    reset: Value,
    /// `kind` / `isActive` / `severity` / scope, kept because they decide routing upstream.
    metadata: Vec<(&'static str, String)>,
}

impl Window {
    /// The normalised quota for this window, through the constructors so the sentinel rule holds.
    fn to_usage_quota(&self) -> UsageQuota {
        if self.reported {
            UsageQuota::from_usage(self.used, 100.0, &self.reset)
        } else {
            UsageQuota::from_usage_unreported(self.used, 100.0, &self.reset)
        }
    }

    /// The detail-row name: the operator-facing key, the **semantic key**, and the
    /// `kind` / `isActive` / `severity` / scope metadata upstream routes on.
    ///
    /// The semantic key is carried in the row, not just the display name, so a detail row can be
    /// traced back to the window it came from — without it a `weekly scoped` row is unattributable
    /// when two scoped windows share a display label.
    fn detail_name(&self) -> String {
        let mut parts = vec![format!("key={}", self.key)];
        parts.extend(
            self.metadata
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        format!("{} [{}]", self.display_key, parts.join(" "))
    }
}

/// Every window a payload describes, keyed as upstream keys it.
///
/// This is the pure parser: no network, no state. Exposed so a caller (or a test) can see each
/// window individually, since [`UsageQuota`] itself carries only the aggregate.
pub fn parse_windows(payload: &Value) -> Vec<QuotaWindow> {
    windows(payload)
        .into_iter()
        .map(|window| {
            let mut out = QuotaWindow::from_quota(window.family, &window.to_usage_quota())
                .with_key(window.key.clone());
            out.display_name = Some(window.display_key.clone());
            out
        })
        .collect()
}

/// The plan label the payload declares: the first non-empty `tier`, `plan` or `subscription_type`.
///
/// Mirrors `getClaudePlanLabel`, including its refusal to report the placeholder labels
/// `claude code` and `unknown`.
pub fn plan_label(payload: &Value) -> Option<String> {
    for key in ["tier", "plan", "subscription_type"] {
        let Some(text) = payload.get(key).and_then(Value::as_str) else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("claude code")
            || trimmed.eq_ignore_ascii_case("unknown")
        {
            continue;
        }
        return Some(trimmed.to_owned());
    }
    None
}

/// Collapse a payload into one account-level quota, or `None` when it carries no usage window.
///
/// The account-wide windows (`session`, `weekly_all`) win over a model-scoped one, and among the
/// candidates the most constrained reported window is chosen — the one that would block routing
/// first. Every window, chosen or not, is attached as a [`QuotaDetail`] so nothing is dropped.
pub fn parse(payload: &Value) -> Option<UsageQuota> {
    let parsed = windows(payload);
    let primary = pick_primary(&parsed)?;

    let mut quota = primary.to_usage_quota().with_source(SOURCE);
    if let Some(label) = plan_label(payload) {
        quota = quota.with_display_name(label);
    }
    for window in &parsed {
        quota = quota.with_detail(QuotaDetail {
            name: window.detail_name(),
            used: window.used,
        });
    }
    Some(quota)
}

/// The binding window: the `session` window when the payload has one, else `weekly_all`, else any
/// window — and within that pool the tightest reported one, then only last an unreported one
/// (unknown is not exhaustion).
///
/// The session window outranks `weekly_all` because it is the one that blocks a request *now*: a
/// 5-hour window at 12.5% used is binding even while the 7-day window sits at 40%. Pooling the two
/// account-wide windows together and taking the tightest would report the weekly figure instead.
fn pick_primary(windows: &[Window]) -> Option<&Window> {
    let pool: Vec<&Window> = match windows.iter().find(|window| window.key == "session") {
        Some(session) => vec![session],
        None => match windows.iter().find(|window| window.key == "weekly_all") {
            Some(weekly) => vec![weekly],
            None => windows.iter().collect(),
        },
    };
    pool.into_iter().min_by(|a, b| rank(a).total_cmp(&rank(b)))
}

/// Sort key for [`pick_primary`]: a reported remainder first, then unknown.
fn rank(window: &Window) -> f64 {
    if window.reported {
        (100.0 - window.used).clamp(0.0, 100.0) / 100.0
    } else {
        3.0
    }
}

/// Parse both response shapes into windows, the current `limits[]` replacing a legacy key.
fn windows(payload: &Value) -> Vec<Window> {
    let mut out = legacy_windows(payload);

    if let Some(limits) = payload.get("limits").and_then(Value::as_array) {
        for (index, limit) in limits.iter().enumerate() {
            if let Some(window) = limit_window(limit, index) {
                // The current shape is authoritative for a key the legacy shape also reported.
                out.retain(|existing| existing.key != window.key);
                out.push(window);
            }
        }
    }
    out
}

/// The legacy shape: `five_hour`, `seven_day`, and `seven_day_<codename>`.
fn legacy_windows(payload: &Value) -> Vec<Window> {
    let mut out = Vec::new();

    if let Some(five_hour) = payload.get("five_hour") {
        if let Some(window) = legacy_window("session", "session (5h)", None, None, five_hour) {
            out.push(window);
        }
    }
    if let Some(seven_day) = payload.get("seven_day") {
        if let Some(window) = legacy_window("weekly_all", "weekly (7d)", None, None, seven_day) {
            out.push(window);
        }
    }

    let Some(object) = payload.as_object() else {
        return out;
    };
    for (key, value) in object {
        let Some(codename) = key.strip_prefix("seven_day_") else {
            continue;
        };
        // `seven_day_*` suffixes are Anthropic codenames; `omelette` is the one upstream already
        // maps to a public name. The raw codename is carried through in the window key and in a
        // detail row, so nothing is lost for a codename upstream has not mapped.
        let model = match codename {
            "omelette" => "designer".to_owned(),
            other => other.to_owned(),
        };
        let semantic = format!("weekly_scoped:{codename}");
        let display = format!("weekly scoped (7d) [model:{model}]");
        if let Some(window) =
            legacy_window(&semantic, &display, Some(&model), Some(codename), value)
        {
            out.push(window);
        }
    }
    out
}

/// One legacy window. Upstream returns `null` when `utilization` is absent, so this does too.
fn legacy_window(
    key: &str,
    display_key: &str,
    scope: Option<&str>,
    codename: Option<&str>,
    window: &Value,
) -> Option<Window> {
    let used = safe_percentage(window.get("utilization"))?;
    let mut metadata = Vec::new();
    if let Some(scope) = scope {
        metadata.push(("scope", format!("model:{scope}")));
    }
    if let Some(codename) = codename {
        metadata.push(("codename", codename.to_owned()));
    }
    Some(Window {
        key: key.to_owned(),
        display_key: display_key.to_owned(),
        family: family_for(key),
        used,
        reported: true,
        reset: window.get("resets_at").cloned().unwrap_or(Value::Null),
        metadata,
    })
}

/// One entry of the current `limits[]` shape.
fn limit_window(limit: &Value, index: usize) -> Option<Window> {
    let kind = limit.get("kind").and_then(Value::as_str)?;
    if !matches!(kind, "session" | "weekly_all" | "weekly_scoped") {
        return None;
    }

    let percent = limit_percent(limit);
    let model = limit_model(limit);
    let surface = limit
        .get("scope")
        .and_then(|scope| scope.get("surface"))
        .and_then(|surface| surface.get("display_name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());

    // The scope token names the key. An unresolved scope is numbered so two of them stay distinct,
    // exactly as upstream's `#<index>` suffix does.
    let (key, display_key) = match kind {
        "session" => ("session".to_owned(), "session (5h)".to_owned()),
        "weekly_all" => ("weekly_all".to_owned(), "weekly (7d)".to_owned()),
        _ => {
            let scope = model
                .as_ref()
                .map(|model| model.label.as_str())
                .or(surface)
                .map(str::to_owned);
            match scope {
                Some(scope) => (
                    format!("weekly_scoped:{}", normalize_token(&scope)),
                    format!("weekly scoped (7d) [model:{scope}]"),
                ),
                None => (
                    format!("weekly_scoped:unresolved#{index}"),
                    format!("weekly scoped (7d) [model:unresolved #{index}]"),
                ),
            }
        }
    };

    let mut metadata = vec![
        ("kind", kind.to_owned()),
        (
            "active",
            limit
                .get("isActive")
                .or_else(|| limit.get("is_active"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                .to_string(),
        ),
    ];
    if let Some(severity) = limit.get("severity").and_then(Value::as_str).map(str::trim) {
        if !severity.is_empty() {
            metadata.push(("severity", severity.to_owned()));
        }
    }
    if let Some(model) = &model {
        metadata.push((
            "model",
            model.id.clone().unwrap_or_else(|| model.label.clone()),
        ));
    }
    if let Some(surface) = surface {
        metadata.push(("surface", surface.to_owned()));
    }

    Some(Window {
        family: family_for(&key),
        key,
        display_key,
        used: percent.unwrap_or(0.0),
        reported: percent.is_some(),
        reset: ["resetsAt", "resets_at", "resetAt", "reset_at"]
            .iter()
            .find_map(|name| limit.get(*name))
            .cloned()
            .unwrap_or(Value::Null),
        metadata,
    })
}

/// The scope model of a `limits[]` entry, from either a bare string or an object.
struct LimitModel {
    /// The model id, when the payload gave one.
    id: Option<String>,
    /// The best human label: display name, then id.
    label: String,
}

fn limit_model(limit: &Value) -> Option<LimitModel> {
    let model = limit.get("scope")?.get("model")?;
    if let Some(id) = model.as_str().map(str::trim).filter(|id| !id.is_empty()) {
        return Some(LimitModel {
            id: Some(id.to_owned()),
            label: id.to_owned(),
        });
    }
    let id = ["id", "model_id", "modelId"]
        .iter()
        .find_map(|key| non_empty_str(model.get(*key)));
    let display = ["displayName", "display_name", "name"]
        .iter()
        .find_map(|key| non_empty_str(model.get(*key)));
    let label = display.or(id)?.to_owned();
    Some(LimitModel {
        id: id.map(str::to_owned),
        label,
    })
}

/// The percentage a `limits[]` entry reports, requiring the `0..=100` range upstream enforces.
fn limit_percent(limit: &Value) -> Option<f64> {
    ["percent", "utilization", "percentage"]
        .iter()
        .find_map(|key| safe_percentage(limit.get(*key)))
        .filter(|percent| (0.0..=100.0).contains(percent))
}

/// The family a semantic key belongs to, from the window's *real* length.
fn family_for(key: &str) -> WindowFamily {
    if key == "session" {
        WindowFamily::from_seconds(SESSION_SECONDS)
    } else {
        WindowFamily::from_seconds(WEEKLY_SECONDS)
    }
}

/// A finite percentage from a JSON number, or from a numeric string some captures use.
fn safe_percentage(value: Option<&Value>) -> Option<f64> {
    let value = value?;
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn non_empty_str(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The lowercased, hyphen-joined token upstream uses to keep unresolved scopes distinct.
fn normalize_token(value: &str) -> String {
    value
        .to_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// An upstream status as an error. Never invents a quota for a failed read.
fn status_error(status: u16) -> Error {
    match status {
        401 | 403 => Error::Config(format!(
            "claude quota: the upstream rejected the credential (status {status})"
        )),
        404 => Error::NotFound(
            "claude quota: the OAuth usage endpoint was not found for this account".to_owned(),
        ),
        _ => Error::Io(std::io::Error::other(format!(
            "claude quota: the upstream returned status {status}"
        ))),
    }
}
