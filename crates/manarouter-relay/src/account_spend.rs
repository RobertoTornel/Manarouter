use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mr_core::account_quota::{
    exhaustion, pool_exhaustion_for_model, pools_exhaustion, Exhaustion as QuotaExhaustion,
    SpendEvent, SpendPool,
};
use mr_core::ids::{AccountId, Millis};
use mr_core::snapshot::AccountPlan;
use mr_core::store::{AccountSpendRecord, Store};

use crate::select::{CooldownReason, Health};
use crate::usage_tap::{GenerationUsage, ObservedBody, UsageSink};

pub fn record_dial(
    store: &Store,
    provider_id: &str,
    account_id: &AccountId,
    model: Option<&str>,
    now_ms: u64,
) -> Option<AccountSpendRecord> {
    let mut record = AccountSpendRecord::new(
        provider_id,
        account_id.clone(),
        Millis::from_millis(now_ms as i64),
    );
    record.model = model.map(str::to_owned);
    match store.record_account_spend(&record) {
        Ok(()) => Some(record),
        Err(error) => {
            tracing::warn!(
                provider = provider_id,
                account = %account_id,
                error = %error,
                "could not record the account spend row; the request goes out uncounted"
            );
            None
        }
    }
}

fn since_for(windows: &[mr_core::model::QuotaWindow], now_ms: u64) -> Option<u64> {
    let longest = windows
        .iter()
        .filter(|window| window.seconds > 0 && window.constrains())
        .map(|window| window.seconds)
        .max()?;
    Some(now_ms.saturating_sub((longest as u64).saturating_mul(1000)))
}

fn recent_spend(store: &Store, account: &AccountPlan, now_ms: u64) -> Option<Vec<SpendEvent>> {
    let since = since_for(&account.quota, now_ms)?;
    store
        .account_spend_since(account.id.as_str(), since)
        .map_err(|error| {
            tracing::warn!(
                account = %account.id,
                error = %error,
                "could not read the account spend ledger; the account is treated as usable"
            );
        })
        .ok()
}

pub fn exhaustion_for(
    store: &Store,
    account: &AccountPlan,
    model: Option<&str>,
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    let events = recent_spend(store, account, now_ms)?;
    pool_exhaustion_from_events(model, &account.quota, &events, now_ms)
}

pub(crate) struct OrderingQuota {
    exhausted: bool,
    exhausted_pools: smallvec::SmallVec<[SpendPool; 2]>,
    report: Option<serde_json::Value>,
}

impl OrderingQuota {
    pub(crate) fn load(store: &Store, provider: &str, account: &AccountPlan, now_ms: u64) -> Self {
        let mut exhausted_pools = smallvec::SmallVec::new();
        let exhausted = if let Some(events) = recent_spend(store, account, now_ms) {
            let exhausted = exhaustion(&account.quota, &events, now_ms).is_some();
            if !exhausted {
                exhausted_pools.extend(SpendPool::ALL.into_iter().filter(|&pool| {
                    account.quota.iter().any(|window| window.pool == Some(pool))
                        && pools_exhaustion(pool, &account.quota, &events, now_ms).is_some()
                }));
            }
            exhausted
        } else {
            false
        };
        let report = (!exhausted)
            .then(|| recent_quota(store, provider, account, now_ms))
            .flatten();
        Self {
            exhausted,
            exhausted_pools,
            report,
        }
    }

    pub(crate) fn permits(&self, model: &str, now_ms: u64) -> bool {
        !self.exhausted
            && (self.exhausted_pools.is_empty()
                || SpendPool::for_model(Some(model))
                    .is_none_or(|pool| !self.exhausted_pools.contains(&pool)))
            && self
                .report
                .as_ref()
                .and_then(|report| reported_model_reset(report, model, now_ms))
                .is_none()
    }
}

