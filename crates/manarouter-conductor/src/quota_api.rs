use std::pin::Pin;
use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::stream::{self, StreamExt};
use mr_core::error::Result as CoreResult;
use mr_core::quota::http::{HyperQuotaHttp, QuotaHttp, QuotaRequest, QuotaResponse};
use mr_core::quota::registry::{default_registry, QuotaFetchContext};
use mr_core::quota::types::UsageQuota;
use mr_core::store::{KeyUsageRow, ProviderQuotaState};
use mr_core::usage::estimate_tokens_from_bytes;
use mr_core::{Account, Provider};
use serde_json::{json, Value};

use crate::api::{ApiError, ApiResult};
use crate::state::AppState;

#[derive(Debug)]
struct SharedQuotaHttp(&'static HyperQuotaHttp);

impl QuotaHttp for SharedQuotaHttp {
    fn request<'life0, 'async_trait>(
        &'life0 self,
        request: QuotaRequest,
    ) -> Pin<Box<dyn std::future::Future<Output = CoreResult<QuotaResponse>> + Send + 'async_trait>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        let inner: &'static HyperQuotaHttp = self.0;
        Box::pin(async move { inner.request(request).await })
    }
}

pub fn shared_http() -> CoreResult<Arc<dyn QuotaHttp>> {
    Ok(Arc::new(SharedQuotaHttp(HyperQuotaHttp::shared()?)))
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/quota", axum::routing::get(get_quota))
        .route("/api/quota/refresh", post(refresh_all))
        .route(
            "/api/providers/{id}/accounts/{account_id}/quota/refresh",
            post(refresh_one),
        )
        .route("/api/usage", axum::routing::get(get_usage))
}

#[derive(Debug, Default, serde::Deserialize)]
struct UsageQuery {
    limit: Option<u32>,
    key: Option<String>,
}

const USAGE_LIMIT_MAX: u32 = 500;
const USAGE_LIMIT_DEFAULT: u32 = 50;
const QUOTA_REFRESH_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30 * 60);

async fn get_usage(
    State(state): State<AppState>,
    Query(query): Query<UsageQuery>,
) -> ApiResult<Json<Value>> {
    let limit = query
        .limit
        .unwrap_or(USAGE_LIMIT_DEFAULT)
        .min(USAGE_LIMIT_MAX);
    let rows = state
        .store
        .recent_key_usage(limit, query.key.as_deref())
        .map_err(|e| ApiError::internal(format!("could not read the usage ledger: {e}")))?;

    let mut served = Vec::with_capacity(rows.len());
    let mut requests = 0u64;
    let mut prompt_tokens = 0u64;
    let mut completion_tokens = 0u64;
    let mut cached_tokens = 0u64;
    let mut cache_write_tokens = 0u64;
    let mut estimated_requests = 0u64;
    let mut gpu_requests = 0u64;
    let mut gpu_seconds = 0.0;
    let mut gpu_cost_usd = 0.0;
    let now = mr_core::ids::Millis::now();
    let month_ago = mr_core::ids::Millis(now.as_millis().saturating_sub(30 * 24 * 60 * 60 * 1000));
    if let Ok(totals) = state.store.gpu_usage_totals(month_ago, now) {
        gpu_requests = totals.requests;
        gpu_seconds = totals.gpu_seconds;
        gpu_cost_usd = totals.cost_usd;
    }

    for row in rows {
        let view = usage_row(&row);
        requests += 1;
        prompt_tokens += view.prompt_tokens.unwrap_or(0);
        completion_tokens += view.completion_tokens.unwrap_or(0);
        cached_tokens += view.cached_tokens.unwrap_or(0);
        cache_write_tokens += view.cache_write_tokens.unwrap_or(0);
        if view.estimated {
            estimated_requests += 1;
        }
        served.push(view.json());
    }

    Ok(Json(json!({
        "rows": served,
        "totals": {
            "requests": requests,
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "cached_tokens": cached_tokens,
            "cache_write_tokens": cache_write_tokens,
            "estimated_requests": estimated_requests,
            "gpu_requests": gpu_requests,
            "gpu_seconds": gpu_seconds,
            "gpu_cost_usd": gpu_cost_usd,
        }
    })))
}

