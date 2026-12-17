//! The candidate list: which paths to try when no fetcher knows where a provider publishes a quota.
//!
//! Every other reader in this module is written for a provider somebody already reverse-engineered:
//! it knows the URL, the auth and the response shape, and hard-codes all three. That leaves the long
//! tail — a self-hosted gateway, a reseller, a provider nobody has written a fetcher for — with
//! nothing: [`crate::quota::openai_compat::OpenAiCompat`] can read a quota *if the operator declares
//! `quotaEndpoint`*, and otherwise reports that it knows nothing.
//!
//! This module is the middle ground. There is no standard place an OpenAI-compatible upstream
//! publishes a balance, but there are only a handful of places anybody uses, so the router tries
//! them **in order and stops at the first that answers**. The list is configuration
//! ([`QuotaProbeConfig`], the `quotaProbe` section of the config file), an account may override it,
//! and the walk never leaves the account's own base URL.
//!
//! # The rules the walk keeps
//!
//! * **Relative paths only.** A candidate is a path (`/v1/balance`), never a URL. Every request is
//!   assembled from the *origin* of the account's own `base_url` plus that path, and the assembled
//!   URL is parsed and its host compared with the origin's before anything is sent. A declaration
//!   carrying a scheme or a second host is a configuration error naming the entry, not a request to
//!   somebody else's server — a config file that can make the router fetch an arbitrary host is a
//!   way to leak a credential, and the credential is exactly what a probe sends.
//! * **404 and 405 mean "not here", everything else non-2xx means "stop".** Those two statuses are
//!   what an upstream returns for a path it does not serve, which is the expected answer for most of
//!   the candidates. A 500 or a 429 is a statement about the upstream, not about the path, and
//!   walking on would be hammering a provider that is already unhappy.
//! * **Bounded.** The default list is nine paths plus at most one `POST`, and a configured list is
//!   truncated at [`MAX_PROBE_REQUESTS`]. One unreachable host therefore costs one pass, not a loop.
//! * **A 2xx is only an answer if a number came back with it.** The body is read by the *existing*
//!   conventional extractor ([`crate::quota::openai_compat::conventional_quota`]) — including its
//!   refusal to emit a row with no `total` — so this module adds no second opinion about what a
//!   quota body looks like. A 2xx whose body resolves nothing is a candidate that did not answer,
//!   and the walk continues.
//! * **Headers are the fallback, and only the fallback.** Some upstreams report the remaining
//!   allowance in `x-ratelimit-*`, `x-balance-*` or `x-credit*` response headers and never in a
//!   body. Those are read **only** when no candidate's body produced a quota, and a limit with no
//!   consumption figure attached is reported with `fraction_reported = false` rather than as a
//!   `used == total` guess. A `0` limit is not a denominator: no `0/0` row is ever emitted.
//! * **Off is off.** Nothing here runs on a timer. The walk happens inside one
//!   [`QuotaFetcher::fetch`](crate::quota::registry::QuotaFetcher::fetch) call, which the
//!   control plane makes only when the quota subsystem is enabled, and `quotaProbe.enabled = false`
//!   stops it inside as well.
//!
//! # The one candidate that is not a `GET`
//!
//! The last candidate is `POST /v1/chat/completions` with a one-token body, read for its *headers*:
//! it is the only endpoint an OpenAI-compatible upstream is guaranteed to have, so when nothing else
//! is served it is the last place a rate-limit header can come from. Its body is never a request for
//! a completion anyone reads, and it **does** spend a token of real quota, which is why it runs last
//! and only when a model id has been configured for it (`quotaProbe.model`). No model id is
//! hard-coded here: inventing one would send a probe to a model the account may not have.

use std::collections::BTreeMap;

use http::Uri;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::error::{Error, Result};
use crate::quota::http::{QuotaRequest, QuotaResponse};
use crate::quota::openai_compat::{conventional_quota, OpenAiCompat, QUOTA_ENDPOINT_TIMEOUT};
use crate::quota::registry::{
    QuotaAccount, QuotaCredential, QuotaFetchContext, QUOTA_ENDPOINT_KEY,
};
use crate::quota::types::UsageQuota;

