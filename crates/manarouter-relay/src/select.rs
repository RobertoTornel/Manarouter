use std::collections::HashMap;

use mr_core::dialect::{ComboStrategy, KeyStrategy};
use mr_core::ids::now_millis;
use mr_core::model::CooldownScope;
use mr_core::snapshot::{AccountPlan, ComboPlan, ProviderPlan, StepPlan};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CooldownReason {
    RateLimited,
    QuotaExhausted,
    AuthFailed,
    Backoff,
    InvalidRequest,
    ColdStart,
    KvBudgetExceeded,
}

impl CooldownReason {
    pub fn self_healing(self) -> bool {
        !matches!(
            self,
            CooldownReason::AuthFailed | CooldownReason::InvalidRequest
        )
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct Cooldown {
    pub until_ms: u64,
    pub reason: CooldownReason,
    pub failures: u32,
}

impl Cooldown {
    pub fn is_over(&self, now_ms: u64) -> bool {
        now_ms >= self.until_ms
    }
}

#[derive(Debug, Default)]
pub struct Health {
    map: arc_swap::ArcSwap<HashMap<String, Cooldown>>,
}

impl Health {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn view(&self) -> arc_swap::Guard<std::sync::Arc<HashMap<String, Cooldown>>> {
        self.map.load()
    }

    pub fn snapshot(&self) -> HashMap<String, Cooldown> {
        self.map.load().as_ref().clone()
    }

    pub fn cool_down(&self, account_id: &str, until_ms: u64, reason: CooldownReason) {
        let now_ms = now_millis().max(0) as u64;
        self.map.rcu(|current| {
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
            std::sync::Arc::new(next)
        });
    }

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

    pub fn platform_parked_until(&self, platform: &str) -> Option<u64> {
        let now_ms = now_millis().max(0) as u64;
        let map = self.map.load();
        match map.get(&platform_key(platform)) {
            Some(cooldown) if !cooldown.is_over(now_ms) => Some(cooldown.until_ms),
            _ => None,
        }
    }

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

    pub fn cooling_count(&self) -> usize {
        self.map.load().len()
    }

    pub fn earliest_reset(&self) -> Option<u64> {
        self.map
            .load()
            .values()
            .filter(|c| c.reason.self_healing())
            .map(|c| c.until_ms)
            .min()
    }
}

const COOLDOWN_MAP_SAFE_SIZE: usize = 1_024;

const SCOPE_SEPARATOR: char = '\u{1f}';

const PROVIDER_PREFIX: char = '\u{1e}';

fn model_key(account_id: &str, model: &str) -> String {
    format!("{account_id}{SCOPE_SEPARATOR}{model}")
}

fn provider_key(provider_id: &str, model: &str) -> String {
    format!("{PROVIDER_PREFIX}{provider_id}{SCOPE_SEPARATOR}{model}")
}

const PLATFORM_PREFIX: char = '';

pub fn platform_key(platform: &str) -> String {
    format!("{PLATFORM_PREFIX}{platform}")
}

fn cooldown_over(health: &HashMap<String, Cooldown>, key: &str, now_ms: u64) -> bool {
    match health.get(key) {
        None => true,
        Some(c) => c.is_over(now_ms),
    }
}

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

pub fn account_available(
    account_id: &str,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
) -> bool {
    cooldown_over(health, account_id, now_ms)
}

pub fn account_available_for(
    provider_id: &str,
    account_id: &str,
    model: &str,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
) -> bool {
    if health.is_empty() {
        return true;
    }
    cooldown_over(health, account_id, now_ms)
        && cooldown_over(health, &model_key(account_id, model), now_ms)
        && cooldown_over(health, &provider_key(provider_id, model), now_ms)
}

pub fn route_reset_instant(
    provider_id: &str,
    account_id: &str,
    model: &str,
    health: &HashMap<String, Cooldown>,
) -> Option<u64> {
    route_cooldown(provider_id, account_id, model, health).map(|c| c.until_ms)
}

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

pub fn step_allows_account(step: &StepPlan, account: &AccountPlan) -> bool {
    match &step.accounts {
        None => true,
        Some(selected) => selected.iter().any(|id| id == &account.id),
    }
}

pub fn step_has_usable_account(
    provider: &ProviderPlan,
    health: &HashMap<String, Cooldown>,
    now_ms: u64,
    step: &StepPlan,
) -> bool {
    step_has_usable_account_if(provider, health, now_ms, step, |_| true)
}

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

pub fn order_steps_with<'a>(
    combo: &'a ComboPlan,
    providers: &'a [ProviderPlan],
    health: &HashMap<String, Cooldown>,
    counter: u64,
    now_ms: u64,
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

fn step_earliest_reset(
    step: &StepPlan,
    providers: &[ProviderPlan],
    health: &HashMap<String, Cooldown>,
) -> u64 {
    let Some(provider) = providers.get(step.provider_index as usize) else {
        return u64::MAX;
    };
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

#[allow(clippy::too_many_arguments)]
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
            let mut x = counter
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .wrapping_add(now_ms);
            x ^= x >> 30;
            x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
            x ^= x >> 27;
            rotate_candidates(&mut candidates, x);
        }
        KeyStrategy::LeastUsed => {
            candidates.sort_by_key(|a| std::cmp::Reverse(a.max_concurrent));
        }
    }

