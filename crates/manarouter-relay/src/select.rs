//! Step and account selection, and the hedged-race policy.
//!
//! # Why this is a separate module of pure functions
//!
//! Everything in this file is a decision: given a combo, a health map, a clock and a counter, which
//! step should be tried, which account should pay for it, and who won a race. None of it performs
//! I/O.
//!
//! That split is deliberate and it is the reason these decisions can be tested at all. Selection is
//! where routing bugs live — a demoted step coming back too early, a round-robin counter that skips,
//! a hedge that resolves before the higher-priority participant has had its chance — and every one of
//! those is a pure input-output question. Testing them through a live HTTP path would mean a network
//! and a flaky test; testing them here means a table of inputs and expected outputs.

use std::collections::HashMap;

use mr_core::dialect::{ComboStrategy, KeyStrategy};
use mr_core::ids::now_millis;
use mr_core::model::CooldownScope;
use mr_core::snapshot::{AccountPlan, ComboPlan, ProviderPlan, StepPlan};

/// Why an account is temporarily unusable.
///
/// The distinction drives the cooldown length and, more importantly, what the panel tells the
/// operator. A rate limit resolves itself; a rejected credential does not, and presenting the two
/// the same way sends someone to wait for a fix that requires their action.
///
/// `Serialize` spells this in snake_case for `GET /control/activity`, which is a machine reading
/// the relay's state. `as_str` keeps the hyphenated spelling the logs and the panel already use;
/// the two spellings are deliberate rather than accidental, so they are two methods rather than
/// one shared string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownReason {
    /// The provider throttled us. Resolves on its own.
    RateLimited,
    /// A declared quota window is full. Resolves on its own.
    QuotaExhausted,
    /// The credential was rejected. **Never resolves without operator action.**
    AuthFailed,
    /// Repeated transient failures. The cooldown grows with each one.
    Backoff,
    /// The client's request is malformed (400, 404, 422…). No cooldown — the account is fine.
    InvalidRequest,
    /// A self-hosted backend is cold and starting up.
    ///
    /// This is the one reason whose wait does **not** grow: a container that is still booting is
    /// expected to reject the next probe, and doubling the wait on each rejection would schedule the
    /// retry after the container is already warm. See [`COLD_START_COOLDOWN_MS`].
    ColdStart,
    /// Local capacity for the target endpoint is exhausted.
    KvBudgetExceeded,
}

impl CooldownReason {
    /// Whether waiting can fix this.
    pub fn self_healing(self) -> bool {
        !matches!(
            self,
            CooldownReason::AuthFailed | CooldownReason::InvalidRequest
        )
    }

    /// The stable identifier, for logs and the panel.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate-limited",
            Self::QuotaExhausted => "quota-exhausted",
            Self::AuthFailed => "auth-failed",
            Self::Backoff => "backoff",
            Self::InvalidRequest => "invalid-request",
            Self::ColdStart => "cold-start",
            Self::KvBudgetExceeded => "kv-budget-exceeded",
        }
    }
}

/// A temporary unavailability, with the instant it ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Cooldown {
    /// Wall-clock milliseconds at which the account becomes usable again.
    pub until_ms: u64,
    /// Why it was taken out of rotation.
    pub reason: CooldownReason,
    /// Consecutive failures so far, used to grow the next cooldown.
    pub failures: u32,
}

impl Cooldown {
    /// Whether this cooldown has elapsed.
    pub fn is_over(&self, now_ms: u64) -> bool {
        now_ms >= self.until_ms
    }
}

/// Account health, as the relay observes it.
///
/// Read-mostly and swapped whole. A request loads the map once and passes the same view down through
/// selection, so a cooldown that lands mid-request cannot make one step see two different answers.
#[derive(Debug, Default)]
pub struct Health {
    map: arc_swap::ArcSwap<HashMap<String, Cooldown>>,
}

impl Health {
    /// An empty health map: everything available.
    pub fn new() -> Self {
        Self::default()
    }

    /// A consistent view, held for the duration of a request.
    pub fn view(&self) -> arc_swap::Guard<std::sync::Arc<HashMap<String, Cooldown>>> {
        self.map.load()
    }

    /// A copy of the cooldown map, for the control endpoint.
    ///
    /// A copy rather than the guard because the caller serialises it: holding the guard across a
    /// JSON document would keep a whole generation alive for the length of a panel request. The
    /// map is small — one entry per account currently out of rotation — so this is a handful of
    /// strings, not a scan of the routing table.
    pub fn snapshot(&self) -> HashMap<String, Cooldown> {
        self.map.load().as_ref().clone()
    }

    /// Take an account out of rotation until `until_ms`.
    ///
    /// The failure count **carries forward** across a cooldown rather than resetting. That is what
    /// stops the flap described in `docs/09-reset-aware-priority.md`: an account that fails, cools
    /// down, and fails again is at two consecutive failures, so three strikes really do mean three.
    /// Resetting here would let a permanently throttled account retry forever at full rate.
    pub fn cool_down(&self, account_id: &str, until_ms: u64, reason: CooldownReason) {
        let now_ms = now_millis().max(0) as u64;
        self.map.rcu(|current| {
            // A cooldown that has elapsed is information the map no longer needs: it changes no
            // decision, and keeping it would grow the map without bound. A provider with many
            // models and accounts parks a model-shaped key per refusal, and those entries never
            // get cleared by a success on a sibling route — so without pruning, a long-running
            // relay accumulates thousands of dead entries. Expired entries are dropped once the
            // map has grown past [`COOLDOWN_MAP_SAFE_SIZE`], which bounds the map while leaving a
            // small one alone (and with it the failure counts that older tests and the flap
            // guard rely on carrying across expired parks).
            let prune = current.len() >= COOLDOWN_MAP_SAFE_SIZE;
            let mut next = HashMap::with_capacity(current.len() + 1);
            for (key, value) in current.iter() {
                if !prune || !value.is_over(now_ms) {
                    next.insert(key.clone(), *value);
                }
            }
            let failures = next.get(account_id).map_or(1, |c| c.failures + 1);
            next.insert(
                account_id.to_owned(),
                Cooldown {
                    until_ms,
                    reason,
                    failures,
                },
            );
            // `rcu` swaps whole values, so the closure returns a fresh `Arc`. Building a new map
            // rather than mutating in place is what makes a reader holding the old view keep a
            // consistent one for the length of its request.
            std::sync::Arc::new(next)
        });
    }