/// The account-extra key that overrides the candidate list, the sibling of
/// [`QUOTA_ENDPOINT_KEY`](crate::quota::registry::QUOTA_ENDPOINT_KEY).
///
/// A path list, or an object with `paths`, `enabled`, `chat_completion_probe` and `model`:
///
/// ```json
/// { "quotaProbe": ["/v1/credits", "/v1/balance"] }
/// ```
///
/// ```json
/// { "quotaProbe": { "paths": ["/api/v1/key"], "model": "the-model-this-account-uses" } }
/// ```
pub const QUOTA_PROBE_KEY: &str = "quotaProbe";

/// The paths tried, in order, by default.
///
/// Ordered by how commonly an OpenAI-compatible upstream serves them: the two `balance` spellings a
/// reseller usually exposes, the two `key` spellings a self-hosted gateway usually exposes, then the
/// per-user and billing shapes, then the plain usage ones. Every one of them is a `GET`.
pub const DEFAULT_QUOTA_PROBE_PATHS: [&str; 9] = [
    "/v1/balance",
    "/api/balance",
    "/api/v1/key",
    "/v1/key",
    "/v1/user/info",
    "/v1/dashboard/billing/subscription",
    "/v1/credits",
    "/v1/quota",
    "/v1/usage",
];

/// The one candidate that is a `POST`, tried after every path in the list.
pub const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";

/// Hard ceiling on how many requests one walk may make, however long the configured list is.
///
/// The default list needs ten. The ceiling exists because the list is operator-editable and an
/// account's credential is spent on every request: a list of two hundred paths under one account
/// would be a denial of service against the account itself.
pub const MAX_PROBE_REQUESTS: usize = 25;

/// Statuses that mean "this upstream does not serve that path", and so end one candidate rather
/// than the walk.
const UNSUPPORTED_STATUSES: [u16; 2] = [404, 405];

/// The header families read when no body answered, in the order they are preferred.
///
/// `None` for the limit means the family is never reported: without a denominator there is no
/// fraction, and every construction of one here would be an invention.
const HEADER_FAMILIES: [(&str, &[&str], &[&str]); 3] = [
    (
        "requests",
        &["x-ratelimit-limit-requests"],
        &["x-ratelimit-remaining-requests"],
    ),
    (
        "tokens",
        &["x-ratelimit-limit-tokens"],
        &["x-ratelimit-remaining-tokens"],
    ),
    (
        "credits",
        &[
            "x-credit-limit",
            "x-credit-total",
            "x-balance-limit",
            "x-balance-total",
            "x-balance",
        ],
        &[
            "x-credit-remaining",
            "x-credit-balance",
            "x-balance-remaining",
            "x-balance-available",
        ],
    ),
];

/// Which candidate paths to try, and whether to try them at all.
///
/// This is the type of the root configuration section — `quotaProbe` in the config file, next to
/// `quota`, with `quota_probe` accepted as the snake_case spelling to match the rest of the file —
/// and of one account's own declaration under the same `quotaProbe` key in its `extra`, which wins
/// over it. Both default to [`DEFAULT_QUOTA_PROBE_PATHS`], so a configuration written before this
/// existed keeps the documented behaviour without being rewritten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaProbeConfig {
    /// Whether the walk runs. `false` means the fallback reader reports that it knows nothing,
    /// exactly as it did before this section existed.
    pub enabled: bool,
    /// The candidate paths, in the order they are tried.
    pub paths: Vec<String>,
    /// Whether `POST /v1/chat/completions` is tried after the paths. Turn it off for an account
    /// where spending a token on a probe is unacceptable.
    #[serde(alias = "chatCompletionProbe")]
    pub chat_completion_probe: bool,
    /// Anything else the operator wrote here, preserved across a round trip.
    ///
    /// `model` is read from it when the one-token `POST` candidate runs: the probe has to name a
    /// model, and naming one here — rather than in this file — keeps a model id an operator's
    /// choice and not a hard-coded guess.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Default for QuotaProbeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            paths: DEFAULT_QUOTA_PROBE_PATHS
                .iter()
                .map(|path| (*path).to_owned())
                .collect(),
            chat_completion_probe: true,
            extra: Map::new(),
        }
    }
}