struct UsageView {
    id: String,
    client_key_id: String,
    occurred_at: i64,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    provider_prompt_tokens: Option<u64>,
    provider_completion_tokens: Option<u64>,
    estimated: bool,
    provider_reported: bool,
    request_bytes: Option<u64>,
    response_bytes: Option<u64>,
    cached_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    generation_ms: Option<u64>,
    tokens_per_second: Option<f64>,
}

impl UsageView {
    fn json(&self) -> Value {
        json!({
            "id": self.id,
            "client_key_id": self.client_key_id,
            "occurred_at": self.occurred_at,
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "provider_prompt_tokens": self.provider_prompt_tokens,
            "provider_completion_tokens": self.provider_completion_tokens,
            "provider_reported": self.provider_reported,
            "estimated": self.estimated,
            "request_bytes": self.request_bytes,
            "response_bytes": self.response_bytes,
            "cached_tokens": self.cached_tokens,
            "cache_write_tokens": self.cache_write_tokens,
            "generation_ms": self.generation_ms,
            "tokens_per_second": self.tokens_per_second,
        })
    }
}

fn usage_row(row: &KeyUsageRow) -> UsageView {
    let provider_prompt = row.prompt_tokens;
    let provider_completion = row.completion_tokens;
    let (prompt_tokens, prompt_estimated) = match provider_prompt {
        Some(tokens) => (Some(tokens), false),
        None => (
            row.request_bytes.map(estimate_tokens_from_bytes),
            row.request_bytes.is_some(),
        ),
    };
    let (completion_tokens, completion_estimated) = match provider_completion {
        Some(tokens) => (Some(tokens), false),
        None => (
            row.response_bytes.map(estimate_tokens_from_bytes),
            row.response_bytes.is_some(),
        ),
    };

    UsageView {
        id: row.id.clone(),
        client_key_id: row.client_key_id.clone(),
        occurred_at: row.occurred_at.as_millis(),
        prompt_tokens,
        completion_tokens,
        provider_prompt_tokens: provider_prompt,
        provider_completion_tokens: provider_completion,
        estimated: prompt_estimated || completion_estimated,
        provider_reported: provider_prompt.is_some() || provider_completion.is_some(),
        request_bytes: row.request_bytes,
        response_bytes: row.response_bytes,
        cached_tokens: row.cached_tokens,
        cache_write_tokens: row.cache_write_tokens,
        generation_ms: row.generation_ms,
        tokens_per_second: mr_core::usage::tokens_per_second(
            row.completion_tokens,
            row.generation_ms,
        ),
    }
}

async fn get_quota(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    let cached = state
        .store
        .all_provider_quota_state()
        .map_err(|e| ApiError::internal(format!("could not read cached quota: {e}")))?;
    let mut rows = Vec::new();
    for provider in &config.providers {
        for account in &provider.accounts {
            let entry = cached
                .iter()
                .find(|e| e.provider_id == provider.id.as_str() && e.account_id == account.id);
            if entry.is_none() && !reports_quota(provider, account, &config.quota_probe) {
                continue;
            }
            let declared = provider.effective_windows(account);
            rows.push(account_row(
                provider,
                account,
                entry,
                None,
                pool_rows_for(&state, account, declared),
            ));
        }
    }
    Ok(Json(json!({"accounts": rows})))
}

async fn refresh_all(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    if !state.current_config().await.quota.enabled {
        return Err(ApiError::bad(
            "quota_disabled",
            "quota tracking is disabled in config.quota.enabled",
        ));
    }
    let results = refresh_all_accounts(&state).await;
    Ok(Json(json!({"accounts": results})))
}

async fn refresh_all_accounts(state: &AppState) -> Vec<Value> {
    state.reload_from_disk().await;
    let config = state.current_config().await;
    let targets: Vec<_> = config
        .providers
        .iter()
        .flat_map(|p| {
            p.accounts
                .iter()
                .filter(|a| {
                    a.enabled
                        && account_has_credential(a)
                        && reports_quota(p, a, &config.quota_probe)
                })
                .map(move |a| (p.clone(), a.clone()))
        })
        .collect();
    stream::iter(targets.into_iter().map(|(provider, account)| {
        let state = state.clone();
        async move { refresh_account(&state, &provider, &account).await }
    }))
    .buffer_unordered(4)
    .collect()
    .await
}

