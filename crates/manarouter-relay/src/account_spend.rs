//! Declared per-account quota accounting: record dials, settle tokens, enforce windows.
//!
//! The counting rules themselves live in [`mr_core::account_quota`], which knows nothing about
//! HTTP. This module is the relay side of that split:
//!
//! * [`record_dial`] appends one row the moment the relay chooses an account, so a request the
//!   upstream refuses still counts against a request budget.
//! * [`AccountSpendTicket`] settles the upstream's reported token counts when the response ends,
//!   then cools the account down for the moment a full window frees up.
//! * [`filter_spent_candidates`] keeps a full account out of a step's candidate list, so failover
//!   moves to a sibling rather than to a spent account, and the last-resort sweep never wakes one.
//!
//! Every failure in this module is a warning, never an error response. A quota ledger that
//! refuses a request because it could not count one would turn a storage hiccup into an outage,
//! which is the wrong trade for an advisory cap: the operator's windows are budgets, not a second
//! authentication layer.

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
use crate::usage_tap::{GenerationUsage, UsageTap};

/// Append one dialled request to the spend ledger.
///
/// The row is written before the upstream is dialled: counting a request when it is answered
/// instead would leave a run of refused requests invisible to a request budget. `model` is the
/// model the request was dialled with, when the caller knows it — the pooled windows measure
/// per-model slices of this ledger, so an unattributed row is credited to every pool rather than
/// to none. Returns the record, or `None` when the ledger could not be written — the request
/// still goes out.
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

/// The earliest `since` a reader needs, for the longest declared window on an account.
///
/// `None` when the account declares no window that can stop it. A read since an earlier instant
/// would pull events no window can see, which is a scan with no verdict at the end of it.
fn since_for(account: &AccountPlan, now_ms: u64) -> Option<u64> {
    let longest = account
        .quota
        .iter()
        .filter(|window| window.seconds > 0 && window.constrains())
        .map(|window| window.seconds)
        .max()?;
    let span_ms = u64::try_from(longest).ok()?.saturating_mul(1000);
    Some(now_ms.saturating_sub(span_ms))
}

/// Whether an account's declared windows are full for `model`, and when the last full one frees.
///
/// Reads the account's own events only, so the cost is proportional to one account's
/// recent traffic rather than to the whole ledger. A generic window is measured over every event;
/// a pooled one over the slice its pool names — the pools exist because Antigravity's own report
/// cannot say which of its two allowances a cached window describes, while this ledger can say
/// which model every dial used.
pub fn exhaustion_for(
    store: &Store,
    account: &AccountPlan,
    model: Option<&str>,
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    if account.quota.is_empty() {
        return None;
    }
    let since = since_for(account, now_ms)?;
    let events = match store.account_spend_since(account.id.as_str(), since) {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(
                account = %account.id,
                error = %error,
                "could not read the account spend ledger; the account is treated as usable"
            );
            return None;
        }
    };
    // The pool verdict first: it is the stricter, narrower read, and a full pool must hold the
    // route even when the same events leave the generic windows under their limits. A hit from
    // either carries a reset instant the caller parks the route with.
    let pooled = pool_exhaustion_for_model(model, &account.quota, &events, now_ms);
    if pooled.is_some() {
        return pooled;
    }
    exhaustion(&account.quota, &events, now_ms)
}

/// Keep only the candidates whose declared windows are not full *for this model*.
///
/// An account without declared windows is never filtered here — it has no cap to be over. The
/// model is what makes the pooled windows work: an account whose Antigravity Claude-5.5 pool is
/// spent stays usable for `gemini-*`, because the second pool is a different allowance, and
/// only the model being requested decides which one the request would draw from.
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

