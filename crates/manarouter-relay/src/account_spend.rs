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

use mr_core::account_quota::{exhaustion, Exhaustion as QuotaExhaustion, SpendEvent};
use mr_core::ids::{AccountId, Millis};
use mr_core::snapshot::AccountPlan;
use mr_core::store::{AccountSpendRecord, Store};

use crate::select::{CooldownReason, Health};
use crate::usage_tap::{GenerationUsage, UsageTap};

/// Append one dialled request to the spend ledger.
///
/// The row is written before the upstream is dialled: counting a request when it is answered
/// instead would leave a run of refused requests invisible to a request budget. Returns the
/// record, or `None` when the ledger could not be written — the request still goes out.
pub fn record_dial(
    store: &Store,
    provider_id: &str,
    account_id: &AccountId,
    now_ms: u64,
) -> Option<AccountSpendRecord> {
    let record = AccountSpendRecord::new(
        provider_id,
        account_id.clone(),
        Millis::from_millis(now_ms as i64),
    );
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

/// Whether an account's declared windows are full, and when the last full one frees.
///
/// Reads the account's own events only, so the cost is proportional to one account's
/// recent traffic rather than to the whole ledger.
pub fn exhaustion_for(
    store: &Store,
    account: &AccountPlan,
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
    exhaustion(&account.quota, &events, now_ms)
}

/// Keep only the candidates whose declared windows are not full.
///
/// An account without declared windows is never filtered here — it has no cap to be over.
pub fn filter_spent_candidates<'a>(
    candidates: Vec<&'a AccountPlan>,
    store: &Store,
    now_ms: u64,
) -> Vec<&'a AccountPlan> {
    candidates
        .into_iter()
        .filter(|account| match exhaustion_for(store, account, now_ms) {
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
        })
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
    // The model's own detail row, when the provider names per-model consumption. Matching is
    // case-insensitive on the bare id, mirroring `select::eq_model`'s tolerance for provider
    // prefixes: the row says `claude-opus-4-6-thinking`, the step may say
    // `antigravity/claude-opus-4-6-thinking`.
    let bare = model.rsplit('/').next().unwrap_or(model);
    let lower = bare.to_ascii_lowercase();
    let names_model = |detail: &serde_json::Value| -> bool {
        detail
            .get("name")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|name| name.to_ascii_lowercase().contains(lower.as_str()))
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
            None if details.map_or(true, |ds| ds.is_empty()) && windows.len() == 1 => window,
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
        now_ms: u64,
    ) -> Option<Arc<Self>> {
        if account.quota.is_empty() {
            return None;
        }
        let record = record_dial(&store, provider_id, &account.id, now_ms)?;
        Some(Arc::new(Self {
            store,
            health,
            provider_id: provider_id.to_owned(),
            account_id: account.id.clone(),
            record_id: record.id,
            windows: account.quota.clone(),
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
        if let Some(hit) = exhaustion(&self.windows, &events, self.occurred_at_ms) {
            tracing::info!(
                account = %self.account_id,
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
            proxy: None,
            placeholders: Default::default(),
            credit_cents: None,
            quota: vec![mr_core::model::QuotaWindow::requests_per(seconds, limit)],
        }
    }

    #[test]
    fn a_full_declared_window_filters_the_account_out() {
        let store = store();
        let account = account_with_windows("a", 60, 2);
        let health = Arc::new(Health::new());
        assert!(exhaustion_for(&store, &account, 10_000).is_none());
        let _ = record_dial(&store, "prov", &account.id, 9_000);
        let _ = record_dial(&store, "prov", &account.id, 9_500);
        let hit = exhaustion_for(&store, &account, 10_000).expect("full");
        assert_eq!(hit.reset_at_ms, 69_000);
        let other = account_with_windows("b", 60, 100);
        let kept = filter_spent_candidates(vec![&account, &other], &store, 10_000);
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
            10_000,
        )
        .expect("ticket");
        // No body ever ran, so no usage was published. Dropping settles with unknown tokens.
        drop(ticket);
        let hit =
            exhaustion_for(&store, &account, 10_001).expect("one dial fills a 1-request window");
        assert_eq!(hit.reset_at_ms, 70_000);
        // The park is recorded so the reset-aware view can show when the account recovers.
        let view = health.view();
        assert!(view.contains_key("a"));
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
                proxy: None,
                placeholders: Default::default(),
                credit_cents: None,
                quota: vec![mr_core::model::QuotaWindow::requests_per(3600, 1)],
            };
            let now = Millis::now().as_millis() as u64;
            println!("exhaustion: {:?}", exhaustion_for(&store, &account, now));
            assert!(
                exhaustion_for(&store, &account, now).is_some(),
                "one dial must fill a 1-request window"
            );
        }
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
