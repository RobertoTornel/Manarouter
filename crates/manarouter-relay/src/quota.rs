use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use mr_core::ids::Millis;
use mr_core::model::KeyLimits;
use mr_core::store::{KeyUsageRecord, Store};

use crate::usage_tap::{GenerationUsage, UsageSink};

const RATE_1S_MS: i64 = 1_000;
const RATE_1M_MS: i64 = 60 * 1_000;
const RATE_1D_MS: i64 = 24 * 60 * 60 * 1_000;
const SESSION_5H_MS: i64 = 5 * 60 * 60 * 1000;
const WEEKLY_1W_MS: i64 = 7 * 24 * 60 * 60 * 1000;
const MONTHLY_30D_MS: i64 = 30 * 24 * 60 * 60 * 1000;

const MAX_RATE_BUCKETS: usize = 16_384;

pub const CHARS_PER_TOKEN: u64 = mr_core::usage::CHARS_PER_TOKEN;

#[derive(Debug, Clone)]
struct Reservation {
    request_id: String,
    reserved_prompt_tokens: u64,
}

#[derive(Debug, Default)]
struct InFlight {
    by_key: HashMap<String, Vec<Reservation>>,
    rate_windows: HashMap<String, VecDeque<i64>>,
}

impl InFlight {
    fn check_rate_limits(
        &mut self,
        bucket_key: &str,
        limits: &KeyLimits,
        now_ms: i64,
    ) -> Result<(), Denial> {
        if !limits.has_rate_limits() {
            return Ok(());
        }
        let max_span = if limits.rpw > 0 {
            WEEKLY_1W_MS
        } else if limits.rpd > 0 {
            RATE_1D_MS
        } else if limits.rpm > 0 {
            RATE_1M_MS
        } else {
            RATE_1S_MS
        };
        if let Some(stamps) = self.rate_windows.get_mut(bucket_key) {
            let cutoff = now_ms.saturating_sub(max_span);
            while stamps.front().is_some_and(|&ts| ts <= cutoff) {
                stamps.pop_front();
            }
            for (cap, span_ms, label) in [
                (limits.rps, RATE_1S_MS, "per-second"),
                (limits.rpm, RATE_1M_MS, "per-minute"),
                (limits.rpd, RATE_1D_MS, "daily"),
                (limits.rpw, WEEKLY_1W_MS, "weekly"),
            ] {
                if cap == 0 {
                    continue;
                }
                let window_start = now_ms.saturating_sub(span_ms);
                let mut count = 0u64;
                let mut oldest_in_window: Option<i64> = None;
                for &ts in stamps.iter().rev() {
                    if ts > window_start {
                        count += 1;
                        oldest_in_window = Some(ts);
                    } else {
                        break;
                    }
                }
                if count >= cap {
                    let wait_ms = oldest_in_window
                        .map(|ts| ts.saturating_add(span_ms).saturating_sub(now_ms).max(1) as u64)
                        .unwrap_or(span_ms as u64);
                    let scope = if limits.per_ip { " (per IP)" } else { "" };
                    return Err(Denial {
                        reason: DenialReason::Requests,
                        message: format!(
                            "this key has reached its {label} rate limit of {cap} request(s){scope}"
                        ),
                        retry_after_ms: Some(wait_ms),
                    });
                }
            }
            if stamps.is_empty() {
                self.rate_windows.remove(bucket_key);
            }
        }
        Ok(())
    }

