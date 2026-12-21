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
use crate::usage_tap::{GenerationUsage, ObservedBody, UsageSink};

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

/// Read this account's declared windows, retaining the reset of the controlling window.
pub fn exhaustion_for(
    store: &Store,
    account: &AccountPlan,
    model: Option<&str>,
    now_ms: u64,
) -> Option<QuotaExhaustion> {
    let events = recent_spend(store, account, now_ms)?;
    pool_exhaustion_from_events(model, &account.quota, &events, now_ms)
}

/// Quota input for a single ordering decision. Attempts reread quota before dialing.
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
    let Some(events) = recent_spend(store, account, now_ms) else {
        return true;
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
    let Some(value) = recent_quota(store, provider_id, account, now_ms) else {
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
    let value = recent_quota(store, provider_id, account, now_ms)?;
    reported_model_reset(&value, model, now_ms)
}

fn reported_model_reset(value: &serde_json::Value, model: &str, now_ms: u64) -> Option<u64> {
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
    if windows.len() == 1 && names_a_plan_allowance(&windows[0], value) {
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
        let window_key = window.get("key").and_then(serde_json::Value::as_str);
        let window_names_model = window_key.is_some_and(|key| key.eq_ignore_ascii_case(bare));
        let details = window.get("details").and_then(serde_json::Value::as_array);
        // When details name models, the per-model numbers live in the matched detail and the
        // window's own remaining/used describe the shared pool — which a spent sibling would
        // drag to zero for everyone. The matched detail is the authority for its model.
        let matched = details.and_then(|ds| ds.iter().find(|d| names_model(d)));
        let source = match matched {
            Some(detail) => detail,
            // An explicitly keyed window for this model is its own authority. This is the pooled
            // shape: a daily allowance alongside a model-specific promotion pool, each reporting
            // its own fraction and reset. The promotion's spent state parks only its model; the
            // daily allowance still answers for everything else.
            _ if window_names_model => window,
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
        // A full generic (unpooled) window takes the whole account out of rotation. A full *pooled*
        // window only exhausts the pool this model draws from: parking the account would also
        // refuse models of every other pool, which the ordering path (`OrderingQuota`) and
        // `all_pools_usable` deliberately keep serving. That case parks the model-shaped key only.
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

/// A response body that reports observed usage to its provider-account ticket.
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
        // The daily allowance still has headroom for every non-German model.
        assert_eq!(reported_model_reset(&row, "claude-sonnet", now), None);
        // A spent promotion window whose reset has passed parks nobody.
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
        // A single-window row that names no model speaks for the whole account, as before.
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
        // A per-model detail list that names only `daily` is not authority for `gemini-neon`.
        assert_eq!(reported_model_reset(&row, "gemini-neon", now), None);
        assert_eq!(
            reported_model_reset(&row, "daily", now),
            Some(1_798_100_000_000)
        );
    }
}