pub fn account_has_credential(account: &Account) -> bool {
    account.secret_ref.is_some() || account.oauth_ref.is_some()
}

pub fn spawn_quota_refresher(state: AppState) {
    tokio::spawn(async move {
        loop {
            if state.current_config().await.quota.enabled {
                let rows = refresh_all_accounts(&state).await;
                let mut failed = 0usize;
                for row in &rows {
                    if let Some(err) = row.get("error").and_then(Value::as_str) {
                        failed += 1;
                        tracing::warn!(
                            provider = row.get("provider").and_then(|v| v.as_str()).unwrap_or(""),
                            account = row.get("account").and_then(|v| v.as_str()).unwrap_or(""),
                            label = row.get("label").and_then(|v| v.as_str()).unwrap_or(""),
                            error = err,
                            "automatic quota refresh failed for account"
                        );
                    }
                }
                tracing::info!(
                    accounts = rows.len(),
                    failed,
                    "automatic quota sweep complete"
                );
            }
            tokio::time::sleep(QUOTA_REFRESH_INTERVAL).await;
        }
    });
}

async fn refresh_one(
    State(state): State<AppState>,
    Path((provider_id, account_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let config = state.current_config().await;
    if !config.quota.enabled {
        return Err(ApiError::bad(
            "quota_disabled",
            "quota tracking is disabled in config.quota.enabled",
        ));
    }
    let provider = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == provider_id)
        .ok_or_else(|| ApiError::not_found(format!("no provider with id {provider_id}")))?;
    let account = provider
        .accounts
        .iter()
        .find(|a| a.id.as_str() == account_id)
        .ok_or_else(|| ApiError::not_found(format!("no account with id {account_id}")))?;
    let result = refresh_account(&state, provider, account).await;
    Ok(Json(json!({"accounts": [result]})))
}

pub async fn refresh_account(state: &AppState, provider: &Provider, account: &Account) -> Value {
    let result = fetch_and_store(state, provider, account).await;
    let cached = state
        .store
        .provider_quota_state(provider.id.as_str())
        .ok()
        .and_then(|rows| rows.into_iter().find(|row| row.account_id == account.id));
    let declared = provider.effective_windows(account);
    let pool_rows = pool_rows_for(state, account, declared);
    match result {
        Ok(entry) => account_row(provider, account, Some(&entry), None, pool_rows),
        Err(message) => account_row(provider, account, cached.as_ref(), Some(message), pool_rows),
    }
}

pub fn reports_quota(
    provider: &Provider,
    account: &Account,
    probe: &mr_core::quota::probe::QuotaProbeConfig,
) -> bool {
    if !provider.effective_windows(account).is_empty() {
        return true;
    }
    let quota_account = mr_core::quota::registry::QuotaAccount::from_account(account);
    let Some(fetcher) = default_registry().lookup(
        provider.dialect,
        provider.id.as_str(),
        Some(provider.base_url.as_str()),
        &quota_account,
    ) else {
        return false;
    };
    if fetcher.id() == mr_core::quota::modal::Modal::ID {
        return account
            .extra
            .get(mr_core::quota::modal::Modal::CONFIG_KEY)
            .is_some_and(|value| !value.is_null());
    }
    if fetcher.id() != mr_core::quota::openai_compat::OpenAiCompat::ID {
        return true;
    }
    account
        .extra
        .get(mr_core::quota::registry::QUOTA_ENDPOINT_KEY)
        .is_some_and(|value| !value.is_null())
        || mr_core::quota::probe::walk_configured(Some(probe), &account.extra)
}

async fn fetch_and_store(
    state: &AppState,
    provider: &Provider,
    account: &Account,
) -> Result<ProviderQuotaState, String> {
    let (credential, minted_context, dpop_key) = crate::oauth_token::credential_and_dpop(
        state,
        provider,
        account,
        crate::oauth_token::TokenUse::Quota,
    )
    .await?;
    let http = shared_http().map_err(|e| e.to_string())?;
    let mut quota_account = mr_core::quota::registry::QuotaAccount::from_account(account);
    for (key, value) in minted_context {
        quota_account.extra.entry(key).or_insert(value);
    }
    let mut context = QuotaFetchContext::new(provider.id.as_str(), provider.dialect, http)
        .with_account(quota_account)
        .with_base_url(provider.base_url.clone())
        .with_quota_probe(state.current_config().await.quota_probe.clone());
    if let Some(secret) = credential {
        context = context.with_credential(secret);
    }
    if let Some(key) = dpop_key {
        context = context.with_dpop_key(key);
    }
    let quota = default_registry()
        .fetch(&context)
        .await
        .map_err(|e| e.to_string())?;
    let windows = quota_windows(provider, account, &quota);
    let source = quota
        .source
        .clone()
        .unwrap_or_else(|| "provider".to_owned());
    let payload = quota_payload_json(windows, &quota);
    let payload = serde_json::to_string(&payload)
        .map_err(|e| format!("could not encode quota snapshot: {e}"))?;
    let row = ProviderQuotaState::new(provider.id.as_str(), account.id.clone(), source, payload);
    state
        .store
        .put_provider_quota_state(&row)
        .map_err(|e| format!("could not cache quota: {e}"))?;
    Ok(row)
}

fn quota_payload_json(
    windows: Vec<mr_core::quota::types::QuotaWindow>,
    quota: &UsageQuota,
) -> Value {
    let mut payload = json!({"windows": windows, "details": quota.details});
    if !quota.available_models.is_empty() {
        payload["available_models"] = json!(quota.available_models);
    }
    if quota.unit.as_deref() == Some("USD") && quota.fraction_reported && !quota.unlimited {
        payload["credit"] = json!({
            "remaining": quota.remaining,
            "total": quota.total,
            "used": quota.used,
            "unit": "USD",
            "unlimited": false,
            "fraction_reported": true,
        });
    }
    payload
}

fn quota_windows(
    provider: &Provider,
    account: &Account,
    quota: &UsageQuota,
) -> Vec<mr_core::quota::types::QuotaWindow> {
    let declared: &[mr_core::QuotaWindow] = if !account.quota.is_empty() {
        &account.quota
    } else {
        &provider.quota
    };
    if !declared.is_empty() {
        let generic: Vec<mr_core::quota::types::QuotaWindow> = declared
            .iter()
            .filter(|window| window.pool.is_none())
            .map(|window| {
                let mut normalized = mr_core::quota::types::QuotaWindow::from_quota(
                    mr_core::quota::types::WindowFamily::from_seconds(window.seconds.max(0) as u64),
                    quota,
                );
                normalized.display_name = window.name.clone();
                normalized
            })
            .collect();
        if !generic.is_empty() {
            return generic;
        }
        return vec![mr_core::quota::types::QuotaWindow::from_quota(
            observed_family(quota),
            quota,
        )];
    }
    if !quota.windows.is_empty() {
        return quota.windows.clone();
    }
    vec![mr_core::quota::types::QuotaWindow::from_quota(
        observed_family(quota),
        quota,
    )]
}

fn observed_family(quota: &UsageQuota) -> mr_core::quota::types::WindowFamily {
    use mr_core::quota::types::WindowFamily;
    let Some(reset_at) = quota.reset_at else {
        return WindowFamily::Session5h;
    };
    let remaining_secs = reset_at.saturating_sub(mr_core::now_millis()) / 1000;
    if remaining_secs <= 0 {
        return WindowFamily::Session5h;
    }
    WindowFamily::from_seconds(remaining_secs as u64)
}

fn window_limit_and_unit(
    usd_cents: u64,
    requests: u64,
    tokens: u64,
    input_tokens: u64,
    output_tokens: u64,
) -> (Value, Option<&'static str>) {
    if usd_cents > 0 {
        (json!(usd_cents), Some("USD"))
    } else if requests > 0 {
        (json!(requests), None)
    } else if tokens > 0 {
        (json!(tokens), None)
    } else if input_tokens > 0 {
        (json!(input_tokens), None)
    } else if output_tokens > 0 {
        (json!(output_tokens), None)
    } else {
        (Value::Null, None)
    }
}

fn declared_window_json(window: &mr_core::QuotaWindow) -> Value {
    let family = mr_core::quota::types::WindowFamily::from_seconds(window.seconds.max(0) as u64);
    let (total, unit) = window_limit_and_unit(
        window.limit_usd_cents,
        window.limit_requests,
        window.limit_tokens,
        window.limit_input_tokens,
        window.limit_output_tokens,
    );
    let unlimited = !window.constrains() && !window.reset_only;
    let display_name = window.name.clone().unwrap_or_else(|| "declared".to_owned());
    let mut row = json!({
        "family": family,
        "display_name": display_name,
        "total": total,
        "fraction_reported": false,
        "unlimited": unlimited,
        "details": [],
    });
    if let Some(unit) = unit {
        row["unit"] = json!(unit);
    }
    row
}

fn pool_rows_for(
    state: &AppState,
    account: &Account,
    declared: &[mr_core::QuotaWindow],
) -> Vec<Value> {
    if declared.iter().all(|window| window.pool.is_none()) {
        return Vec::new();
    }
    let now = mr_core::now_millis().max(0) as u64;
    let events = state
        .store
        .account_spend_since(account.id.as_str(), 0)
        .unwrap_or_default();
    let mut rows = Vec::new();
    for pool in mr_core::account_quota::SpendPool::ALL {
        for window in mr_core::account_quota::measure_pools(pool, declared, &events, now) {
            rows.push(pool_window_json(pool, &window));
        }
    }
    rows
}

fn pool_window_json(
    pool: mr_core::account_quota::SpendPool,
    spend: &mr_core::account_quota::WindowSpend,
) -> Value {
    let family = mr_core::quota::types::WindowFamily::from_seconds(spend.seconds.max(0) as u64);
    let (total, unit) = window_limit_and_unit(
        spend.limit_usd_cents,
        spend.limit_requests,
        spend.limit_tokens,
        spend.limit_input_tokens,
        spend.limit_output_tokens,
    );
    let used = if spend.limit_usd_cents > 0 {
        spend.cost_cents
    } else if spend.limit_requests > 0 {
        spend.requests
    } else if spend.limit_tokens > 0 {
        spend.tokens
    } else if spend.limit_input_tokens > 0 {
        spend.input_tokens
    } else {
        spend.output_tokens
    };
    let total_value = total.as_u64().unwrap_or(0);
    let remaining = total_value.saturating_sub(used);
    let percentage = if total_value > 0 {
        (remaining as f64 / total_value as f64) * 100.0
    } else {
        0.0
    };
    let mut row = json!({
        "family": family,
        "duration_seconds": spend.seconds,
        "window_label": spend.name,
        "display_name": format!("spend pool {}", pool.as_str()),
        "total": total,
        "used": used,
        "remaining": remaining,
        "remaining_percentage": percentage,
        "fraction_reported": true,
        "unlimited": false,
        "pooled": pool.as_str(),
        "details": [],
    });
    if let Some(unit) = unit {
        row["unit"] = json!(unit);
    }
    row
}

fn account_row(
    provider: &Provider,
    account: &Account,
    cached: Option<&ProviderQuotaState>,
    error: Option<String>,
    pool_rows: Vec<Value>,
) -> Value {
    let parsed: Value = cached
        .and_then(|entry| serde_json::from_str(&entry.payload).ok())
        .unwrap_or_else(|| json!({}));
    let mut windows = parsed
        .get("windows")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if windows.is_empty() && error.is_none() && cached.is_none() {
        let declared = provider.effective_windows(account);
        if !declared.is_empty() {
            windows = declared.iter().map(declared_window_json).collect();
        }
    }
    windows.extend(pool_rows);
    let details = parsed.get("details").cloned().unwrap_or_else(|| json!([]));
    let windows = windows
        .into_iter()
        .map(|mut window| {
            if let Some(object) = window.as_object_mut() {
                object.insert("details".into(), details.clone());
            }
            window
        })
        .collect::<Vec<_>>();
    json!({
        "provider": provider.id.as_str(),
        "account": account.id.as_str(),
        "label": account.label.as_deref().or(account.identity.as_deref()),
        "plan": parsed.get("plan").and_then(Value::as_str),
        "model_plan": account.model_plan.as_deref(),
        "billing_plan": account.billing_plan,
        "fetched_at": cached.map(|entry| entry.fetched_at),
        "source": cached.map(|entry| entry.source.as_str()),
        "windows": windows,
        "error": error,
    })
}