    /// Record a success on one route, clearing the cooldown and failure count for every shape that
    /// could have parked it.
    ///
    /// Every shape, not only the configured one: the request proves the credential answers **and**
    /// that this model answers on it, so leaving any entry in place would keep skipping a route that
    /// has just demonstrated it works. The keys here must stay the same set
    /// [`account_available_for`] reads — a success that cleared only the configured shape would
    /// leave a narrower park in place, and the route would keep failing with nothing left to learn.
    pub fn record_success(&self, provider_id: &str, account_id: &str, model: &str) {
        let keys = [
            account_id.to_owned(),
            model_key(account_id, model),
            provider_key(provider_id, model),
        ];
        self.map.rcu(|current| {
            if keys.iter().all(|key| !current.contains_key(key)) {
                return current.clone();
            }
            let mut next = HashMap::with_capacity(current.len());
            next.extend(current.iter().map(|(k, v)| (k.clone(), *v)));
            for key in &keys {
                next.remove(key);
            }
            std::sync::Arc::new(next)
        });
    }

    /// Park a whole rental platform until `until_ms`, whatever provider or account it uses.
    ///
    /// The failure count is deliberately **not** carried forward across platform parks. The count
    /// feeding `cooldown_until`'s growth models a credential that keeps refusing; a platform park
    /// is already a fixed multi-hour window, and letting it grow would turn a second dead kernel
    /// into a day-long outage for every rental on the platform.
    pub fn cool_platform(&self, platform: &str, until_ms: u64, reason: CooldownReason) {
        self.map.rcu(|current| {
            let mut next = HashMap::with_capacity(current.len() + 1);
            next.extend(current.iter().map(|(k, v)| (k.clone(), *v)));
            next.insert(
                platform_key(platform),
                Cooldown {
                    until_ms,
                    reason,
                    failures: 1,
                },
            );
            std::sync::Arc::new(next)
        });
    }

    /// Park a platform for a randomised wait drawn from the configured range, and report the
    /// instant it ends.
    ///
    /// The randomisation lives here rather than at the call site so every path that parks a
    /// platform draws its wait the same way: a range that is honoured by one caller and ignored
    /// by another is the burst this mechanism exists to prevent.
    pub fn park_platform(
        &self,
        platform: &str,
        config: &mr_core::config::RentalCooldownConfig,
    ) -> (u64, u64) {
        let secs = config.sample_secs(rand::random::<f64>());
        let until_ms = now_millis().max(0) as u64 + secs.saturating_mul(1000);
        self.cool_platform(platform, until_ms, CooldownReason::Backoff);
        (until_ms, secs)
    }

    /// When a platform park ends, if one is live. `None` when the platform is free.
    pub fn platform_parked_until(&self, platform: &str) -> Option<u64> {
        let now_ms = now_millis().max(0) as u64;
        let map = self.map.load();
        match map.get(&platform_key(platform)) {
            Some(cooldown) if !cooldown.is_over(now_ms) => Some(cooldown.until_ms),
            _ => None,
        }
    }

    /// Clear a platform park, for the operator's "try it now" action.
    pub fn clear_platform(&self, platform: &str) {
        let key = platform_key(platform);
        self.map.rcu(|current| {
            if !current.contains_key(&key) {
                return current.clone();
            }
            let mut next = HashMap::with_capacity(current.len());
            next.extend(current.iter().map(|(k, v)| (k.clone(), *v)));
            next.remove(&key);
            std::sync::Arc::new(next)
        });
    }

    /// Clear everything recorded against one account, for the operator's "try it now" action.
    ///
    /// The prefix covers the model-shaped keys as well: "try this account now" means every route on
    /// it. A provider-shaped key is deliberately left alone — it belongs to the provider's quota
    /// rather than to this credential, and clearing it would be claiming a recovery that this
    /// account cannot demonstrate.
    pub fn clear(&self, account_id: &str) {
        let prefix = format!("{account_id}{SCOPE_SEPARATOR}");
        self.map.rcu(|current| {
            let keep = current.len();
            let mut next = HashMap::with_capacity(keep);
            next.extend(
                current
                    .iter()
                    .filter(|(key, _)| key.as_str() != account_id && !key.starts_with(&prefix))
                    .map(|(k, v)| (k.clone(), *v)),
            );
            if next.len() == keep {
                return current.clone();
            }
            std::sync::Arc::new(next)
        });
    }

    /// How many consecutive failures this route has recorded: the worst of the shapes that can park
    /// it, so a model-scoped failure keeps growing rather than restarting at one each time.
    ///
    /// The count carries forward across cooldowns and resets only on a success, so it is the
    /// honest input to `cooldown_until`'s growth. Callers used to pass a hard-coded zero, which
    /// silently disabled the growth: an account that failed fifteen times in a row was parked
    /// for the same minute as one that failed once, and the combo re-walked it on every request.
    pub fn failures(
        &self,
        scope: CooldownScope,
        provider_id: &str,
        account_id: &str,
        model: &str,
    ) -> u32 {
        let map = self.map.load();
        let own = map.get(account_id).map_or(0, |c| c.failures);
        match wider_key(scope, provider_id, account_id, model)
            .and_then(|key| map.get(&key).map(|c| c.failures))
        {
            Some(wider) => own.max(wider),
            None => own,
        }
    }