pub fn filter_spent_candidates<'a>(
    candidates: Vec<&'a AccountPlan>,
    store: &Store,
    model: &str,
    now_ms: u64,
) -> Vec<&'a AccountPlan> {
    candidates
        .into_iter()
        .filter(
            |account| match exhaustion_for(store, account, Some(model), now_ms) {
                Some(hit) => {
                    tracing::info!(
                        account = %account.id,
                        window = hit.window_index,
                        reset_at_ms = hit.reset_at_ms,
                        "account skipped: a declared quota window is full"
                    );
                    false
                }
                None => true,
            },
        )
        .collect()
}

pub fn pool_exhaustion_from_events(
    model: Option<&str>,
    windows: &[mr_core::model::QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    pool_exhaustion_for_model(model, windows, events, now_ms)
        .or_else(|| exhaustion(windows, events, now_ms))
}

pub fn rental_month_spend_usd(store: &Store, provider_id: &str, model: &str) -> f64 {
    let since_ms = mr_core::rental_caps::month_start_ms(mr_core::now_millis().max(0) as u64);
    store
        .gpu_usage_totals_by_provider_model_since(since_ms)
        .map(|rows| {
            rows.into_iter()
                .find(|(p, m, _)| p == provider_id && m == model)
                .map(|(_, _, cost)| cost)
                .unwrap_or(0.0)
        })
        .unwrap_or(0.0)
}

pub const MAX_CATALOG_AGE_MS: u64 = 3_600_000;

fn recent_quota(
    store: &Store,
    provider: &str,
    account: &AccountPlan,
    now_ms: u64,
) -> Option<serde_json::Value> {
    let (fetched_at, payload) = store
        .provider_quota_payload(provider, account.id.as_str())
        .ok()??;
    let fetched_at = fetched_at.as_millis() as u64;
    if fetched_at > now_ms || now_ms - fetched_at > MAX_CATALOG_AGE_MS {
        return None;
    }
    serde_json::from_str(&payload).ok()
}

fn names_a_plan_allowance(window: &serde_json::Value, row: &serde_json::Value) -> bool {
    let has_details = row
        .get("details")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|details| !details.is_empty())
        || window
            .get("details")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|details| !details.is_empty());
    if has_details {
        return false;
    }
    window
        .get("display_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .is_some_and(|name| !name.is_empty())
}

pub fn model_spent_until(
    store: &Store,
    provider_id: &str,
    account: &AccountPlan,
    model: &str,
    now_ms: u64,
) -> Option<u64> {
    let value = recent_quota(store, provider_id, account, now_ms)?;
    reported_model_reset(&value, model, now_ms)
}

fn reported_model_reset(value: &serde_json::Value, model: &str, now_ms: u64) -> Option<u64> {
    let windows = value.get("windows")?.as_array()?;
    if windows.is_empty() {
        return None;
    }
    if windows.len() == 1 && names_a_plan_allowance(&windows[0], value) {
        return None;
    }
    let bare = model.rsplit('/').next().unwrap_or(model);
    let names_model = |detail: &serde_json::Value| -> bool {
        detail
            .get("name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| {
                let name = name
                    .split_once(" [source=")
                    .map(|(bare, _)| bare)
                    .unwrap_or(name);
                name.eq_ignore_ascii_case(bare)
            })
    };
    for window in windows {
        let fraction_reported = window
            .get("fraction_reported")
            .and_then(serde_json::Value::as_bool);
        if fraction_reported != Some(true) {
            continue;
        }
        let window_key = window.get("key").and_then(serde_json::Value::as_str);
        let window_names_model = window_key.is_some_and(|key| key.eq_ignore_ascii_case(bare));
        let details = window.get("details").and_then(serde_json::Value::as_array);
        let matched = details.and_then(|ds| ds.iter().find(|d| names_model(d)));
        let source = match matched {
            Some(detail) => detail,
            _ if window_names_model => window,
            None if details.is_none_or(|ds| ds.is_empty()) && windows.len() == 1 => window,
            _ => continue,
        };
        let detail_remaining = source.get("remaining").and_then(serde_json::Value::as_f64);
        let detail_used = source.get("used").and_then(serde_json::Value::as_f64);
        let detail_total = source.get("total").and_then(serde_json::Value::as_f64);
        let window_total = window.get("total").and_then(serde_json::Value::as_f64);
        let window_sum = match (
            window.get("used").and_then(serde_json::Value::as_f64),
            window.get("remaining").and_then(serde_json::Value::as_f64),
        ) {
            (Some(used), Some(remaining)) => Some(used + remaining),
            _ => None,
        };
        let remaining = match (
            detail_remaining,
            detail_used,
            detail_total.or(window_total).or(window_sum),
        ) {
            (Some(left), _, _) => Some(left),
            (None, Some(used), Some(total)) => Some(total - used),
            _ => None,
        };
        if !matches!(remaining, Some(left) if left <= 0.0) {
            continue;
        }
        let reset_at = window.get("reset_at").and_then(serde_json::Value::as_f64)? as u64;
        if reset_at > now_ms {
            return Some(reset_at);
        }
        return None;
    }
    None
}