/// Why one candidate path cannot be probed, or `None` when it is usable.
///
/// Shared by config validation — so a typo is reported when the file is loaded, naming the entry —
/// and by the walk itself, which refuses the same entries at runtime. The second check is not
/// redundant: an account's own `quotaProbe` list never passes through the config validator.
pub fn probe_path_problem(path: &str) -> Option<String> {
    if path.trim().is_empty() {
        return Some(format!("the quota probe entry {path:?} is empty"));
    }
    if path.contains("://") || path.starts_with("//") {
        return Some(format!(
            "the quota probe entry {path:?} is an absolute URL; a candidate is a path on the \
             account's own base URL, so it must start with a single `/` and name no host"
        ));
    }
    if !path.starts_with('/') {
        return Some(format!(
            "the quota probe entry {path:?} must start with `/`: a candidate is a path on the \
             provider's own base URL, not a URL"
        ));
    }
    if path.contains('#') {
        return Some(format!(
            "the quota probe entry {path:?} carries a fragment, which is never sent to a server"
        ));
    }
    if let Some(bad) = path
        .chars()
        .find(|character| character.is_control() || *character == ' ')
    {
        return Some(format!(
            "the quota probe entry {path:?} contains a space or control character ({bad:?})"
        ));
    }
    None
}

/// Check every entry of a candidate list, naming the one that is wrong.
///
/// `label` is what the message calls the list (`quotaProbe.paths`, or `quotaProbe` for an account's
/// inline declaration).
pub fn validate_probe_paths(label: &str, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            probe_path_problem(path).map(|problem| format!("{label}[{index}]: {problem}"))
        })
        .collect()
}

/// The list the walk uses, after validation.
fn usable_paths(label: &str, paths: &[String]) -> Result<Vec<String>> {
    match validate_probe_paths(label, paths).into_iter().next() {
        Some(problem) => Err(Error::Config(problem)),
        None => Ok(paths.to_vec()),
    }
}

/// The origin of a configured base URL, as `(origin, host)`.
///
/// `None` when the value names no host, or names one over a scheme this reader will not use. The
/// parse is deliberately as tolerant as [`crate::quota::registry::base_url_host`]'s — a base URL in
/// a config file is typed by a person, and `api.example.test/v1` is as good as
/// `https://api.example.test/v1` — but it keeps the **port**, which is the part that is easy to
/// drop and the part a self-hosted gateway needs.
fn probe_origin(base_url: &str) -> Option<(String, String)> {
    let trimmed = base_url.trim();
    let (scheme, rest) = match trimmed.find("://") {
        Some(index) => (&trimmed[..index], &trimmed[index + 3..]),
        None => ("https", trimmed),
    };
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    // The authority ends at the first `/`, `?` or `#`; the rest is the base path, which a candidate
    // path replaces rather than appends to.
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    // `user:password@host`: everything up to the last `@` is userinfo, and a credential in a base
    // URL is not something a probe should resend from a different one.
    let authority = match authority.rfind('@') {
        Some(index) => &authority[index + 1..],
        None => authority,
    };
    if authority.is_empty() {
        return None;
    }
    let origin = format!("{scheme}://{authority}");
    let uri: Uri = origin.parse().ok()?;
    let host = uri.host()?.to_owned();
    if uri.query().is_some() || uri.path() != "/" {
        // The origin is scheme and authority only; anything else means the value did not parse the
        // way it was read above, so it is refused rather than guessed at.
        return None;
    }
    Some((origin, host))
}

/// One candidate's URL: the account's own origin plus a relative path, or a configuration error.
///
/// The assembled URL is parsed again and its host compared with the origin's. With the path check
/// above, that comparison cannot fail today; it is here because it is the invariant that keeps a
/// credential on the host it belongs to, and an invariant that is only argued for in a comment is
/// one refactor away from being untrue.
fn probe_url(origin: &str, host: &str, path: &str) -> Result<String> {
    if let Some(problem) = probe_path_problem(path) {
        return Err(Error::Config(problem));
    }
    let url = format!("{origin}{path}");
    let uri: Uri = url.parse().map_err(|_| {
        Error::Config(format!(
            "the quota probe entry {path:?} is not a usable request path"
        ))
    })?;
    match uri.host() {
        Some(other) if other == host => Ok(url),
        _ => Err(Error::Config(format!(
            "the quota probe entry {path:?} does not resolve to the account's own host, so it was \
             not requested"
        ))),
    }
}