    /// The number of accounts currently cooling down.
    pub fn cooling_count(&self) -> usize {
        self.map.load().len()
    }

    /// The soonest instant at which any cooling account becomes usable, if any are.
    ///
    /// Used to derive a `Retry-After` for the relay's own 429. Answering with the earliest possible
    /// recovery is the honest value: a client that waits that long will not come back before
    /// something can serve it.
    pub fn earliest_reset(&self) -> Option<u64> {
        // Only self-healing cooldowns count. An auth failure ends when the operator fixes the
        // credential, not when the clock passes; advertising its instant as a `Retry-After` would
        // promise a recovery that waiting cannot deliver.
        self.map
            .load()
            .values()
            .filter(|c| c.reason.self_healing())
            .map(|c| c.until_ms)
            .min()
    }
}

/// The size past which the cooldown map prunes expired entries on write.
///
/// See [`Health::cool_down`]: below this, entries (expired or not) are kept so failure counts
/// carry across parks; above it, expired entries are dropped to bound memory.
const COOLDOWN_MAP_SAFE_SIZE: usize = 1_024;

/// The separator between the parts of a scoped cooldown key.
///
/// `\u{1f}` (unit separator): neither an account id (a UUID, or a `mig-…` migration marker) nor a
/// model id contains a control character, so splitting on it is unambiguous — and an account-scoped
/// key stays the bare account id it has always been, which keeps existing entries, log lines and the
/// panel's `cooldowns` object readable across the change.
const SCOPE_SEPARATOR: char = '\u{1f}';

/// The prefix that marks a cooldown recorded against a whole provider rather than one credential.
const PROVIDER_PREFIX: char = '\u{1e}';

/// The model-shaped key: this credential, for this one model.
fn model_key(account_id: &str, model: &str) -> String {
    format!("{account_id}{SCOPE_SEPARATOR}{model}")
}

/// The provider-shaped key: every credential of this provider, for this one model.
fn provider_key(provider_id: &str, model: &str) -> String {
    format!("{PROVIDER_PREFIX}{provider_id}{SCOPE_SEPARATOR}{model}")
}

/// The prefix that marks a cooldown recorded against a whole **rental platform**.
///
/// Distinct from [`PROVIDER_PREFIX`] because the two answer different questions. A provider park
/// says "this configured provider is unhealthy"; a platform park says "the machine supply behind
/// every provider on this platform is unhealthy". On Kaggle that is the only reading that helps:
/// the account that hit the session cap is not the account that is broken, and failing over to a
/// sibling Kaggle account spends a second doomed submission to learn the same thing.
const PLATFORM_PREFIX: char = '';

/// The platform-shaped key: every rental on this platform, whatever provider or account it uses.
pub fn platform_key(platform: &str) -> String {
    format!("{PLATFORM_PREFIX}{platform}")
}

/// Whether the cooldown recorded under `key` has elapsed, or there is none.
fn cooldown_over(health: &HashMap<String, Cooldown>, key: &str, now_ms: u64) -> bool {
    match health.get(key) {
        None => true,
        Some(c) => c.is_over(now_ms),
    }
}

/// The extra key `scope` adds on top of the bare account id, if it adds one.
///
/// The account shape needs no entry here: it is the shape an authentication failure is recorded under
/// whatever the scope says, because a rejected credential is a fact about the account and not about
/// one model. Returning `None` for `account` is what keeps the default scope's lookups to one
/// borrowed `&str` and no allocation on the request path.
fn wider_key(
    scope: CooldownScope,
    provider_id: &str,
    account_id: &str,
    model: &str,
) -> Option<String> {
    match scope {
        CooldownScope::Account => None,
        CooldownScope::Model => Some(model_key(account_id, model)),
        CooldownScope::Provider => Some(provider_key(provider_id, model)),
    }
}

/// The key a refusal on one route is recorded under.
///
/// Two cases ignore the scope, because they describe the credential rather than its limits: an
/// authentication failure is recorded against the account — parking one model would leave the same
/// rejection waiting on every other one — and a malformed request is not recorded at all, which the
/// caller enforces by returning before it reaches here.
pub fn cooldown_key(
    scope: CooldownScope,
    provider_id: &str,
    account_id: &str,
    model: &str,
    reason: CooldownReason,
) -> String {
    match wider_key(scope, provider_id, account_id, model) {
        Some(key) if reason != CooldownReason::AuthFailed => key,
        _ => account_id.to_owned(),
    }
}

/// Whether an account is usable right now, considering only the account-shaped key.
///
/// Takes the map by reference rather than loading it itself, so one request resolves every account
/// against a single consistent view.
pub fn account_available(
    account_id: &str,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
) -> bool {
    cooldown_over(health, account_id, now_ms)
}

/// Whether an account can serve one model right now.
///
/// Every shape that can park this route is consulted — the credential, the model on that credential,
/// and the model across the provider — rather than only the provider's configured `cooldown_scope`.
/// The configured scope is a *ceiling* for failures whose cause is unknown; a refusal that plainly
/// concerns one model is recorded at the narrower shape, whatever that ceiling is. A reader that
/// consulted only the ceiling would therefore miss the entry it had just written and send the next
/// request to an upstream that has already refused it, which is how a plan refusal became an
/// endless stream of `429`s instead of a parked model. Consulting every shape cannot widen a park:
/// it only makes a narrow one visible.
pub fn account_available_for(
    provider_id: &str,
    account_id: &str,
    model: &str,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
) -> bool {
    // Nothing is parked, which is the ordinary case: skipping the composed keys keeps the request
    // path free of allocation while the map is empty.
    if health.is_empty() {
        return true;
    }
    cooldown_over(health, account_id, now_ms)
        && cooldown_over(health, &model_key(account_id, model), now_ms)
        && cooldown_over(health, &provider_key(provider_id, model), now_ms)
}