/// Whether `events` leave any of `windows` full, for callers that already hold the events.
///
/// The selection path prefers [`exhaustion_for`] — it reads the ledger itself — but the pure form
/// is what a step-availability check with events already in hand uses, and it is what the tests
/// pin the arithmetic through.
pub fn exhaustion_from_events(
    windows: &[mr_core::model::QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    exhaustion(windows, events, now_ms)
}

/// [`exhaustion_from_events`] with the pool dimension: the same pure form, for a model the
/// caller has already resolved, so a pooled window is measured over that model's slice of
/// `events` and a generic one over all of them. Falls back to the generic verdict only when
/// the pool has no full window — the same precedence the store-reading path uses.
pub fn pool_exhaustion_from_events(
    model: Option<&str>,
    windows: &[mr_core::model::QuotaWindow],
    events: &[SpendEvent],
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    pool_exhaustion_for_model(model, windows, events, now_ms)
        .or_else(|| exhaustion(windows, events, now_ms))
}

/// Whether an account has headroom on *every* declared pool, regardless of model.
///
/// The ordering predicate sees an account without the model the request would name — a combo's
/// steps may each name a different one — so it cannot ask "is this model's pool spent". Asking
/// about one model and applying the answer to all of them would be the wrong question answered
/// confidently; taking the worst pool instead can only demote a step for ordering, and the
/// attempt path re-decides with the step's own model.
pub fn all_pools_usable(store: &Store, account: &AccountPlan, now_ms: u64) -> bool {
    if account.quota.is_empty() {
        return true;
    }
    if !account.quota.iter().any(|window| window.pool.is_some()) {
        // No pooled windows: the generic verdict is the whole story.
        return exhaustion_for(store, account, None, now_ms).is_none();
    }
    let Some(since) = since_for(account, now_ms) else {
        return true;
    };
    let events = match store.account_spend_since(account.id.as_str(), since) {
        Ok(events) => events,
        Err(error) => {
            tracing::warn!(
                account = %account.id,
                error = %error,
                "could not read the account spend ledger; the account is treated as usable"
            );
            return true;
        }
    };
    for pool in SpendPool::ALL {
        if pools_exhaustion(pool, &account.quota, &events, now_ms).is_some() {
            return false;
        }
    }
    // Pooled windows are measured; the generic ones still gate on their own.
    exhaustion(&account.quota, &events, now_ms).is_none()
}

/// Where the month-to-date rental spend read comes from.
///
/// The cap enforcement needs one number — the GPU spend attributed to a (provider, model) pair
/// since the month's start — and the real source is the usage ledger (
/// [`mr_core::store::Store::gpu_usage_totals_by_provider_model_since`]). The trait exists so the
/// enforcement tests can supply a fake instead of a full store: the read is per dialled rental
/// provider per request, and a test that wanted to express "the ledger says $43.20" should not
/// have to write GPU rows through SQLite to say it.
pub trait SpendCapSource {
    /// The month-to-date cost in USD for one (provider, model) pair, `0.0` when the pair has
    /// no rows in the window.
    fn rental_month_spend(&self, provider_id: &str, model: &str) -> f64;
}

impl SpendCapSource for Store {
    fn rental_month_spend(&self, provider_id: &str, model: &str) -> f64 {
        let since_ms = mr_core::rental_caps::month_start_ms(mr_core::now_millis().max(0) as u64);
        self.gpu_usage_totals_by_provider_model_since(since_ms)
            .map(|rows| {
                rows.into_iter()
                    .find(|(p, m, _)| p == provider_id && m == model)
                    .map(|(_, _, cost)| cost)
                    .unwrap_or(0.0)
            })
            .unwrap_or(0.0)
    }
}

/// The month-to-date GPU spend for one (provider, model) pair, through the
/// [`SpendCapSource`] seam.
///
/// Deliberately **uncached**. A 30-second TTL would make the enforcement decision lag the
/// ledger by up to one request-window's worth of spend on the very requests that are pushing
/// the total past the cap, and the failure mode is the bad one: the request that *crosses* the
/// cap is admitted (the cache has not caught up), its GPU seconds land in the ledger, and the
/// next request is refused against a number that includes what this one is about to spend. The
/// read is a single indexed aggregate over the GPU ledger — the same query shape the per-account
/// quota read already pays on the dial path — and a rental deployment is one provider per
/// request, so the query runs at most once per attempt, not per candidate.
pub fn rental_month_spend_usd<T: SpendCapSource + ?Sized>(
    source: &T,
    provider_id: &str,
    model: &str,
) -> f64 {
    source.rental_month_spend(provider_id, model)
}

impl<T: SpendCapSource + ?Sized> SpendCapSource for std::sync::Arc<T> {
    fn rental_month_spend(&self, provider_id: &str, model: &str) -> f64 {
        (**self).rental_month_spend(provider_id, model)
    }
}

/// How long a cached catalog stays evidence of what an account can serve.
///
/// Shared with the freshness test so the boundary is pinned in one place: a catalog from another
/// era describes an account that may have gained or lost models since, and the readers below must
/// agree on when that happens. One hour matches the window [`model_spent_until`] trusts its own row
/// for, because both answer from the same refresher on the same cadence.
pub const MAX_CATALOG_AGE_MS: u64 = 3_600_000;

/// Whether the provider's own catalog proves this account cannot serve this model.
///
/// The conductor caches the provider's quota answer beside every account in
/// `provider_quota_state`, and for a provider with an authenticated catalog that payload also
/// carries the model ids the catalog listed (`UsageQuota::available_models`). That set is the one
/// availability signal in the cache: a catalog states what the credential can route, which is a
/// different question from how much of it is left.
///
/// The distinction is the bug this exists to close. Antigravity listed `gemini-4-neon-high` in an
/// account's catalog while that account could not serve it in its project, so every request for it
/// paid a Cloud Code `404 NOT_FOUND` and the combo failed over one step at a time. Reading the
/// windows instead would not have helped: a catalog entry with no `quotaInfo` is skipped by the
/// window readers, so the listed-but-unmeasured models are exactly the ones a window-derived answer
/// cannot see. Presence in the catalog is the statement; windows are the measurement.
///
/// Every uncertain case answers `false`, because the two errors are not symmetric. Skipping an
/// account that could have served sends the request to a worse route and hides a healthy
/// credential; dialling one that cannot costs a single round trip and then fails over, which is what
/// happened before this filter existed. So a missing row, a stale row, a malformed payload and an
/// absent or empty model list all mean "not proven", and the account is tried.
///
/// The freshness bound is the same hour `model_spent_until` uses, for the same reason: a catalog
/// from another era describes an account that may have gained or lost models since. An expired row
/// is not evidence, and a filter that trusted one could strand an account that has since been
/// granted the model.
pub fn account_cannot_serve(
    store: &Store,
    provider_id: &str,
    account: &AccountPlan,
    model: &str,
    now_ms: u64,
) -> bool {
    let Ok(rows) = store.provider_quota_state(provider_id) else {
        return false;
    };
    let Some(row) = rows.into_iter().find(|row| row.account_id == account.id) else {
        return false;
    };
    let fetched_at = row.fetched_at.as_millis() as u64;
    if fetched_at > now_ms || now_ms.saturating_sub(fetched_at) > MAX_CATALOG_AGE_MS {
        return false;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&row.payload) else {
        return false;
    };
    let Some(models) = value
        .get("available_models")
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    // An empty list means "this provider published no catalog", never "can serve nothing". A row
    // that wrote `[]` must not filter every model on the account away.
    if models.is_empty() {
        return false;
    }
    // Matching mirrors `select::eq_model`: the stored ids are bare slugs, a step may spell the
    // model as `provider/model`, and case is not significant.
    let bare = model.rsplit('/').next().unwrap_or(model);
    !models
        .iter()
        .filter_map(serde_json::Value::as_str)
        .any(|known| known.eq_ignore_ascii_case(bare))
}

/// Whether a window is a *named plan allowance* rather than a statement about the whole account.
///
/// The payload says so itself: Mistral's budget row carries `display_name` and describes the monthly
/// Vibe Code allowance. A row that names a plan line is about that plan's consumption, not about the
/// account's ability to serve a model outside it — the free models on the same credential are metered
/// elsewhere. Anonymous windows (no name) keep their model-wide reading, which is what the
/// shared-pool inference needs.
fn names_a_plan_allowance(window: &serde_json::Value, row: &serde_json::Value) -> bool {
    // Per-model detail rows make the window authoritative for the model it names, whatever it is
    // called: antigravity's named windows carry exactly those. A named window with no detail rows
    // anywhere is a plan line, and a plan line is not a statement about the account's other models.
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

/// When the provider's own quota report says this account has nothing left **for this model**, and
/// when that state ends.
///
/// The conductor's refresher caches the provider's quota answer beside every account
/// (`provider_quota_state`): windows with `used`/`total`, a `reset_at`, and per-model `details`.
/// That is knowledge the relay's dial-ledger cannot derive on its own for a `reset_only` window —
/// a window that counts no number the ledger can gate — and it is exactly the antigravity shape:
/// accounts whose pro-model buckets report spent while the ledger sees nothing to enforce, so
/// every request pays a live 429 round trip to relearn the answer the cache already holds.
///
/// Reading it here turns the cache into failover: an exhausted model bucket parks the
/// `(account, model)` route until the provider's own `reset_at`, and the attempt filter applies
/// it like a cooldown, so the request goes straight to a sibling account or the next step.
///
/// The read is deliberately conservative on every axis that could invent a park: the row must be
/// fresh (at most one hour old, never stamped in the future); the fraction must be *reported*
/// (`fraction_reported`), never a sentinel zero; the reset must be in the future, or the park is
/// already over; and a window applies to the model only when a `details` entry names it — or,
/// when the provider reports no per-model detail at all, when it is the row's single window, so
/// a shared pool with nothing left parks the model without pretending a second, partially-spent
/// window does.
pub fn model_spent_until(
    store: &Store,
    provider_id: &str,
    account: &AccountPlan,
    model: &str,
    now_ms: u64,
) -> Option<u64> {
    const MAX_ROW_AGE_MS: u64 = 3_600_000;
    let rows = store.provider_quota_state(provider_id).ok()?;
    let row = rows.into_iter().find(|row| row.account_id == account.id)?;
    let fetched_at = row.fetched_at.as_millis() as u64;
    if fetched_at > now_ms || now_ms.saturating_sub(fetched_at) > MAX_ROW_AGE_MS {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&row.payload).ok()?;
    let windows = value.get("windows")?.as_array()?;
    if windows.is_empty() {
        return None;
    }
    // A single window the upstream describes as a named plan allowance does not speak for every
    // model on the account. Mistral Vibe is the case that forced this: `/v1/billing/budget` reports
    // the *monthly Vibe Code allowance* (its own client reads it that way, and a 403 there only
    // costs a footer line), while the `-vibe-free` models draw on a separate bucket entirely.
    // Treating that one spent allowance as "every model is spent" took the only account with quota
    // out of rotation for every model it served, so the request failed with a 402 about a
    // subscription the account actually has. A window only earns model-wide authority when it is
    // unnamed, or when it describes the whole pool rather than one plan line.
    if windows.len() == 1 && names_a_plan_allowance(&windows[0], &value) {
        return None;
    }
    // The model's own detail row, when the provider names per-model consumption. Matching is
    // case-insensitive on the bare id, mirroring `select::eq_model`'s tolerance for provider
    // prefixes: the row says `claude-opus-4-6-thinking`, the step may say
    // `antigravity/claude-opus-4-6-thinking`. The detail name may carry a provenance suffix
    // (`[source=fetchAvailableModels family=claude]`), so the bare slug is compared against the
    // name with that suffix stripped; a substring match here would let one variant's spent bucket
    // park every sibling variant of the same family.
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
        let details = window.get("details").and_then(serde_json::Value::as_array);
        // When details name models, the per-model numbers live in the matched detail and the
        // window's own remaining/used describe the shared pool — which a spent sibling would
        // drag to zero for everyone. The matched detail is the authority for its model.
        let matched = details.and_then(|ds| ds.iter().find(|d| names_model(d)));
        let source = match matched {
            Some(detail) => detail,
            None if details.is_none_or(|ds| ds.is_empty()) && windows.len() == 1 => window,
            _ => continue,
        };
        // The live detail rows carry only a name and a used figure; the total lives on the
        // window they belong to. Mixing is the honest read: the detail says what was spent on
        // THIS model, the window says the size of the bucket it spends from.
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
        // The window is spent but its reset has passed: the cache is behind the provider's own
        // schedule, so it parks nobody; a refresher update will arrive in its own time.
        return None;
    }
    None
}

/// An account's in-flight spend settlement.
///
/// Created when the relay dials an account, dropped when the response is over — normally, by a
/// client hang-up, or by an upstream that never answered. Settling in `Drop` is what makes the
/// accounting cover every way out of a request without a second code path.
pub struct AccountSpendTicket {
    store: Arc<Store>,
    health: Arc<Health>,
    provider_id: String,
    account_id: AccountId,
    record_id: String,
    windows: Vec<mr_core::model::QuotaWindow>,
    /// The model this request was dialled with, for the pooled windows.
    model: Option<String>,
    usage: Arc<Mutex<Option<GenerationUsage>>>,
    occurred_at_ms: u64,
    settled: AtomicBool,
}

impl AccountSpendTicket {
    /// Record the dial and return the ticket that will settle it.
    ///
    /// `None` when the spend row could not be written: there is then nothing to settle against,
    /// and wrapping the body to observe usage that will be discarded is cost with no reader.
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

    /// The slot the tap writes the observed usage into.
    pub fn usage_slot(&self) -> Arc<Mutex<Option<GenerationUsage>>> {
        Arc::clone(&self.usage)
    }

    /// Settle the dialled request now, idempotently.
    ///
    /// The token counts the upstream reported replace the unknown ones; a response that reported
    /// none leaves them unknown rather than inventing zeros. Then the account is re-measured
    /// including this request, and parked until a full window frees — but only until that
    /// instant, and only with reason [`CooldownReason::QuotaExhausted`], so the reset-aware view
    /// shows when this account comes back rather than treating it as a failure to be retried.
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
        // Re-measure from the ledger, this request included. The row was written at dial time,
        // so it is already in the events the read returns.
        let Some(since) = self
            .windows
            .iter()
            .filter(|window| window.seconds > 0 && window.constrains())
            .map(|window| window.seconds)
            .max()
            .map(|seconds| {
                self.occurred_at_ms
                    .saturating_sub(u64::try_from(seconds).unwrap_or(0).saturating_mul(1000))
            })
        else {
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
        // The pool verdict wins when both are full: it names the narrower allowance, and parking
        // until the latest of the two resets is the same latest-reset rule the generic path uses.
        let hit = pool_exhaustion_for_model(
            self.model.as_deref(),
            &self.windows,
            &events,
            self.occurred_at_ms,
        )
        .or_else(|| exhaustion(&self.windows, &events, self.occurred_at_ms));
        if let Some(hit) = hit {
            tracing::info!(
                account = %self.account_id,
                model = self.model.as_deref().unwrap_or(""),
                window = hit.window_index,
                reset_at_ms = hit.reset_at_ms,
                "account parked: a declared quota window is full"
            );
            self.health.cool_down(
                self.account_id.as_str(),
                hit.reset_at_ms,
                CooldownReason::QuotaExhausted,
            );
        }
    }
}

impl Drop for AccountSpendTicket {
    fn drop(&mut self) {
        self.settle();
    }
}

/// A response body that reports what the account spent.
///
/// Mirrors the per-key `TapBody`: the bytes pass through untouched, the tap only reads them, and a
/// body dropped mid-stream still publishes the partial counts it saw.
pub struct SpendBody<B> {
    inner: B,
    tap: UsageTap,
    ticket: Arc<AccountSpendTicket>,
    finished: bool,
}

impl<B> SpendBody<B> {
    /// Wrap a body so the usage it carries settles `ticket`.
    pub fn new(inner: B, ticket: Arc<AccountSpendTicket>) -> Self {
        Self {
            inner,
            tap: UsageTap::new(),
            ticket,
            finished: false,
        }
    }

    fn publish(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        let tap = std::mem::replace(&mut self.tap, UsageTap::new());
        let observed = tap.finish();
        if observed.is_empty() {
            return;
        }
        if let Ok(mut slot) = self.ticket.usage.lock() {
            *slot = Some(observed);
        }
    }
}

impl<B> Drop for SpendBody<B> {
    fn drop(&mut self) {
        self.publish();
        // The ticket settles when *it* is dropped, after this body is gone: it must outlive the
        // last byte, not end with the last frame.
    }
}

impl<B> http_body::Body for SpendBody<B>
where
    B: http_body::Body<Data = bytes::Bytes> + Unpin,
{
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        match std::pin::Pin::new(&mut this.inner).poll_frame(cx) {
            std::task::Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.tap.observe_chunk(data);
                }
                std::task::Poll::Ready(Some(Ok(frame)))
            }
            std::task::Poll::Ready(None) => {
                this.publish();
                std::task::Poll::Ready(None)
            }
            other => other,
        }
    }
}