/// One request built from a candidate.
fn probe_request(url: String, credential: Option<&QuotaCredential>) -> QuotaRequest {
    let request = QuotaRequest::get(url)
        .header("accept", "application/json")
        .timeout(QUOTA_ENDPOINT_TIMEOUT);
    match credential {
        Some(credential) => request.bearer(credential.expose()),
        None => request,
    }
}

/// What one candidate's reply means for the walk.
enum Outcome {
    /// A quota was read; the walk is over and this is the answer.
    Answered(UsageQuota),
    /// This candidate did not answer. The `Some` is a header-only row held in reserve for the end of
    /// the walk.
    Continue(Option<UsageQuota>),
    /// Stop the walk here.
    Stop(Error),
}

/// Read one reply.
fn interpret(response: &QuotaResponse, provider_id: &str, path: &str) -> Outcome {
    if UNSUPPORTED_STATUSES.contains(&response.status) {
        tracing::debug!(provider = %provider_id, path, status = response.status, "candidate quota path is not served");
        return Outcome::Continue(None);
    }
    if !response.is_success() {
        return Outcome::Stop(Error::InvalidState(format!(
            "provider {provider_id:?} answered {} for the quota probe {path:?}",
            response.status
        )));
    }

    // The conventional extractor decides whether the body is a statement about a quota at all. Its
    // `NotFound` is the walk's "nothing resolvable here" — including its refusal of a body with no
    // `total`, which is what keeps a `0/0` row out of the panel.
    if let Ok(body) = response.json() {
        match conventional_quota(&body, provider_id) {
            Ok(quota) => {
                return Outcome::Answered(quota.with_source(probe_source(path, false)));
            }
            Err(Error::NotFound(reason)) => {
                tracing::debug!(provider = %provider_id, path, reason = %reason, "candidate quota path answered without a quota");
            }
            Err(other) => return Outcome::Stop(other),
        }
    }
    Outcome::Continue(
        quota_from_headers(response).map(|quota| quota.with_source(probe_source(path, true))),
    )
}

/// The `source` the walk stamps on a reading it produced: the fetcher, the candidate that answered,
/// and whether the number came from that candidate's body or from its response headers.
///
/// This is not a log line. `source` is the one field the cached snapshot carries about *where* a
/// reading came from, so the panel shows it back to the operator — `read from /v1/balance` — and the
/// shape below is the contract that read relies on. It keeps the fetcher id first, so a reader that
/// only knows the old value still sees a name it recognises.
fn probe_source(path: &str, from_headers: bool) -> String {
    if from_headers {
        format!("{} {path} (headers)", OpenAiCompat::ID)
    } else {
        format!("{} {path}", OpenAiCompat::ID)
    }
}

/// A numeric header value, if the header is present and reads as a finite number.
fn header_number(response: &QuotaResponse, names: &[&str]) -> Option<f64> {
    names
        .iter()
        .find_map(|name| response.header(name))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

/// The last resort: a quota read from response headers.
///
/// Only a family with a **positive** limit is reported. A limit with a remaining figure becomes a
/// reported fraction; a limit on its own becomes a row whose fraction was *not* reported, which is
/// the same rule [`crate::quota::openai_compat::map_quota`] applies to a `total` with no
/// consumption, and for the same reason: `used = total - 0` would forge an exhausted account.
fn quota_from_headers(response: &QuotaResponse) -> Option<UsageQuota> {
    for (label, limit_keys, remaining_keys) in HEADER_FAMILIES {
        let Some(limit) = header_number(response, limit_keys) else {
            continue;
        };
        if limit <= 0.0 {
            // Not a denominator. `x-ratelimit-limit-requests: 0` is a provider saying "no limit
            // applies", not a fraction of zero, so no row is emitted for it.
            continue;
        }
        let quota = match header_number(response, remaining_keys) {
            Some(remaining) => UsageQuota::from_counts(limit - remaining, limit, None),
            None => UsageQuota::from_counts_unreported(limit, limit, None),
        };
        return Some(
            quota
                .with_source(OpenAiCompat::ID)
                .with_display_name(format!("rate limit ({label})")),
        );
    }
    None
}

/// The one field of the declaration that is not a path: the model the one-token `POST` names.
fn probe_model(config: &QuotaProbeConfig) -> Result<Option<String>> {
    match config.extra.get("model") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(model)) => {
            let model = model.trim();
            Ok((!model.is_empty()).then(|| model.to_owned()))
        }
        Some(_) => Err(Error::Config(
            "the quota probe `model` must be a string (the model id the one-token \
             `POST /v1/chat/completions` probe may name)"
                .to_owned(),
        )),
    }
}