/// The instant at which a route's own cooldowns have all elapsed, or `None` when it has none.
///
/// The same three shapes [`account_available_for`] consults, for the same reason, and the latest of
/// them rather than the earliest: a route is usable only when nothing about it is still cooling, and
/// reporting the soonest expiry of two would promise a service that the other one still refuses.
pub fn route_reset_instant(
    provider_id: &str,
    account_id: &str,
    model: &str,
    health: &HashMap<String, Cooldown>,
) -> Option<u64> {
    route_cooldown(provider_id, account_id, model, health).map(|c| c.until_ms)
}

/// The cooldown that determines when this account can serve the model again.
pub(crate) fn route_cooldown<'a>(
    provider_id: &str,
    account_id: &str,
    model: &str,
    health: &'a HashMap<String, Cooldown>,
) -> Option<&'a Cooldown> {
    [
        account_id.to_owned(),
        model_key(account_id, model),
        provider_key(provider_id, model),
    ]
    .iter()
    .filter_map(|key| health.get(key))
    .max_by_key(|c| c.until_ms)
}

/// Whether a step has at least one usable account for `model`.
pub fn step_available(
    provider: &ProviderPlan,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
) -> bool {
    // A step whose provider exists but has no accounts at all is unavailable. That case is real: an
    // operator adds a provider, adds a combo step for it, and has not yet attached a credential.
    // Treating it as available would send a request with no credential and return the provider's
    // 401, which reads as an authentication bug rather than as a missing setup step.
    if provider.accounts.is_empty() {
        return false;
    }
    provider
        .accounts
        .iter()
        .any(|a| account_available_for(provider.id.as_str(), a.id.as_str(), model, health, now_ms))
}

/// Whether `step` may use `account`.
///
/// A step that names no selection may use every account, which is the default and what every direct
/// `provider/model` resolution carries. A step that names one may use only those accounts, and a
/// selection that resolved to nothing may use none — the operator asked for accounts that are not
/// available, and widening back to everyone would send the request from an account they excluded.
pub fn step_allows_account(step: &StepPlan, account: &AccountPlan) -> bool {
    match &step.accounts {
        None => true,
        Some(selected) => selected.iter().any(|id| id == &account.id),
    }
}

/// Whether a step has at least one usable account that allows the requested model.
pub fn step_has_usable_account(
    provider: &ProviderPlan,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    step: &StepPlan,
) -> bool {
    step_has_usable_account_if(provider, health, now_ms, step, |_| true)
}

/// Like [`step_has_usable_account`], but every candidate account must also pass `spend_ok` — the
/// caller's view of the declared-quota ledger.
///
/// The relay's attempt path filters ledger-spent accounts out of the candidate list before it
/// dials anything, so a step whose every account is ledger-spent is **not** actually usable even
/// though no cooldown says so. Ordering, sticky preference and the sibling-account probe that read
/// only the cooldown map disagree with what an attempt will accept: they order and pin a step whose
/// every candidate is spent, and the request pays a failed attempt before falling through. Passing
/// the ledger's verdict as `spend_ok` makes the predicates agree with what an attempt will accept.
pub fn step_has_usable_account_if<'a>(
    provider: &'a ProviderPlan,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    step: &StepPlan,
    mut spend_ok: impl FnMut(&'a AccountPlan) -> bool,
) -> bool {
    provider.accounts.iter().any(|a| {
        step_allows_account(step, a)
            && account_allows_model(a, &step.model)
            && account_available_for(
                provider.id.as_str(),
                a.id.as_str(),
                &step.model,
                health,
                now_ms,
            )
            && spend_ok(a)
    })
}

/// The order in which a combo's steps should be tried, as indices into `combo.steps`.
///
/// # The strategy rules
///
/// * `priority` — the operator's order, with steps that have no usable account moved to the back.
/// * `round-robin` — the operator's order, rotated by the combo's counter.
/// * `reset-aware-priority` — the operator's order, stable-partitioned so that unavailable steps keep
///   their relative order and go after every healthy one, ordered by earliest reset.
///
/// A step whose provider cannot be resolved at all is treated as unavailable. It cannot serve a
/// request, and leaving it in place would mean every request pays a failed lookup before moving on.
pub fn order_steps(
    combo: &ComboPlan,
    providers: &[ProviderPlan],
    health: &HashMap<String, Cooldown>,
    counter: u64,
    now_ms: u64,
) -> Vec<usize> {
    order_steps_with(combo, providers, health, counter, now_ms, |_, _| true)
}

/// [`order_steps`] with the caller's declared-quota verdict per account.
///
/// Availability for *ordering* must agree with what an attempt will accept, or the operator's order
/// degenerates into a fixed tax: a step whose every selected account is ledger-spent counts
/// "available" on cooldowns alone, is attempted first, and is skipped — on every request — before
/// the step that could serve is reached. Passing the spend-ledger verdict here puts such a step in
/// the unavailable group up front, with its reset-aware position.
pub fn order_steps_with<'a>(
    combo: &'a ComboPlan,
    providers: &'a [ProviderPlan],
    health: &HashMap<String, Cooldown>,
    counter: u64,
    now_ms: u64,
    // Step-aware availability: the spend verdict can depend on the step's model (provider quota
    // reports are per-model), so the predicate sees the step and the account, mirroring
    // `server::step_can_serve`.
    mut spend_ok: impl FnMut(&'a StepPlan, &'a AccountPlan) -> bool,
) -> Vec<usize> {
    let mut order = Vec::with_capacity(combo.steps.len());
    let mut parked = smallvec::SmallVec::<[usize; 8]>::new();
    for (index, step) in combo.steps.iter().enumerate() {
        let available = providers
            .get(step.provider_index as usize)
            .is_some_and(|provider| {
                step_has_usable_account_if(provider, health, now_ms, step, |account| {
                    spend_ok(step, account)
                })
            });
        if available {
            order.push(index);
        } else {
            parked.push(index);
        }
    }

    match combo.strategy {
        ComboStrategy::RoundRobin if !order.is_empty() => {
            let shift = (counter % order.len() as u64) as usize;
            order.rotate_left(shift);
        }
        ComboStrategy::ResetAwarePriority => {
            parked
                .sort_by_key(|&index| step_earliest_reset(&combo.steps[index], providers, health));
        }
        _ => {}
    }
    order.extend_from_slice(&parked);
    order
}