    if let Some(load) = load {
        candidates.sort_by_key(|account| load.get(account.id.as_str()).copied().unwrap_or(0));
    }
    prefer_free_first(&mut candidates, model);
    candidates
}

fn rotate_candidates(accounts: &mut [&AccountPlan], by: u64) {
    if accounts.is_empty() {
        return;
    }
    let shift = (by % accounts.len() as u64) as usize;
    accounts.rotate_left(shift);
}

pub fn account_allows_model(account: &AccountPlan, model: &str) -> bool {
    if account.models_deny.iter().any(|m| eq_model(m, model)) {
        return false;
    }
    if let Some(plan_models) = &account.plan_models {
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

fn billing_pattern_matches(pattern: &str, model: &str) -> bool {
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

fn prefer_free_first(candidates: &mut Vec<&AccountPlan>, model: &str) {
    let paid_known = candidates.iter().any(|a| account_paid_for_model(a, model));
    if !paid_known {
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
fn eq_model(a: &str, b: &str) -> bool {
    fn strip(s: &str) -> &str {
        match s.rsplit_once('/') {
            Some((_, tail)) => tail,
            None => s,
        }
    }
    a.eq_ignore_ascii_case(b) || strip(a).eq_ignore_ascii_case(strip(b))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HedgeDecision {
    Resolved(usize),
    Waiting,
    NoWinner,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Participant {
    pub arrived_at_ms: Option<u64>,
    pub failed: bool,
}

impl Participant {
    pub const PENDING: Self = Self {
        arrived_at_ms: None,
        failed: false,
    };

    pub const fn arrived(ms: u64) -> Self {
        Self {
            arrived_at_ms: Some(ms),
            failed: false,
        }
    }

    pub const FAILED: Self = Self {
        arrived_at_ms: None,
        failed: true,
    };

    pub fn is_resolved(&self) -> bool {
        self.failed || self.arrived_at_ms.is_some()
    }

    pub fn replied_in_window(&self, window_ms: u64) -> bool {
        matches!(self.arrived_at_ms, Some(t) if t <= window_ms)
    }
}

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

pub const COLD_START_COOLDOWN_MS: u64 = 90_000;

pub const REPEATED_SHORT_STATED_WAIT_MS: u64 = 10_000;

pub const RATE_LIMIT_PARK_MS: u64 = 2_000;

pub fn cooldown_until(
    reason: CooldownReason,
    previous_failures: u32,
    retry_after_ms: Option<u64>,
    config: &mr_core::config::QuotaConfig,
) -> u64 {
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

    let stated = config.live_signals_win.then_some(retry_after_ms).flatten();
    let chosen = stated.unwrap_or(base);

    let repeated_short_wait =
        previous_failures > 0 && stated.is_some_and(|ms| ms <= REPEATED_SHORT_STATED_WAIT_MS);
    let growth = match reason {
        CooldownReason::ColdStart => 1,
        _ if stated.is_some() && !repeated_short_wait => 1,
        _ => 1u64 << previous_failures.min(2),
    };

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