pub struct AccountSpendTicket {
    store: Arc<Store>,
    health: Arc<Health>,
    provider_id: String,
    account_id: AccountId,
    record_id: String,
    windows: Vec<mr_core::model::QuotaWindow>,
    model: Option<String>,
    usage: Arc<Mutex<Option<GenerationUsage>>>,
    occurred_at_ms: u64,
    settled: AtomicBool,
}

impl AccountSpendTicket {
    pub fn open(
        store: Arc<Store>,
        health: Arc<Health>,
        provider_id: &str,
        account: &AccountPlan,
        model: Option<&str>,
        now_ms: u64,
    ) -> Option<Arc<Self>> {
        if account.quota.is_empty() {
            return None;
        }
        let record = record_dial(&store, provider_id, &account.id, model, now_ms)?;
        Some(Arc::new(Self {
            store,
            health,
            provider_id: provider_id.to_owned(),
            account_id: account.id.clone(),
            record_id: record.id,
            windows: account.quota.clone(),
            model: model.map(str::to_owned),
            usage: Arc::new(Mutex::new(None)),
            occurred_at_ms: now_ms,
            settled: AtomicBool::new(false),
        }))
    }

    pub fn usage_slot(&self) -> Arc<Mutex<Option<GenerationUsage>>> {
        Arc::clone(&self.usage)
    }

    pub fn settle(&self) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        let observed = self
            .usage
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .filter(|usage| !usage.is_empty());
        if let Some(usage) = observed {
            let cost_cents = usage.cost_cents;
            let usage = usage.usage;
            if let Err(error) = self.store.settle_account_spend(
                &self.record_id,
                usage.input_tokens,
                usage.output_tokens,
                cost_cents,
            ) {
                tracing::warn!(
                    provider = self.provider_id,
                    account = %self.account_id,
                    error = %error,
                    "could not settle the account spend row"
                );
            }
        }
        if self.windows.is_empty() {
            return;
        }
        let Some(since) = since_for(&self.windows, self.occurred_at_ms) else {
            return;
        };
        let events = match self
            .store
            .account_spend_since(self.account_id.as_str(), since)
        {
            Ok(events) => events,
            Err(error) => {
                tracing::warn!(
                    account = %self.account_id,
                    error = %error,
                    "could not re-measure the account after settling"
                );
                return;
            }
        };
        let generic = exhaustion(&self.windows, &events, self.occurred_at_ms);
        let pool = if generic.is_none() {
            pool_exhaustion_for_model(
                self.model.as_deref(),
                &self.windows,
                &events,
                self.occurred_at_ms,
            )
        } else {
            None
        };
        let (hit, key) = match (generic, pool, self.model.as_deref()) {
            (Some(hit), _, _) => (hit, self.account_id.as_str().to_owned()),
            (None, Some(hit), Some(model)) => (
                hit,
                crate::select::cooldown_key(
                    mr_core::model::CooldownScope::Model,
                    &self.provider_id,
                    self.account_id.as_str(),
                    model,
                    CooldownReason::QuotaExhausted,
                ),
            ),
            (None, Some(hit), None) => (hit, self.account_id.as_str().to_owned()),
            (None, None, _) => return,
        };
        tracing::info!(
            account = %self.account_id,
            model = self.model.as_deref().unwrap_or(""),
            window = hit.window_index,
            reset_at_ms = hit.reset_at_ms,
            "account parked: a declared quota window is full"
        );
        self.health
            .cool_down(&key, hit.reset_at_ms, CooldownReason::QuotaExhausted);
    }
}

