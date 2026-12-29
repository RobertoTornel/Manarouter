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

pub const QUOTA_PROBE_KEY: &str = "quotaProbe";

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

pub const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";

pub const MAX_PROBE_REQUESTS: usize = 25;

const UNSUPPORTED_STATUSES: [u16; 2] = [404, 405];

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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QuotaProbeConfig {
    pub enabled: bool,
    pub paths: Vec<String>,
    #[serde(alias = "chatCompletionProbe")]
    pub chat_completion_probe: bool,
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

pub fn validate_probe_paths(label: &str, paths: &[String]) -> Vec<String> {
    paths
        .iter()
        .enumerate()
        .filter_map(|(index, path)| {
            probe_path_problem(path).map(|problem| format!("{label}[{index}]: {problem}"))
        })
        .collect()
}

fn usable_paths(label: &str, paths: &[String]) -> Result<Vec<String>> {
    match validate_probe_paths(label, paths).into_iter().next() {
        Some(problem) => Err(Error::Config(problem)),
        None => Ok(paths.to_vec()),
    }
}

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
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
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
        return None;
    }
    Some((origin, host))
}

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

fn probe_request(url: String, credential: Option<&QuotaCredential>) -> QuotaRequest {
    let request = QuotaRequest::get(url)
        .header("accept", "application/json")
        .timeout(QUOTA_ENDPOINT_TIMEOUT);
    match credential {
        Some(credential) => request.bearer(credential.expose()),
        None => request,
    }
}

enum Outcome {
    Answered(UsageQuota),
    Continue(Option<UsageQuota>),
    Stop(Error),
}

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

fn probe_source(path: &str, from_headers: bool) -> String {
    if from_headers {
        format!("{} {path} (headers)", OpenAiCompat::ID)
    } else {
        format!("{} {path}", OpenAiCompat::ID)
    }
}

fn header_number(response: &QuotaResponse, names: &[&str]) -> Option<f64> {
    names
        .iter()
        .find_map(|name| response.header(name))
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
}

fn quota_from_headers(response: &QuotaResponse) -> Option<UsageQuota> {
    for (label, limit_keys, remaining_keys) in HEADER_FAMILIES {
        let Some(limit) = header_number(response, limit_keys) else {
            continue;
        };
        if limit <= 0.0 {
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

fn bool_field(label: &str, key: &str, value: &Value) -> Result<bool> {
    value.as_bool().ok_or_else(|| {
        Error::Config(format!(
            "the account's `{label}` `{key}` must be true or false; found {value}"
        ))
    })
}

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

pub fn config_for(ctx: &QuotaFetchContext) -> Result<QuotaProbeConfig> {
    resolve_config(&ctx.account.extra, ctx.quota_probe.as_ref())
}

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

pub fn declared_for(account: &QuotaAccount) -> bool {
    account.extra.contains_key(QUOTA_PROBE_KEY)
}

pub fn walk_configured(
    configured: Option<&QuotaProbeConfig>,
    extra: &BTreeMap<String, Value>,
) -> bool {
    match resolve_config(extra, configured) {
        Err(_) => true,
        Ok(config) => config.enabled && !config.paths.is_empty(),
    }
}
