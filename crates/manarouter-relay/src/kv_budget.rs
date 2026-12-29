use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::Bytes;
use http_body::{Body, Frame};
use mr_core::store::{GpuUsageRecord, Store};

#[derive(Debug)]
pub struct KvBudgetLease {
    pool: Arc<AdmissionPool>,
    key: String,
    request_id: String,
    billing: Option<GpuBilling>,
    settled: bool,
}

#[derive(Debug, Clone)]
pub struct GpuBilling {
    pub store: Arc<Store>,
    pub provider_id: String,
    pub model: String,
    pub price_per_second: Option<f64>,
    pub account_id: Option<String>,
    pub started: Instant,
}

impl KvBudgetLease {
    pub fn mark_success(&mut self) {
        self.settled = true;
    }
}

impl Drop for KvBudgetLease {
    fn drop(&mut self) {
        if self.settled {
            if let Some(billing) = self.billing.take() {
                let duration_ms =
                    billing.started.elapsed().as_millis().min(u64::MAX as u128) as u64;
                let gpu_seconds = duration_ms as f64 / 1000.0;
                let record = GpuUsageRecord {
                    usage_id: self.request_id.clone(),
                    provider_id: billing.provider_id.clone(),
                    model: billing.model.clone(),
                    duration_ms,
                    gpu_seconds,
                    cost_usd: billing.price_per_second.map(|price| price * gpu_seconds),
                    account_id: billing.account_id.clone(),
                    created_at: mr_core::ids::Millis::now(),
                };
                if let Err(error) = billing.store.record_gpu_usage(&record) {
                    tracing::warn!(request_id = %self.request_id, error = %error, "could not record self-hosted GPU usage");
                }
            }
        }
        self.pool.release(&self.key, &self.request_id);
    }
}

pub struct BudgetedBody<B> {
    inner: B,
    _lease: KvBudgetLease,
}

impl<B> BudgetedBody<B> {
    pub fn new(inner: B, lease: KvBudgetLease) -> Self {
        Self {
            inner,
            _lease: lease,
        }
    }
}

impl<B> Body for BudgetedBody<B>
where
    B: Body<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KvBudgetDenial {
    ContextExceeded,
    PoolTooSmall,
    PoolFull,
    ConcurrencyFull,
}

#[derive(Debug, Clone, Copy)]
pub struct KvBudgetLimits {
    pub pool_tokens: Option<u64>,
    pub max_context: Option<u64>,
    pub max_concurrent: Option<u32>,
}

#[derive(Debug, Default)]
pub struct AdmissionPool {
    reservations: Mutex<std::collections::HashMap<String, Vec<KvReservation>>>,
}

#[derive(Debug, Clone)]
struct KvReservation {
    request_id: String,
    tokens: u64,
}

impl AdmissionPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reserve(
        self: &Arc<Self>,
        key: String,
        request_id: String,
        estimated_tokens: u64,
        limits: KvBudgetLimits,
        billing: Option<GpuBilling>,
    ) -> Result<KvBudgetLease, KvBudgetDenial> {
        let mut reservations = self
            .reservations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let booked = reservations.get(&key);
        let count = booked.map_or(0, Vec::len) as u32;
        let tokens: u64 = booked.map_or(0, |list| {
            list.iter().fold(0u64, |total, reservation| {
                total.saturating_add(reservation.tokens)
            })
        });

        if let Some(max_context) = limits.max_context {
            if estimated_tokens > max_context {
                return Err(KvBudgetDenial::ContextExceeded);
            }
        }
        if let Some(pool_tokens) = limits.pool_tokens {
            if estimated_tokens > pool_tokens {
                return Err(KvBudgetDenial::PoolTooSmall);
            }
            if tokens.saturating_add(estimated_tokens) > pool_tokens {
                return Err(KvBudgetDenial::PoolFull);
            }
        }
        if let Some(max_concurrent) = limits.max_concurrent {
            if count >= max_concurrent {
                return Err(KvBudgetDenial::ConcurrencyFull);
            }
        }

        reservations
            .entry(key.clone())
            .or_default()
            .push(KvReservation {
                request_id: request_id.clone(),
                tokens: estimated_tokens,
            });
        Ok(KvBudgetLease {
            pool: Arc::clone(self),
            key,
            request_id,
            billing,
            settled: false,
        })
    }

    fn release(&self, key: &str, request_id: &str) {
        let mut reservations = self
            .reservations
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let empty = if let Some(list) = reservations.get_mut(key) {
            list.retain(|reservation| reservation.request_id != request_id);
            list.is_empty()
        } else {
            false
        };
        if empty {
            reservations.remove(key);
        }
    }

    pub fn count(&self, key: &str) -> usize {
        self.reservations
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(key)
            .map_or(0, Vec::len)
    }
}