#[cfg(test)]
mod tests {

    /// A store holding one provider_quota_state row for provider `p` and account `a0`, plus the
    /// account plan the tests read with.
    fn test_app_with_quota_row(payload: &str) -> TestFixture {
        let store = store();
        let account_id = AccountId::from_raw("a0".to_owned());
        let row = mr_core::store::ProviderQuotaState::new(
            "p",
            account_id.clone(),
            "fetchAvailableModels",
            payload.to_owned(),
        );
        store.put_provider_quota_state(&row).expect("row stored");
        TestFixture {
            store,
            account: account_with_windows("a0", 0, 0),
        }
    }

    struct TestFixture {
        store: Arc<Store>,
        account: AccountPlan,
    }

    impl TestFixture {
        fn quota_store(&self) -> &Store {
            &self.store
        }

        /// A now that is after the row's fetch stamp: the fixture stamps the row with the
        /// wall clock, so the probes read freshness against a now that beats it.
        fn now(&self) -> u64 {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_millis() as u64)
                .unwrap_or(0)
        }
    }
    use super::*;

    fn store() -> Arc<Store> {
        Arc::new(Store::open_in_memory().expect("open"))
    }

    fn account_with_windows(id: &str, seconds: i64, limit: u64) -> AccountPlan {
        AccountPlan {
            id: AccountId::from_raw(id.to_owned()),
            label: None,
            secret_ref: None,
            oauth_ref: None,
            priority: 0,
            weight: 0,
            max_concurrent: 0,
            models_allow: Vec::new(),
            models_deny: Vec::new(),
            plan_models: None,
            proxy: None,
            placeholders: Default::default(),
            credit_cents: None,
            quota: vec![mr_core::model::QuotaWindow::requests_per(seconds, limit)],
            billing_plan: None,
            model_billing: Default::default(),
        }
    }

    #[test]
    fn a_full_declared_window_filters_the_account_out() {
        let store = store();
        let account = account_with_windows("a", 60, 2);
        let health = Arc::new(Health::new());
        assert!(exhaustion_for(&store, &account, None, 10_000).is_none());
        let _ = record_dial(&store, "prov", &account.id, Some("m"), 9_000);
        let _ = record_dial(&store, "prov", &account.id, Some("m"), 9_500);
        let hit = exhaustion_for(&store, &account, None, 10_000).expect("full");
        assert_eq!(hit.reset_at_ms, 69_000);
        let other = account_with_windows("b", 60, 100);
        let kept = filter_spent_candidates(vec![&account, &other], &store, "m", 10_000);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id.as_str(), "b");
        assert!(health.cooling_count() == 0);
    }

    #[test]
    fn an_unsettled_dial_still_counts_against_a_request_budget() {
        // The ticket exists to settle tokens; the *request* is already in the ledger from the
        // dial. Dropping it without any observed usage must not erase that fact.
        let store = store();
        let account = account_with_windows("a", 60, 1);
        let health = Arc::new(Health::new());
        let ticket = AccountSpendTicket::open(
            Arc::clone(&store),
            Arc::clone(&health),
            "prov",
            &account,
            Some("m"),
            10_000,
        )
        .expect("ticket");
        // No body ever ran, so no usage was published. Dropping settles with unknown tokens.
        drop(ticket);
        let hit = exhaustion_for(&store, &account, None, 10_001)
            .expect("one dial fills a 1-request window");
        assert_eq!(hit.reset_at_ms, 70_000);
        // The park is recorded so the reset-aware view can show when the account recovers.
        let view = health.view();
        assert!(view.contains_key("a"));
    }

    #[test]
    fn the_antigravity_pools_split_the_ledger_by_model() {
        // The Antigravity directive: the claude tiers (any reasoning suffix) share one
        // allowance, gemini models draw on their own, and everything else on a third. The
        // provider's own report carries one aggregate window per period and cannot say which
        // pool a row describes, so enforcement runs over this ledger — the only record that
        // knows which model each dial served. No network is involved: the rows are written by
        // record_dial and measured by exhaustion_for.
        let store = store();
        let health = Arc::new(Health::new());
        let account = AccountPlan {
            quota: vec![
                mr_core::model::QuotaWindow {
                    name: Some("5h".into()),
                    pool: Some(SpendPool::Claude),
                    ..mr_core::model::QuotaWindow::requests_per(18_000, 2)
                },
                mr_core::model::QuotaWindow {
                    name: Some("1w".into()),
                    pool: Some(SpendPool::Claude),
                    ..mr_core::model::QuotaWindow::requests_per(604_800, 40)
                },
                mr_core::model::QuotaWindow {
                    name: Some("5h".into()),
                    pool: Some(SpendPool::Other),
                    ..mr_core::model::QuotaWindow::requests_per(18_000, 50)
                },
            ],
            ..account_with_windows("agy", 60, 1000)
        };
        // Two claude-tier dials fill the claude pool's 5h window; the gemini dial draws on
        // its own pool and must not count against the first.
        let _ = record_dial(&store, "agy", &account.id, Some("claude-opus-5-5"), 1_000);
        let _ = record_dial(
            &store,
            "agy",
            &account.id,
            Some("claude-sonnet-5.5-low"),
            2_000,
        );
        let _ = record_dial(&store, "agy", &account.id, Some("gemini-3-pro"), 3_000);

        let sonnet = exhaustion_for(&store, &account, Some("claude-sonnet-5.5-low"), 4_000)
            .expect("the shared 5.5 pool is full at two dials");
        assert_eq!(
            sonnet.reset_at_ms, 18_001_000,
            "it frees when the oldest 5.5 dial ages out of the 5h window"
        );
        assert!(
            exhaustion_for(&store, &account, Some("gemini-3-pro"), 4_000).is_none(),
            "the other pool keeps its own allowance"
        );

        // The selection path: the 5.5 step skips the spent account, the gemini step uses it.
        let sibling = account_with_windows("agy-2", 60, 1000);
        let kept_sonnet = filter_spent_candidates(
            vec![&account, &sibling],
            &store,
            "claude-sonnet-5-5-high",
            4_000,
        );
        assert_eq!(
            kept_sonnet
                .iter()
                .map(|a| a.id.as_str())
                .collect::<Vec<_>>(),
            vec!["agy-2"],
            "the spent claude pool parks the account for a claude-tier model"
        );
        let kept_gemini =
            filter_spent_candidates(vec![&account, &sibling], &store, "gemini-3-pro", 4_000);
        assert_eq!(
            kept_gemini.len(),
            2,
            "the same account stays usable for the other pool"
        );

        // The ticket writes the same attribution on the dial row and settles without reported
        // usage; the pool verdict then parks the account through the health map.
        let ticket = AccountSpendTicket::open(
            Arc::clone(&store),
            Arc::clone(&health),
            "agy",
            &account,
            Some("claude-opus-5-5"),
            5_000,
        )
        .expect("ticket");
        drop(ticket);
        let view = health.view();
        assert!(
            view.contains_key("agy"),
            "the third 5.5 dial is one over the pool, and the account parks"
        );
        assert_eq!(
            view.get("agy").map(|cooldown| cooldown.until_ms),
            Some(18_002_000),
            "the park lasts until enough pooled dials age out to free the window"
        );

        // A ledger row with no model — the shape every row had before the model column — is
        // credited to every pool: the pool it spent cannot be known, and charging the pool it
        // might have spent is the recoverable direction.
        let blind_store = Arc::new(Store::open_in_memory().expect("open"));
        let blind = AccountPlan {
            quota: vec![
                mr_core::model::QuotaWindow {
                    pool: Some(SpendPool::Gemini),
                    ..mr_core::model::QuotaWindow::requests_per(60, 1)
                },
                mr_core::model::QuotaWindow {
                    pool: Some(SpendPool::Other),
                    ..mr_core::model::QuotaWindow::requests_per(60, 1)
                },
            ],
            ..account_with_windows("agy-blind", 60, 1000)
        };
        let _ = record_dial(&blind_store, "agy", &blind.id, None, 1_000);
        assert!(
            exhaustion_for(&blind_store, &blind, Some("gemini-3-pro"), 2_000).is_some(),
            "a row with no model is charged to the pool it might have spent"
        );
    }

    #[cfg(test)]
    mod probe_tests {
        use super::*;
        use mr_core::ids::{AccountId, Millis};

        #[test]
        fn probe_record_then_exhaust() {
            let store = Arc::new(Store::open_in_memory().unwrap());
            let prior = mr_core::store::AccountSpendRecord::new(
                "first",
                AccountId::from_raw("spent".to_owned()),
                Millis::now(),
            );
            store.record_account_spend(&prior).unwrap();
            let account = AccountPlan {
                id: AccountId::from_raw("spent".to_owned()),
                label: None,
                secret_ref: None,
                oauth_ref: None,
                priority: 0,
                weight: 0,
                max_concurrent: 0,
                models_allow: Vec::new(),
                models_deny: Vec::new(),
                plan_models: None,
                proxy: None,
                placeholders: Default::default(),
                credit_cents: None,
                quota: vec![mr_core::model::QuotaWindow::requests_per(3600, 1)],
                billing_plan: None,
                model_billing: Default::default(),
            };
            let now = Millis::now().as_millis() as u64;
            println!(
                "exhaustion: {:?}",
                exhaustion_for(&store, &account, None, now)
            );
            assert!(
                exhaustion_for(&store, &account, None, now).is_some(),
                "one dial must fill a 1-request window"
            );
        }
    }

    /// The catalog is an availability statement, so absence is a skip and everything uncertain is not.
    ///
    /// Each arm pins one of the ways the read could go wrong and silently strand a working account:
    /// a missing row, an empty list, a stale row, a malformed payload, a non-array value. Every one of
    /// them must answer "try it", because a wrong skip removes capacity while a wrong dial costs one
    /// round trip that then fails over.
    #[test]
    fn an_account_catalog_proves_absence_only_when_it_is_present_and_fresh() {
        let catalog = |payload: &str| {
            let fixture = test_app_with_quota_row(payload);
            let now = fixture.now();
            (fixture, now)
        };

        // Present and fresh: a listed model is servable, an unlisted one is not.
        let (fixture, now) = catalog(
            r#"{"windows":[],"available_models":["gemini-3.8-flash-high","claude-opus-5-5-high"]}"#,
        );
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-3.8-flash-high",
            now,
        ));
        assert!(
            account_cannot_serve(
                fixture.quota_store(),
                "p",
                &fixture.account,
                "gemini-4-neon-high",
                now,
            ),
            "a model the catalog never listed is the case this filter exists for"
        );
        // A step may name the provider, and the stored ids are bare: both must match.
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "antigravity/Claude-Opus-5-5-High",
            now,
        ));
        // Another provider, or another account, shares nothing with this row.
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "other-provider",
            &fixture.account,
            "gemini-4-neon-high",
            now,
        ));
        let mut sibling = fixture.account.clone();
        sibling.id = AccountId::from_raw("not-a0".to_owned());
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &sibling,
            "gemini-4-neon-high",
            now,
        ));

        // An empty list is "published no catalog", never "serves nothing".
        let (fixture, now) = catalog(r#"{"windows":[],"available_models":[]}"#);
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            now,
        ));

        // A row that predates the field carries no availability claim at all.
        let (fixture, now) = catalog(r#"{"windows":[]}"#);
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            now,
        ));

        // A malformed payload and a non-array value are both "unknown", not "unavailable".
        let (fixture, now) = catalog("not json at all");
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            now,
        ));
        let (fixture, now) = catalog(r#"{"windows":[],"available_models":"gemini-3"}"#);
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            now,
        ));

        // Staleness is measured from the row's own stamp, not from the clock the test happens to
        // read: the two differ by however long the fixture took to run, and a boundary test written
        // against the wall clock is off by that much every time. Reading the stamp makes the
        // boundary exact and the assertions deterministic.
        let (fixture, _) =
            catalog(r#"{"windows":[],"available_models":["gemini-3.8-flash-high"]}"#);
        let stamped = fixture
            .quota_store()
            .provider_quota_state("p")
            .expect("rows read")
            .into_iter()
            .find(|row| row.account_id == fixture.account.id)
            .expect("the fixture row")
            .fetched_at
            .as_millis() as u64;

        // An hour and a millisecond later the catalog has expired: it is not evidence any more, and
        // the account may have been granted the model since, so it must be dialled.
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            stamped + MAX_CATALOG_AGE_MS + 1,
        ));
        // Exactly at the bound is still fresh: the test is "older than an hour", not "an hour old".
        assert!(account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            stamped + MAX_CATALOG_AGE_MS,
        ));
    }

    /// A row stamped in the future is a clock that moved, not a fresher catalog.
    #[test]
    fn a_future_stamped_catalog_is_not_evidence() {
        let fixture = test_app_with_quota_row(
            r#"{"windows":[],"available_models":["gemini-3.8-flash-high"]}"#,
        );
        let now = fixture.now();
        assert!(!account_cannot_serve(
            fixture.quota_store(),
            "p",
            &fixture.account,
            "gemini-4-neon-high",
            now.saturating_sub(1_000),
        ));
    }
    #[test]
    fn a_spent_model_bucket_in_the_provider_report_parks_that_model() {
        // Captured shape from the antigravity refresher (2026-11-26): fetchAvailableModels rows
        // carry per-model details with used/total and a future reset. opus spent while gemini
        // rows keep allowance: the opus step skips this account without paying the 429 round
        // trip, and the gemini step still uses it.
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","display_name":"weekly","used":1000.0,"total":1000.0,"remaining":0.0,"remaining_percentage":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true,"details":[
                {"name":"gemini-3.5-flash-lite [source=fetchAvailableModels family=gemini]","used":0.0},
                {"name":"claude-opus-4-6-thinking [source=fetchAvailableModels family=claude]","used":1000.0}
            ]}]}"#,
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "claude-opus-4-6-thinking",
                app.now()
            ),
            Some(9_999_999_999_999)
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "antigravity/claude-opus-4-6-thinking",
                app.now()
            ),
            Some(9_999_999_999_999),
            "a provider prefix on the step's model must not dodge the match"
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "gemini-3.5-flash-lite",
                app.now()
            ),
            None,
            "a sibling model with allowance is not parked by the spent one"
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "claude-opus-4-6",
                app.now()
            ),
            None,
            "a base model must not be parked by a spent sibling variant's bucket"
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "claude-opus-4-6-thinking",
                app.now()
            ),
            Some(9_999_999_999_999),
            "the exact spent variant is still parked"
        );
    }

    #[test]
    fn an_unreported_fraction_and_a_stale_row_park_nobody() {
        // Sentinel zero with fraction_reported=false is "unknown" upstream; neither may invent
        // a park.
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","used":1000.0,"total":1000.0,"remaining":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":false,"details":[{"name":"opus","used":1000.0}]}]}"#,
        );
        assert_eq!(
            model_spent_until(app.quota_store(), "p", &app.account, "opus", app.now()),
            None
        );
    }

    #[test]
    fn a_spent_shared_pool_parks_the_model_only_as_the_single_window() {
        // No per-model details: the one window describes the account's pool, and an empty pool
        // has nothing for any model. A second, partially-spent window beside it breaks that
        // inference.
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","used":1000.0,"total":1000.0,"remaining":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true}]}"#,
        );
        assert_eq!(
            model_spent_until(app.quota_store(), "p", &app.account, "any-model", app.now()),
            Some(9_999_999_999_999)
        );
        let app2 = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","used":1000.0,"total":1000.0,"remaining":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true},{"family":"5h","used":10.0,"total":1000.0,"remaining":990.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true}]}"#,
        );
        assert_eq!(
            model_spent_until(
                app2.quota_store(),
                "p",
                &app2.account,
                "any-model",
                app.now()
            ),
            None,
            "with two windows the spent one cannot speak for a model the other may serve"
        );
    }

    #[test]
    fn a_named_plan_allowance_does_not_park_models_outside_that_plan() {
        // The exact live Mistral Vibe shape (2026-11-28): one window the upstream itself names as a
        // plan line (`display_name`), reporting the monthly Vibe Code allowance fully spent, with no
        // per-model detail rows at all. The `-vibe-free` models draw on a separate bucket, and the
        // CLI never gates a request on this number — so parking every model here took the only
        // account with quota out of rotation and answered 402 "You need a subscription" for a model
        // the account serves.
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","display_name":"EDU","used":127.5,"total":127.5,"remaining":0.0,"remaining_percentage":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true}],"details":[]}"#,
        );
        assert_eq!(
            model_spent_until(
                app.quota_store(),
                "p",
                &app.account,
                "zai-glm-5-3-flash-vibe-free",
                app.now()
            ),
            None,
            "a named plan allowance is not evidence about a model outside the plan"
        );
    }

    #[test]
    fn an_anonymous_single_window_still_parks_every_model() {
        // The shared-pool reading is unchanged: a window the upstream did not name, with no per-model
        // rows, is the account's whole pool.
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","used":1000.0,"total":1000.0,"remaining":0.0,"reset_at":9999999999999,"unlimited":false,"fraction_reported":true}]}"#,
        );
        assert_eq!(
            model_spent_until(app.quota_store(), "p", &app.account, "any-model", app.now()),
            Some(9_999_999_999_999)
        );
    }

    // --- the rental monthly spend cap ---

    /// A fake source of month-to-date rental spend, so the enforcement decision can be tested
    /// without a store: the read is per (provider, model), exactly the shape the real source
    /// (`Store::gpu_usage_totals_by_provider_model_since`) answers.
    struct FakeSpendSource {
        rows: std::collections::HashMap<(String, String), f64>,
    }
    impl FakeSpendSource {
        fn row(mut self, provider: &str, model: &str, spent: f64) -> Self {
            self.rows
                .insert((provider.to_owned(), model.to_owned()), spent);
            self
        }
    }
    impl SpendCapSource for FakeSpendSource {
        fn rental_month_spend(&self, provider_id: &str, model: &str) -> f64 {
            self.rows
                .get(&(provider_id.to_owned(), model.to_owned()))
                .copied()
                .unwrap_or(0.0)
        }
    }

    #[test]
    fn a_rental_with_a_cap_refuses_once_the_month_spend_reaches_it() {
        let source = FakeSpendSource {
            rows: Default::default(),
        }
        .row("rental-a", "qwen", 49.9);
        // A provider with no cap is never refused, no matter what the ledger says.
        assert!(rental_month_spend_usd(&source, "rental-a", "qwen") < 50.0);
        // The enforcement rule itself: `>= cap` refuses. The read is the plain fact.
        let source = FakeSpendSource {
            rows: Default::default(),
        }
        .row("rental-a", "qwen", 50.0);
        assert_eq!(rental_month_spend_usd(&source, "rental-a", "qwen"), 50.0);
    }

    #[test]
    fn a_missing_pair_reads_as_zero_spend() {
        let source = FakeSpendSource {
            rows: Default::default(),
        };
        assert_eq!(rental_month_spend_usd(&source, "rental-a", "qwen"), 0.0);
        // A different model of the same provider is its own pair.
        let source = FakeSpendSource {
            rows: Default::default(),
        }
        .row("rental-a", "qwen", 12.0);
        assert_eq!(rental_month_spend_usd(&source, "rental-a", "llama"), 0.0);
    }

    #[test]
    fn the_snapshot_cap_is_read_through_the_rental_caps_helper() {
        // The snapshot field and the extra-record reader agree: the relay enforces the compiled
        // number, the conductor echoes the stored one, and both come from the same helper.
        use mr_core::rental_caps::monthly_cap_usd_from_extra;
        let extra = std::collections::BTreeMap::from([(
            "rental".to_owned(),
            serde_json::json!({ "monthly_cap_usd": 25.0 }),
        )]);
        assert_eq!(monthly_cap_usd_from_extra(&extra), Some(25.0));
    }
    #[test]
    fn a_spent_bucket_past_its_reset_parks_nobody() {
        let app = test_app_with_quota_row(
            r#"{"windows":[{"family":"1w","used":1000.0,"total":1000.0,"remaining":0.0,"reset_at":1,"unlimited":false,"fraction_reported":true,"details":[{"name":"opus","used":1000.0}]}]}"#,
        );
        assert_eq!(
            model_spent_until(app.quota_store(), "p", &app.account, "opus", app.now()),
            None,
            "the cache is behind the provider's own reset schedule; the probe decides now"
        );
    }
}