/// The earliest instant at which a step could become usable.
///
/// `u64::MAX` when nothing is known, which sorts a step with no known reset last. That is the honest
/// position: an account with no known reset is less likely to recover soon than one with a stated
/// instant, and it still stays in the list either way, so the ordering degrades but correctness does
/// not.
fn step_earliest_reset(
    step: &StepPlan,
    providers: &[ProviderPlan],
    health: &HashMap<String, Cooldown>,
) -> u64 {
    let Some(provider) = providers.get(step.provider_index as usize) else {
        return u64::MAX;
    };
    // Accounts that forbid this model, or that the step does not select, are not candidates for
    // it, so their cooldowns say nothing about when the step can serve it. Including a
    // selected-out cooling account would let its reset decide where the unavailable tail puts
    // the step — agreement with `step_has_usable_account_if`, which honors the same selection.
    provider
        .accounts
        .iter()
        .filter(|a| step_allows_account(step, a) && account_allows_model(a, &step.model))
        .filter_map(|a| {
            route_reset_instant(provider.id.as_str(), a.id.as_str(), &step.model, health)
        })
        .min()
        .unwrap_or(u64::MAX)
}

/// Every account a step may use, in the order the key strategy wants them tried.
///
/// `counter` is the step's own rotation counter, so that two steps on the same provider do not
/// advance each other's position.
///
/// Health and the model lists filter here; the strategy orders what remains, and the first entry is
/// [`pick_account`]'s choice. The whole list is returned because health is not the only reason an
/// account can be unusable: an account whose credential is absent from the vault, or whose OAuth
/// refresh was rejected, cannot serve this request either, and skipping it to the next candidate is
/// the same decision with the same ordering. A caller that discovers such a reason must walk this
/// list rather than invent a second ordering that could disagree with it.
///
/// An empty list means every account is cooling down or forbidden this model, which the caller must
/// treat as "this step cannot serve" rather than as an error — the next step in the order is the
/// right answer.
pub fn account_candidates<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
) -> Vec<&'a AccountPlan> {
    account_candidates_with(
        provider, strategy, counter, health, now_ms, model, true, None,
    )
}

/// The same ordered list, preferring the least-busy account when several are eligible.
///
/// `load` is the in-flight request count per account id, from the relay's live counter. A stable
/// sort keeps the order the strategy produced within each equal-load group, so priority and
/// round-robin orderings still decide who wins when nobody is busy.
pub fn account_candidates_with_load<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
    load: &HashMap<String, u64>,
) -> Vec<&'a AccountPlan> {
    account_candidates_with(
        provider,
        strategy,
        counter,
        health,
        now_ms,
        model,
        true,
        Some(load),
    )
}

/// The same ordered list, but with the cooldown filter left out.
///
/// A cooldown is a prediction about the near future, not a fact about now: an account that was
/// throttled a minute ago may answer perfectly well. When every step of a combo is cooling down,
/// refusing the request without trying anything is the worst of the available answers, so the
/// caller uses this to make one last attempt on the step that recovers soonest. The model filter
/// still applies — an account that is not allowed to serve this model will not start being allowed
/// because the request was desperate.
///
/// The order is the recovery order, not the operator's: the caller is about to fail over across
/// these accounts one by one, and the one that recovers soonest is the likeliest to answer —
/// operator order would spend the first attempt on whichever account happens to be configured
/// first, every time, and the retry loop would only reach a sibling the operator had already
/// fixed once that account's park expired. An account with no cooldown entry recovers "now", and
/// goes first.
pub fn account_candidates_ignoring_cooldowns<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
) -> Vec<&'a AccountPlan> {
    account_candidates_ignoring_cooldowns_with_load(
        provider,
        strategy,
        counter,
        health,
        now_ms,
        model,
        &HashMap::new(),
    )
}

/// The recovery-order variant, preferring the least-busy account within each recovery instant.
pub fn account_candidates_ignoring_cooldowns_with_load<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
    load: &HashMap<String, u64>,
) -> Vec<&'a AccountPlan> {
    let mut candidates = account_candidates_with(
        provider,
        strategy,
        counter,
        health,
        now_ms,
        model,
        false,
        Some(load),
    );
    candidates.sort_by_key(|account| {
        route_reset_instant(provider.id.as_str(), account.id.as_str(), model, health).unwrap_or(0)
    });
    candidates
}