/// A list of paths, or a configuration error naming what was not a string.
fn string_list(label: &str, value: &Value) -> Result<Vec<String>> {
    let items = value
        .as_array()
        .ok_or_else(|| Error::Config(format!("the account's `{label}` must be a list of paths")))?;
    items
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                Error::Config(format!(
                    "the account's `{label}` entries must be strings; found {item}"
                ))
            })
        })
        .collect()
}

/// A boolean field, or a configuration error.
fn bool_field(label: &str, key: &str, value: &Value) -> Result<bool> {
    value.as_bool().ok_or_else(|| {
        Error::Config(format!(
            "the account's `{label}` `{key}` must be true or false; found {value}"
        ))
    })
}

/// The account's own declaration folded over the configured list.
///
/// A list wins for the paths and leaves everything else as configured; an object may set any of the
/// three fields and inherits the rest, so an account that only wants a different model does not
/// have to repeat the list.
fn account_probe(configured: &QuotaProbeConfig, declared: &Value) -> Result<QuotaProbeConfig> {
    match declared {
        Value::Array(_) => Ok(QuotaProbeConfig {
            paths: string_list(QUOTA_PROBE_KEY, declared)?,
            ..configured.clone()
        }),
        Value::Object(map) => {
            let mut config = configured.clone();
            for (key, value) in map {
                match key.as_str() {
                    "enabled" => config.enabled = bool_field(QUOTA_PROBE_KEY, key, value)?,
                    "paths" => {
                        config.paths = string_list(&format!("{QUOTA_PROBE_KEY}.paths"), value)?
                    }
                    "chat_completion_probe" | "chatCompletionProbe" => {
                        config.chat_completion_probe = bool_field(QUOTA_PROBE_KEY, key, value)?
                    }
                    _ => {
                        config.extra.insert(key.clone(), value.clone());
                    }
                }
            }
            Ok(config)
        }
        _ => Err(Error::Config(format!(
            "the account's `{QUOTA_PROBE_KEY}` must be a list of paths, or an object with `paths`, \
             `enabled`, `chat_completion_probe` and `model`"
        ))),
    }
}

/// The list to walk: the account's declaration, else the caller's configuration, else the default.
pub fn resolve_config(
    extra: &BTreeMap<String, Value>,
    configured: Option<&QuotaProbeConfig>,
) -> Result<QuotaProbeConfig> {
    let configured = configured.cloned().unwrap_or_default();
    match extra.get(QUOTA_PROBE_KEY) {
        None | Some(Value::Null) => Ok(configured),
        Some(declared) => account_probe(&configured, declared),
    }
}

/// The configured list for an account, with the account's own declaration folded in.
pub fn config_for(ctx: &QuotaFetchContext) -> Result<QuotaProbeConfig> {
    resolve_config(&ctx.account.extra, ctx.quota_probe.as_ref())
}