    fn record_rate_hit(&mut self, bucket_key: &str, limits: &KeyLimits, now_ms: i64) {
        if !limits.has_rate_limits() {
            return;
        }
        if !self.rate_windows.contains_key(bucket_key)
            && self.rate_windows.len() >= MAX_RATE_BUCKETS
        {
            let stale_cutoff = now_ms.saturating_sub(WEEKLY_1W_MS);
            self.rate_windows
                .retain(|_, v| v.back().is_some_and(|&ts| ts > stale_cutoff));
            if self.rate_windows.len() >= MAX_RATE_BUCKETS {
                if let Some(oldest_key) = self
                    .rate_windows
                    .iter()
                    .min_by_key(|(_, v)| v.back().copied().unwrap_or(i64::MIN))
                    .map(|(k, _)| k.clone())
                {
                    self.rate_windows.remove(&oldest_key);
                }
            }
        }
        self.rate_windows
            .entry(bucket_key.to_owned())
            .or_default()
            .push_back(now_ms);
    }
    fn release(&mut self, request_id: &str) {
        let mut emptied = None;
        for (key, reservations) in self.by_key.iter_mut() {
            if let Some(at) = reservations.iter().position(|r| r.request_id == request_id) {
                reservations.remove(at);
                if reservations.is_empty() {
                    emptied = Some(key.clone());
                }
                break;
            }
        }
        if let Some(key) = emptied {
            self.by_key.remove(&key);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenialReason {
    Requests,
    Tokens,
    LedgerUnavailable,
    KvBudgetExceeded,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Denial {
    pub reason: DenialReason,
    pub message: String,
    pub retry_after_ms: Option<u64>,
}

#[derive(Debug)]
pub enum Admission {
    Unmetered,
    Allowed(Arc<QuotaTicket>),
    Denied(Denial),
}

#[derive(Debug)]
pub struct QuotaManager {
    store: Arc<Store>,
    in_flight: Mutex<InFlight>,
}

impl QuotaManager {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store,
            in_flight: Mutex::new(InFlight::default()),
        }
    }

    pub fn is_metered(limits: &KeyLimits, flat_requests: u64) -> bool {
        flat_requests > 0 || !limits.is_empty()
    }

    pub fn observe(
        self: &Arc<Self>,
        key_id: &str,
        request_id: &str,
        now: Millis,
        request_bytes: Option<u64>,
    ) -> Arc<QuotaTicket> {
        Arc::new(QuotaTicket {
            manager: Arc::clone(self),
            key_id: key_id.to_owned(),
            request_id: request_id.to_owned(),
            occurred_at: now,
            token_budgeted: false,
            usage: Arc::new(Mutex::new(None)),
            request_bytes,
            response_bytes: Mutex::new(None),
            settled: AtomicBool::new(false),
        })
    }

    pub fn admit(
        self: &Arc<Self>,
        key_id: &str,
        limits: &KeyLimits,
        flat_requests: u64,
        request_id: &str,
        prompt: impl Into<PromptSize>,
        now: Millis,
    ) -> Admission {
        self.admit_with_ip(key_id, limits, flat_requests, request_id, prompt, now, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn admit_with_ip(
        self: &Arc<Self>,
        key_id: &str,
        limits: &KeyLimits,
        flat_requests: u64,
        request_id: &str,
        prompt: impl Into<PromptSize>,
        now: Millis,
        client_ip: Option<IpAddr>,
    ) -> Admission {
        let prompt = prompt.into();
        if !Self::is_metered(limits, flat_requests) {
            return Admission::Unmetered;
        }

        let mut in_flight = match self.in_flight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };

        let rate_bucket = if limits.per_ip {
            match client_ip {
                Some(ip) => format!("{key_id}\0{ip}"),
                None => key_id.to_owned(),
            }
        } else {
            key_id.to_owned()
        };
        if let Err(denial) = in_flight.check_rate_limits(&rate_bucket, limits, now.as_millis()) {
            return Admission::Denied(denial);
        }

        let (reserved_requests, reserved_tokens): (u64, u64) = match in_flight.by_key.get(key_id) {
            Some(reservations) => (
                reservations.len() as u64,
                reservations.iter().map(|r| r.reserved_prompt_tokens).sum(),
            ),
            None => (0, 0),
        };

        if flat_requests > 0 {
            let total = match self.store.key_window_usage(key_id, Millis(0)) {
                Ok(total) => total,
                Err(e) => return ledger_unavailable(e),
            };
            if total.requests + reserved_requests >= flat_requests {
                return Admission::Denied(Denial {
                    reason: DenialReason::Requests,
                    message: format!(
                        "this key has used its request budget of {flat_requests} request(s)"
                    ),
                    retry_after_ms: None,
                });
            }
        }

        for (limit, span_ms, name) in [
            (limits.session_5h, SESSION_5H_MS, "five-hour"),
            (limits.weekly_1w, WEEKLY_1W_MS, "weekly"),
            (limits.monthly_30d, MONTHLY_30D_MS, "monthly"),
        ] {
            let Some(limit) = limit else { continue };
            if limit.is_inert() {
                continue;
            }
            let since = Millis(now.as_millis().saturating_sub(span_ms));
            let used = match self.store.key_window_usage(key_id, since) {
                Ok(used) => used,
                Err(e) => return ledger_unavailable(e),
            };
            let requests = used.requests.saturating_add(reserved_requests);
            let tokens = used
                .prompt_tokens
                .saturating_add(used.completion_tokens)
                .saturating_add(reserved_tokens);
            if limit.requests > 0 && requests >= limit.requests {
                return Admission::Denied(Denial {
                    reason: DenialReason::Requests,
                    message: format!(
                        "this key has used its {name} budget of {} request(s)",
                        limit.requests
                    ),
                    retry_after_ms: Some(span_ms as u64),
                });
            }
            if limit.tokens > 0 && tokens >= limit.tokens {
                return Admission::Denied(Denial {
                    reason: DenialReason::Tokens,
                    message: format!(
                        "this key has used its {name} budget of {} token(s)",
                        limit.tokens
                    ),
                    retry_after_ms: Some(span_ms as u64),
                });
            }
        }

        in_flight.record_rate_hit(&rate_bucket, limits, now.as_millis());
        in_flight
            .by_key
            .entry(key_id.to_owned())
            .or_default()
            .push(Reservation {
                request_id: request_id.to_owned(),
                reserved_prompt_tokens: prompt.tokens,
            });

        Admission::Allowed(Arc::new(QuotaTicket {
            manager: Arc::clone(self),
            key_id: key_id.to_owned(),
            request_id: request_id.to_owned(),
            occurred_at: now,
            token_budgeted: [limits.session_5h, limits.weekly_1w, limits.monthly_30d]
                .into_iter()
                .flatten()
                .any(|limit| limit.tokens > 0),
            usage: Arc::new(Mutex::new(None)),
            request_bytes: prompt.bytes,
            response_bytes: Mutex::new(None),
            settled: AtomicBool::new(false),
        }))
    }

    fn settle(
        &self,
        key_id: &str,
        request_id: &str,
        usage: Option<GenerationUsage>,
        occurred_at: Millis,
        request_bytes: Option<u64>,
        response_bytes: Option<u64>,
    ) {
        let mut record = KeyUsageRecord::new(key_id, occurred_at);
        if let Some(observed) = usage {
            let usage = observed.usage;
            record.prompt_tokens = usage.input_tokens;
            record.completion_tokens = usage.output_tokens;
            record.cached_tokens = usage.cache_read_tokens;
            record.cache_write_tokens = usage.cache_write_tokens;
            record.generation_ms = observed.generation_ms;
        }
        record.request_bytes = request_bytes;
        record.response_bytes = response_bytes;
        if let Err(e) = self.store.record_key_usage(&record) {
            tracing::warn!(
                key_id,
                request_id,
                error = %e,
                "could not write the key usage row; the ledger is one request short"
            );
        }
        let mut in_flight = match self.in_flight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        in_flight.release(request_id);
    }
}

fn ledger_unavailable(error: impl std::fmt::Display) -> Admission {
    tracing::warn!(error = %error, "the key usage ledger could not be read");
    Admission::Denied(Denial {
        reason: DenialReason::LedgerUnavailable,
        message: "the quota ledger is unavailable, so this request cannot be admitted".to_owned(),
        retry_after_ms: Some(1_000),
    })
}

#[derive(Debug)]
pub struct QuotaTicket {
    manager: Arc<QuotaManager>,
    key_id: String,
    request_id: String,
    occurred_at: Millis,
    token_budgeted: bool,
    usage: Arc<Mutex<Option<GenerationUsage>>>,
    request_bytes: Option<u64>,
    response_bytes: Mutex<Option<u64>>,
    settled: AtomicBool,
}

impl QuotaTicket {
    pub(crate) fn is_token_budgeted(&self) -> bool {
        self.token_budgeted
    }
}

impl Drop for QuotaTicket {
    fn drop(&mut self) {
        if self.settled.swap(true, Ordering::SeqCst) {
            return;
        }
        let usage = self.usage.lock().ok().and_then(|slot| *slot);
        let response_bytes = self.response_bytes.lock().ok().and_then(|slot| *slot);
        self.manager.settle(
            &self.key_id,
            &self.request_id,
            usage,
            self.occurred_at,
            self.request_bytes,
            response_bytes,
        );
    }
}

impl UsageSink for Arc<QuotaTicket> {
    fn publish(&self, bytes: u64, usage: GenerationUsage) {
        if let Ok(mut slot) = self.response_bytes.lock() {
            *slot = Some(bytes);
        }
        if !usage.is_empty() {
            if let Ok(mut slot) = self.usage.lock() {
                *slot = Some(usage);
            }
        }
    }
}

pub fn estimate_prompt_tokens(body_bytes: usize) -> PromptEstimate {
    PromptEstimate {
        tokens: mr_core::usage::estimate_tokens_from_bytes(body_bytes as u64),
        bytes: body_bytes as u64,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptEstimate {
    pub tokens: u64,
    pub bytes: u64,
}

impl serde::Serialize for PromptEstimate {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.tokens)
    }
}

impl From<PromptEstimate> for u64 {
    fn from(estimate: PromptEstimate) -> Self {
        estimate.tokens
    }
}

impl PartialEq<u64> for PromptEstimate {
    fn eq(&self, other: &u64) -> bool {
        self.tokens == *other
    }
}

impl PartialEq<PromptEstimate> for u64 {
    fn eq(&self, other: &PromptEstimate) -> bool {
        *self == other.tokens
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PromptSize {
    pub tokens: u64,
    pub bytes: Option<u64>,
}

impl From<u64> for PromptSize {
    fn from(tokens: u64) -> Self {
        Self {
            tokens,
            bytes: None,
        }
    }
}

impl From<PromptEstimate> for PromptSize {
    fn from(estimate: PromptEstimate) -> Self {
        Self {
            tokens: estimate.tokens,
            bytes: Some(estimate.bytes),
        }
    }
}