#[allow(clippy::too_many_arguments)] // selection inputs are a single decision; a context struct here would be ceremony
fn account_candidates_with<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
    respect_cooldowns: bool,
    load: Option<&HashMap<String, u64>>,
) -> Vec<&'a AccountPlan> {
    // Candidates in the operator's order. `priority` is expressed by the order of the account list
    // in the configuration, so nothing here needs to sort for that strategy.
    let mut candidates: Vec<&AccountPlan> = provider
        .accounts
        .iter()
        .filter(|a| {
            !respect_cooldowns
                || account_available_for(provider.id.as_str(), a.id.as_str(), model, health, now_ms)
        })
        .filter(|a| account_allows_model(a, model))
        .collect();

    match strategy {
        KeyStrategy::Priority => {}
        KeyStrategy::RoundRobin => rotate_candidates(&mut candidates, counter),
        KeyStrategy::Random => {
            // Seeded from the counter rather than from the OS, so a test can be deterministic and a
            // production call is still unpredictable. Pulling entropy on the request path would be a
            // syscall per request for a decision that does not need it.
            let mut x = counter
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(now_ms);
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            rotate_candidates(&mut candidates, x);
        }
        KeyStrategy::LeastUsed => {
            // `max_concurrent` is the only load signal the snapshot carries, and it is a *capacity*,
            // not a count of in-flight requests. Using it as a tie-break keeps the pool fresh when
            // capacities differ, and it is honest about being a preference rather than a
            // measurement — a real least-used needs a counter the relay does not keep per account.
            candidates.sort_by_key(|a| std::cmp::Reverse(a.max_concurrent));
        }
    }

    // Spread concurrent load: when several accounts are eligible, prefer the least-busy one so a
    // burst of concurrent requests does not pile onto a single key and trip its rate limit. The
    // sort is stable, so equal-load candidates keep the ordering the strategy produced.
    if let Some(load) = load {
        candidates.sort_by_key(|account| load.get(account.id.as_str()).copied().unwrap_or(0));
    }
    // Free accounts before paid ones, within the order everything above produced. This runs last
    // so neither the strategy's rotation nor the load sort can undo it; see [`prefer_free_first`].
    prefer_free_first(&mut candidates, model);
    candidates
}

/// Rotate a candidate list so the strategy's next choice is first, leaving an empty list alone.
fn rotate_candidates(accounts: &mut [&AccountPlan], by: u64) {
    if accounts.is_empty() {
        return;
    }
    let shift = (by % accounts.len() as u64) as usize;
    accounts.rotate_left(shift);
}

/// Choose an account for a step.
///
/// This is the first of [`account_candidates`]'s ordered list: the same filtering and the same
/// strategy ordering, so a caller that needs to fall through to a later candidate is reading the
/// list this function read.
///
/// Returns `None` when every account is cooling down, which the caller must treat as "this step
/// cannot serve" rather than as an error — the next step in the order is the right answer.
pub fn pick_account<'a>(
    provider: &'a ProviderPlan,
    strategy: KeyStrategy,
    counter: u64,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    model: &str,
) -> Option<&'a AccountPlan> {
    account_candidates(provider, strategy, counter, health, now_ms, model)
        .into_iter()
        .next()
}

/// Whether an account may serve `model`: its allow/deny lists, then the plan it is on.
///
/// Deny wins over allow. An operator who adds a model to both lists has made a contradiction, and the
/// safe reading of a contradiction about spending money is the restrictive one.
///
/// The provider plan is the second gate. An account on a named catalogue tier may serve only that
/// tier's models - the case the field exists for is the free-tier key that answers a paid model with
/// `403 tier_not_allowed`, which the relay would otherwise park as an exhausted account for an hour.
/// The gate runs after the deny check and before the allow list, and the plan's set is matched with
/// the same tolerance the allow list has: literal ids, and a single trailing `*` for a family. An
/// account naming no plan passes through to the allow list untouched, which is every pre-existing
/// configuration.
pub fn account_allows_model(account: &AccountPlan, model: &str) -> bool {
    if account.models_deny.iter().any(|m| eq_model(m, model)) {
        return false;
    }
    if let Some(plan_models) = &account.plan_models {
        // An empty plan set is the plan saying "this tier serves nothing", not a missing gate.
        // The entries are the same shapes `models_allow` accepts - literal ids, a bare `*` for
        // everything, a single trailing `*` for a family - so an operator can move a tier's
        // catalogue between the plan and an account's own list without learning a second syntax.
        // `billing_pattern_matches` is that matcher under its billing name; reuse keeps the two
        // gates from drifting apart the way a second glob implementation always does.
        //
        // The plan is necessary, not sufficient: a model outside the plan is refused here, and a
        // model inside it still has to pass the account's own allow list below. The plan is a
        // catalogue statement about the tier, not an override of the operator's explicit lists.
        if !plan_models
            .iter()
            .any(|m| m == "*" || billing_pattern_matches(m, model))
        {
            return false;
        }
    }
    if account.models_allow.is_empty() {
        return true;
    }
    account.models_allow.iter().any(|m| eq_model(m, model))
}

/// Whether the operator has labelled the cost of serving `model` on this account as paid.
///
/// The account-wide [`BillingPlan`] is the default answer, and a per-model label overrides it
/// exactly as the per-model access lists do: a label whose pattern matches the model decides,
/// with the **free** label winning over the account-wide **paid** one, because the restrictive
/// reading of a contradiction about spending money is the one that keeps allowances intact.
///
/// The match is deliberately the same shape as [`account_allows_model`]: provider prefixes on
/// either side are the same model, and a single trailing `*` globs a family. An unlabelled
/// account reads as free, never as unknown — the config file has carried no plan information for
/// its whole life, and every account in such a configuration must keep today's order.
fn account_paid_for_model(account: &AccountPlan, model: &str) -> bool {
    use mr_core::model::BillingPlan;
    let covered_by = |plan: BillingPlan| {
        account
            .model_billing
            .iter()
            .any(|(pattern, own)| *own == plan && billing_pattern_matches(pattern, model))
    };
    if covered_by(BillingPlan::Free) {
        return false;
    }
    if covered_by(BillingPlan::Paid) {
        return true;
    }
    account.billing_plan == Some(BillingPlan::Paid)
}