/// Walk the candidate list, returning the first quota anything reports.
///
/// `Err(Error::NotFound)` means every candidate was tried and none of them said anything about a
/// quota — the normal answer for a provider that has no such endpoint, and the reason this is a
/// fallback rather than a guess. `Err(Error::Config)` means the declaration is unusable and
/// **nothing was sent**. Any other error means a candidate stopped the walk.
pub async fn walk(ctx: &QuotaFetchContext) -> Result<UsageQuota> {
    let config = config_for(ctx)?;
    if !config.enabled {
        return Err(Error::NotFound(format!(
            "provider {:?} has no dedicated quota fetcher, declares no `{QUOTA_ENDPOINT_KEY}`, and \
             the `{QUOTA_PROBE_KEY}` walk is switched off",
            ctx.provider_id
        )));
    }
    let paths = usable_paths("quotaProbe.paths", &config.paths)?;
    let credential = ctx
        .credential
        .as_ref()
        .filter(|credential| !credential.is_empty());
    let Some(base_url) = ctx.base_url.as_deref() else {
        return Err(Error::NotFound(format!(
            "provider {:?} has no dedicated quota fetcher, declares no `{QUOTA_ENDPOINT_KEY}`, and \
             the account has no base URL to probe",
            ctx.provider_id
        )));
    };
    let Some((origin, host)) = probe_origin(base_url) else {
        return Err(Error::Config(format!(
            "provider {:?} has no usable base URL to probe (a candidate path is relative to its \
             host)",
            ctx.provider_id
        )));
    };

    let mut attempted = 0usize;
    // Held in reserve: only a walk that never read a quota from a body falls back to it.
    let mut from_headers: Option<UsageQuota> = None;
    tracing::debug!(
        provider = %ctx.provider_id,
        candidates = paths.len().min(MAX_PROBE_REQUESTS),
        "probing candidate quota paths"
    );

    for path in paths.iter().take(MAX_PROBE_REQUESTS) {
        let url = probe_url(&origin, &host, path)?;
        attempted += 1;
        let response = ctx.http.request(probe_request(url, credential)).await?;
        match interpret(&response, &ctx.provider_id, path) {
            Outcome::Answered(quota) => return Ok(quota),
            Outcome::Continue(row) => from_headers = from_headers.or(row),
            Outcome::Stop(error) => {
                tracing::debug!(provider = %ctx.provider_id, path, "quota probe stopped early");
                return match from_headers {
                    Some(quota) => Ok(quota),
                    None => Err(error),
                };
            }
        }
    }

    if config.chat_completion_probe && attempted < MAX_PROBE_REQUESTS {
        match probe_model(&config)? {
            Some(model) => {
                let url = probe_url(&origin, &host, CHAT_COMPLETIONS_PATH)?;
                attempted += 1;
                let body = json!({
                    "model": model,
                    "max_tokens": 1,
                    "messages": [{ "role": "user", "content": "hi" }],
                })
                .to_string();
                let request = QuotaRequest::post_json(url, body)
                    .header("accept", "application/json")
                    .timeout(QUOTA_ENDPOINT_TIMEOUT);
                let request = match credential {
                    Some(credential) => request.bearer(credential.expose()),
                    None => request,
                };
                let response = ctx.http.request(request).await?;
                match interpret(&response, &ctx.provider_id, CHAT_COMPLETIONS_PATH) {
                    Outcome::Answered(quota) => return Ok(quota),
                    Outcome::Continue(row) => from_headers = from_headers.or(row),
                    Outcome::Stop(error) => {
                        return match from_headers {
                            Some(quota) => Ok(quota),
                            None => Err(error),
                        };
                    }
                }
            }
            None => tracing::debug!(
                provider = %ctx.provider_id,
                "a configured `{QUOTA_PROBE_KEY}` `model` is needed to probe {}; skipping it",
                CHAT_COMPLETIONS_PATH
            ),
        }
    }

    match from_headers {
        Some(quota) => Ok(quota),
        None => Err(Error::NotFound(format!(
            "provider {:?} has no dedicated quota fetcher and none of the {} candidate quota paths \
             on its base URL reported a quota",
            ctx.provider_id, attempted
        ))),
    }
}

/// Whether an account asks for the walk at all — the cheap half of [`resolve_config`], for a
/// caller that wants to know before building a context.
pub fn declared_for(account: &QuotaAccount) -> bool {
    account.extra.contains_key(QUOTA_PROBE_KEY)
}

/// Whether a walk would actually be attempted for an account, given the configured section.
///
/// This is the question a caller asks *before* building a fetch context: an `openai-compatible`
/// provider has no dedicated fetcher and declares no `quotaEndpoint`, so a refresh is only worth
/// offering when something will really be sent. The list is resolved exactly as [`walk`] resolves
/// it, so an account that switches the walk off — or empties the list — is not offered and does not
/// collect an "it reported nothing" row on the quota page.
///
/// An **unreadable** declaration counts as `true`: that is a configuration mistake, and a refresh is
/// the one place that reports it in the operator's own terms rather than hiding it.
pub fn walk_configured(
    configured: Option<&QuotaProbeConfig>,
    extra: &BTreeMap<String, Value>,
) -> bool {
    match resolve_config(extra, configured) {
        Err(_) => true,
        Ok(config) => config.enabled && !config.paths.is_empty(),
    }
}