impl Drop for AccountSpendTicket {
    fn drop(&mut self) {
        self.settle();
    }
}

pub type SpendBody<B> = ObservedBody<B, Arc<AccountSpendTicket>>;

impl UsageSink for Arc<AccountSpendTicket> {
    fn publish(&self, _bytes: u64, usage: GenerationUsage) {
        if !usage.is_empty() {
            if let Ok(mut slot) = self.usage.lock() {
                *slot = Some(usage);
            }
        }
    }
}

#[cfg(test)]
mod pool_report_tests {
    use super::reported_model_reset;
    use serde_json::json;

    fn freecode_row() -> serde_json::Value {
        json!({
            "windows": [
                {
                    "family": "1w",
                    "key": "daily",
                    "display_name": "Daily allowance",
                    "used": 3.16,
                    "total": 100.0,
                    "remaining": 96.84,
                    "remaining_percentage": 96.84,
                    "reset_at": 1_798_990_000_000u64,
                    "unlimited": false,
                    "fraction_reported": true
                },
                {
                    "family": "1w",
                    "key": "gemini-neon",
                    "display_name": "Gemini Helium",
                    "used": 100.0,
                    "total": 100.0,
                    "remaining": 0.0,
                    "remaining_percentage": 0.0,
                    "reset_at": 1_798_383_451_706u64,
                    "unlimited": false,
                    "fraction_reported": true
                }
            ],
            "details": [
                {"name": "daily", "used": 3.16},
                {"name": "gemini-neon", "used": 100.0}
            ]
        })
    }

    #[test]
    fn a_spent_promotion_window_parks_only_its_model() {
        let now = 1_798_000_000_000u64;
        let row = freecode_row();
        assert_eq!(
            reported_model_reset(&row, "gemini-neon", now),
            Some(1_798_383_451_706)
        );
        assert_eq!(reported_model_reset(&row, "claude-sonnet", now), None);
        assert_eq!(
            reported_model_reset(&row, "gemini-neon", 1_798_383_451_707),
            None
        );
    }

    #[test]
    fn a_single_generic_spent_window_still_parks_every_model() {
        let now = 1_798_000_000_000u64;
        let row = json!({
            "windows": [
                {
                    "used": 100.0,
                    "total": 100.0,
                    "remaining": 0.0,
                    "reset_at": 1_798_100_000_000u64,
                    "fraction_reported": true
                }
            ]
        });
        assert_eq!(
            reported_model_reset(&row, "gemini-neon", now),
            Some(1_798_100_000_000)
        );
    }

    #[test]
    fn a_named_daily_detail_does_not_stand_in_for_the_promotion_pool() {
        let now = 1_798_000_000_000u64;
        let row = json!({
            "windows": [
                {
                    "key": "daily",
                    "used": 100.0,
                    "total": 100.0,
                    "remaining": 0.0,
                    "reset_at": 1_798_100_000_000u64,
                    "fraction_reported": true,
                    "details": [{"name": "daily", "used": 100.0}]
                }
            ]
        });
        assert_eq!(reported_model_reset(&row, "gemini-neon", now), None);
        assert_eq!(
            reported_model_reset(&row, "daily", now),
            Some(1_798_100_000_000)
        );
    }
}