/// Whether a per-model billing pattern names `model`, with [`eq_model`]'s tolerance plus the
/// trailing-`*` glob the allow lists accept. A glob is matched on the provider-suffix of both
/// sides, so `claude-*` labels `anthropic/claude-opus` without the operator spelling the prefix.
fn billing_pattern_matches(pattern: &str, model: &str) -> bool {
    // A fn item rather than a closure: a closure that returns a borrow of its own argument does
    // not have a nameable lifetime, and a plain fn elides it correctly.
    fn tail(s: &str) -> &str {
        s.rsplit_once('/').map_or(s, |(_, tail)| tail)
    }
    match pattern.strip_suffix('*') {
        Some(prefix) => {
            let (p, m) = (tail(prefix), tail(model));
            m.len() >= p.len() && m[..p.len()].eq_ignore_ascii_case(p)
        }
        None => eq_model(pattern, model),
    }
}

/// Reorder the candidate list so every account labelled **paid** for this model is tried last,
/// keeping the order inside each group exactly as the strategy produced it.
///
/// This is the free-first account picker. The rule it implements is a preference, not a filter:
/// paid accounts stay in the list, and when every eligible account is paid (or none is labelled)
/// the order the strategy chose is returned untouched. That last part is deliberate — a
/// configuration that never mentions plans produces byte-identical candidate lists to the
/// previous build, and an operator who labels one account `paid` changes only where that account
/// sits, never who is eligible.
///
/// The partition runs **last**, after the strategy and the load sort, so it cannot be undone by
/// either: an earlier re-ordering would decide within a group, and this decides only between
/// groups. It is a stable partition rather than a sort for the same reason
/// [`stable_partition_by`] is — a sort is only stable by convention, and the operator's order is
/// not ours to permute.
fn prefer_free_first(candidates: &mut Vec<&AccountPlan>, model: &str) {
    let paid_known = candidates.iter().any(|a| account_paid_for_model(a, model));
    if !paid_known {
        // No account is labelled paid for this model: nothing here can inform the order, so the
        // strategy's own order stands. This is the branch every pre-existing configuration takes.
        return;
    }
    let mut free = Vec::with_capacity(candidates.len());
    let mut paid = Vec::new();
    for account in candidates.drain(..) {
        if account_paid_for_model(account, model) {
            paid.push(account);
        } else {
            free.push(account);
        }
    }
    free.extend(paid);
    *candidates = free;
}
/// Model-id comparison, tolerant of a provider prefix on either side.
///
/// An operator writes `claude-sonnet-4-5` in one place and `anthropic/claude-sonnet-4-5` in another,
/// and both readings are meant. Comparing raw strings would make the allow-list silently not match,
/// which reads as the router ignoring the list rather than as a formatting detail.
fn eq_model(a: &str, b: &str) -> bool {
    // Borrowed, not owned: this runs once per allow/deny entry for every account considered on the
    // request path, and looking at the tail of a model id never needed an allocation.
    fn strip(s: &str) -> &str {
        match s.rsplit_once('/') {
            Some((_, tail)) => tail,
            None => s,
        }
    }
    a.eq_ignore_ascii_case(b) || strip(a).eq_ignore_ascii_case(strip(b))
}

/// What a hedge should do now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HedgeDecision {
    /// Participant `index` (an index into the race's own order) has won.
    Resolved(usize),
    /// Keep waiting; a higher-priority participant is still unresolved.
    Waiting,
    /// The window has expired and nobody replied inside it.
    NoWinner,
}

/// The state of one race participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Participant {
    /// Milliseconds since the race started, when the response arrived. `None` while unresolved.
    pub arrived_at_ms: Option<u64>,
    /// Whether the participant has failed and will never arrive.
    pub failed: bool,
}

impl Participant {
    /// A participant that has not yet replied.
    pub const PENDING: Self = Self {
        arrived_at_ms: None,
        failed: false,
    };

    /// A participant that replied after `ms`.
    pub const fn arrived(ms: u64) -> Self {
        Self {
            arrived_at_ms: Some(ms),
            failed: false,
        }
    }

    /// A participant that will never reply.
    pub const FAILED: Self = Self {
        arrived_at_ms: None,
        failed: true,
    };

    /// Whether this participant's outcome is settled.
    pub fn is_resolved(&self) -> bool {
        self.failed || self.arrived_at_ms.is_some()
    }

    /// Whether it replied inside the eligibility window.
    pub fn replied_in_window(&self, window_ms: u64) -> bool {
        matches!(self.arrived_at_ms, Some(t) if t <= window_ms)
    }
}

/// Decide a race.
///
/// `participants` is in **priority order**, highest priority first. `window_ms` is the eligibility
/// window, and `elapsed_ms` is how long the race has been running.
///
/// # The rules, and why they are these rules
///
/// * The winner is the **highest-priority** participant that replied inside the window — not the
///   fastest. A race that rewarded raw speed would make the operator's ordering decorative.
/// * If the top participant replies inside the window, the race resolves **immediately**. Waiting for
///   the others would be waiting for a decision already made, and the user is waiting with it.
/// * The window is an **eligibility gate, not a timeout.** Its expiry never fails the request; it
///   only means nobody won on priority, and the caller falls back to its failure mode.
/// * A decision commits once every higher-priority participant is **resolved** — either because it
///   replied or because it failed. A lower-priority participant cannot win while a higher-priority
///   one might still reply in time.
pub fn hedge_decide(
    participants: &[Participant],
    window_ms: u64,
    elapsed_ms: u64,
) -> HedgeDecision {
    if participants.is_empty() {
        return HedgeDecision::NoWinner;
    }

    let expired = elapsed_ms >= window_ms;
    let mut first_reply = None;
    for (index, participant) in participants.iter().enumerate() {
        if participant.replied_in_window(window_ms) {
            return HedgeDecision::Resolved(index);
        }
        if participant.arrived_at_ms.is_some() {
            first_reply.get_or_insert(index);
        } else if !participant.failed {
            // A pending participant blocks every lower-priority eligibility decision.
            if !expired {
                return HedgeDecision::Waiting;
            }
            return first_reply
                .or_else(|| {
                    participants[index + 1..]
                        .iter()
                        .position(|later| later.arrived_at_ms.is_some())
                        .map(|offset| index + 1 + offset)
                })
                .map_or(HedgeDecision::Waiting, HedgeDecision::Resolved);
        }
    }
    if expired {
        first_reply.map_or(HedgeDecision::NoWinner, HedgeDecision::Resolved)
    } else {
        HedgeDecision::Waiting
    }
}

/// How long an account should be cooled down after a failure.
///
/// Returns the instant, so callers do not each reinvent the arithmetic, and so the growing backoff
/// lives in one place.
/// How long a cold self-hosted backend is left alone before the next attempt.
///
/// A calibrated default, not a measurement. Modal's `scaledown_window` default is 60 s and a vLLM
/// container that must load weights commonly takes 60-120 s to answer its first request, while the
/// relay's own ceiling for a `modal_vllm` first byte is 300 s (`cold_start_ttfb_timeout_ms`). 90 s is
/// the shortest window that outlasts the common boot without spending most of that ceiling asleep.
pub const COLD_START_COOLDOWN_MS: u64 = 90_000;

/// A stated wait this short, repeated on refusals, is a re-issued guess rather than a
/// recovery instant, and grows like unstated backoff (see `cooldown_until`). One statement is
/// still honoured verbatim; growth begins with the second consecutive refusal.
pub const REPEATED_SHORT_STATED_WAIT_MS: u64 = 10_000;

/// The longest an unstated 429 may park an account for.
///
/// A rate limit without a `Retry-After` is burst pressure that clears in seconds, not an outage
/// the configured default cooldown models. Parking such an account for the default (60 s live)
/// turns one throttled call into a minute-long outage for every request that arrives while the
/// park is live, each of which then sits out its own hold budget to learn the same thing. The
/// park only has to outlive the sibling sweep, so it is clamped to the hold loop's poll interval:
/// the account returns exactly when the next probe would have dialled it anyway.
pub const RATE_LIMIT_PARK_MS: u64 = 2_000;

pub fn cooldown_until(
    reason: CooldownReason,
    previous_failures: u32,
    retry_after_ms: Option<u64>,
    config: &mr_core::config::QuotaConfig,
) -> u64 {
    // `now_millis` is signed because it is a wall clock; the cooldown arithmetic is not, and a
    // negative clock would otherwise saturate into a cooldown that never ends.
    let now = now_millis().max(0) as u64;
    let base = match reason {
        CooldownReason::AuthFailed => config.auth_failure_cooldown_secs.saturating_mul(1000),
        CooldownReason::InvalidRequest => 0,
        CooldownReason::ColdStart => COLD_START_COOLDOWN_MS,
        CooldownReason::RateLimited
        | CooldownReason::QuotaExhausted
        | CooldownReason::Backoff
        | CooldownReason::KvBudgetExceeded => config.default_cooldown_secs.saturating_mul(1000),
    };

    // A provider's own `retry-after` is knowledge and outranks the configured guess.
    let stated = config.live_signals_win.then_some(retry_after_ms).flatten();
    let chosen = stated.unwrap_or(base);

    // The backoff grows with repetition, because a provider that states nothing and rejects three
    // times running is not going to honour a fourth guess. Doubling is bounded by two doublings so
    // that a long-running account cannot end up cooling for a week.
    //
    // Two reasons are exempt. A cold start's rejections are one container still loading weights, so
    // growing the wait moves the retry past the moment it becomes usable. And a *stated* recovery
    // instant is an answer, not a guess: multiplying it turns a provider's "resets in 13h" into two
    // days of a healthy account sitting idle, which is precisely the opposite of what the statement
    // is for. If the provider breaks its own promise, the next refusal is free to cool it again.
    //
    // A third case only looks like the exemption and is really the first one wearing a mask: a
    // provider that states a SHORT wait every refusal (antigravity's pro buckets answer a bare
    // `retry in 10s` on every throttled call, 2026-11-26) is not stating a recovery instant, it is
    // re-issuing a guess. Honouring the same 10s verbatim probes the spent account on every
    // request window forever. So a repeated short stated wait grows like an unstated one - the
    // growth applies only while refusals keep repeating, and only to waits too short to be a real
    // window boundary (a genuine "resets in 13h" statement is never 10 seconds long).
    let repeated_short_wait =
        previous_failures > 0 && stated.is_some_and(|ms| ms <= REPEATED_SHORT_STATED_WAIT_MS);
    let growth = match reason {
        CooldownReason::ColdStart => 1,
        _ if stated.is_some() && !repeated_short_wait => 1,
        _ => 1u64 << previous_failures.min(2),
    };

    // An unstated 429 is a per-minute throttle, not an outage: Google answers it for burst
    // pressure that clears in seconds while the hold loop is still sleeping its first poll
    // interval. Parking such an account for the configured default (60s live) turns one
    // throttled call into a minute-long outage for every other request, each of which then has
    // to sit out its own hold budget to learn the same thing. The park's only job is to let the
    // sibling sweep proceed; it must not outlive the throttle it records. Clamp to the same
    // poll interval the hold loop uses, so the account re-enters rotation when the next probe
    // would have dialled it anyway — and keep the repetition growth so a provider that keeps
    // refusing still escalates.
    let chosen = match reason {
        CooldownReason::RateLimited if stated.is_none() => chosen.min(RATE_LIMIT_PARK_MS),
        _ => chosen,
    };
    now.saturating_add(chosen.saturating_mul(growth))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_rate_limits_respect_the_stated_wait() {
        let config = mr_core::config::QuotaConfig {
            live_signals_win: true,
            ..Default::default()
        };
        let now = now_millis().max(0) as u64;
        let until = cooldown_until(CooldownReason::RateLimited, 1, Some(10_000), &config);
        assert!(until >= now + 10_000);
    }
}
