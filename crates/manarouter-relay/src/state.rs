use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use arc_swap::ArcSwap;
use mr_core::config::Config;
use mr_core::dialect::InputModality;
use mr_core::ids::ComboId;
use mr_core::snapshot::{RoutingSnapshot, StepPlan};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::upstream::Upstream;

pub struct RouteTable {
    pub snapshot: RoutingSnapshot,
    rr: Vec<AtomicU64>,
    counter_pos: HashMap<ComboId, usize>,
}

impl RouteTable {
    pub fn new(snapshot: RoutingSnapshot) -> Self {
        let mut keys: Vec<ComboId> = snapshot.combos().iter().map(|c| c.id.clone()).collect();
        for provider in snapshot.providers() {
            keys.extend(provider.steps.iter().map(step_counter_key));
        }
        for combo in snapshot.combos() {
            keys.extend(combo.steps.iter().map(step_counter_key));
        }
        let mut counter_pos = HashMap::with_capacity(keys.len());
        for key in keys {
            let next = counter_pos.len();
            counter_pos.entry(key).or_insert(next);
        }
        let rr = (0..counter_pos.len()).map(|_| AtomicU64::new(0)).collect();
        Self {
            snapshot,
            rr,
            counter_pos,
        }
    }

    pub fn advance_combo_rr(&self, combo: &ComboId) -> u64 {
        self.advance(combo)
    }

    pub fn advance_account_rr(&self, step: &StepPlan) -> u64 {
        self.advance(&step_counter_key(step))
    }

    fn advance(&self, key: &ComboId) -> u64 {
        match self.counter_pos.get(key) {
            Some(&i) => match self.rr.get(i) {
                Some(counter) => counter.fetch_add(1, Ordering::Relaxed),
                None => 0,
            },
            None => 0,
        }
    }

    pub fn combo_count(&self) -> usize {
        self.snapshot.combos().len()
    }
}

fn step_counter_key(step: &StepPlan) -> ComboId {
    ComboId::from_raw(format!("{}#{}", step.provider_id, step.model))
}

#[derive(Debug, Default)]
pub struct AccountInflight {
    counts: std::sync::Mutex<std::collections::HashMap<String, u64>>,
}

impl AccountInflight {
    pub fn snapshot(&self) -> std::collections::HashMap<String, u64> {
        self.counts.lock().expect("not poisoned").clone()
    }

    pub fn begin(&self, account_id: &str) -> InflightLease<'_> {
        let mut counts = self.counts.lock().expect("not poisoned");
        *counts.entry(account_id.to_owned()).or_insert(0) += 1;
        InflightLease {
            inflight: self,
            account_id: account_id.to_owned(),
        }
    }

    fn end(&self, account_id: &str) {
        let mut counts = self.counts.lock().expect("not poisoned");
        if let Some(count) = counts.get_mut(account_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                counts.remove(account_id);
            }
        }
    }
}

#[derive(Debug)]
pub struct InflightLease<'a> {
    inflight: &'a AccountInflight,
    account_id: String,
}

impl Drop for InflightLease<'_> {
    fn drop(&mut self) {
        self.inflight.end(&self.account_id);
    }
}

#[derive(Debug, Clone)]
pub struct KeyEntry {
    pub id: String,
    pub label: String,
    pub hash: [u8; 32],
    pub allow_models: Vec<String>,
    pub allow_routes: Vec<String>,
    pub allow_combos: Vec<String>,
    pub limit_requests: u64,
    pub limits: Arc<mr_core::model::KeyLimits>,
}

impl KeyEntry {
    pub fn from_config(key: &mr_core::model::ClientKey) -> Option<Self> {
        if !key.enabled {
            return None;
        }
        let raw = key.key_hash.trim();
        if raw.len() != 64 {
            tracing::warn!(
                key_id = %key.id,
                "client key hash is not a 64-character SHA-256; the key will not authenticate"
            );
            return None;
        }
        let mut hash = [0u8; 32];
        for (i, byte) in hash.iter_mut().enumerate() {
            let pair = raw.get(i * 2..i * 2 + 2)?;
            *byte = u8::from_str_radix(pair, 16).ok()?;
        }
        Some(Self {
            id: key.id.to_string(),
            label: key.label.clone(),
            hash,
            allow_models: key.allow_models.clone(),
            allow_routes: key.allow_routes.clone(),
            allow_combos: key.allow_combos.clone(),
            limit_requests: key.limit_requests,
            limits: Arc::new(key.limits),
        })
    }

    pub fn permits(&self, model: &str, route: mr_core::dialect::RouteKind) -> bool {
        let model_ok = self.allow_models.is_empty()
            || self
                .allow_models
                .iter()
                .any(|m| m == "*" || m == model || mr_core::model::glob_match(m, model));
        if !model_ok {
            return false;
        }
        self.allow_routes.is_empty()
            || self
                .allow_routes
                .iter()
                .any(|r| r == "*" || r == route.as_str())
    }

    pub fn is_metered(&self) -> bool {
        crate::quota::QuotaManager::is_metered(&self.limits, self.limit_requests)
    }

    pub fn matches(&self, presented_hash: &[u8; 32]) -> bool {
        self.hash.as_slice().ct_eq(presented_hash.as_slice()).into()
    }
}

#[derive(Debug, Default)]
pub struct ModalityFailures {
    failed: Mutex<HashMap<(String, String), u32>>,
}

impl ModalityFailures {
    pub fn learn(&self, provider: &str, model: &str, modality: InputModality) {
        let bit = 1u32 << modality.as_u8();
        *self
            .failed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry((provider.to_owned(), model.to_owned()))
            .or_default() |= bit;
    }

    pub fn failed(&self, provider: &str, model: &str, modality: InputModality) -> bool {
        self.mask(provider, model) & (1 << modality.as_u8()) != 0
    }

    pub fn mask(&self, provider: &str, model: &str) -> u32 {
        self.failed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&(provider.to_owned(), model.to_owned()))
            .copied()
            .unwrap_or(0)
    }
}

pub struct RelayState {
    table: ArcSwap<RouteTable>,
    upstream: Upstream,
    keys: ArcSwap<KeyRing>,
    quota_config: ArcSwap<mr_core::config::QuotaConfig>,
    rate_limit_retry: ArcSwap<mr_core::config::RateLimitRetryConfig>,
    debug_log_messages: std::sync::atomic::AtomicBool,
    modality_failures: ModalityFailures,
    bind_addr: Option<SocketAddr>,
}

impl RelayState {
    pub fn new(config: &Config, snapshot: RoutingSnapshot, upstream: Upstream) -> Self {
        let keys = key_ring(config);
        Self {
            table: ArcSwap::from_pointee(RouteTable::new(snapshot)),
            upstream,
            keys: ArcSwap::from_pointee(keys),
            quota_config: ArcSwap::from_pointee(config.quota.clone()),
            rate_limit_retry: ArcSwap::from_pointee(config.rate_limit_retry.clone()),
            debug_log_messages: std::sync::atomic::AtomicBool::new(config.debug_log_messages),
            modality_failures: ModalityFailures::default(),
            bind_addr: None,
        }
    }

    pub fn with_bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind_addr = Some(addr);
        self
    }

    pub fn quota_config(&self) -> std::sync::Arc<mr_core::config::QuotaConfig> {
        self.quota_config.load_full()
    }

    pub fn rate_limit_retry_config(&self) -> std::sync::Arc<mr_core::config::RateLimitRetryConfig> {
        self.rate_limit_retry.load_full()
    }

    pub fn debug_log_messages(&self) -> bool {
        self.debug_log_messages.load(Ordering::Relaxed)
    }

    pub fn learn_modality_failure(&self, provider: &str, model: &str, modality: InputModality) {
        self.modality_failures.learn(provider, model, modality);
    }

    pub fn modality_failed(&self, provider: &str, model: &str, modality: InputModality) -> bool {
        self.modality_failures.failed(provider, model, modality)
    }

    pub(crate) fn from_disk_snapshot(config: &Config) -> mr_core::error::Result<Self> {
        let path = mr_core::config::snapshot_path();
        let want = config.routing_digest();

        let snapshot = match RoutingSnapshot::load_from(&path) {
            Ok(s) if s.digest() == want => s,
            Ok(stale) => {
                tracing::info!(
                    snapshot = stale.digest(),
                    config = want,
                    "compiled snapshot is stale; recompiling from the configuration"
                );
                Self::recompile(config, &path)?
            }
            Err(e) => {
                tracing::info!(
                    error = %e,
                    path = %path.display(),
                    "no usable compiled snapshot; compiling from the configuration"
                );
                Self::recompile(config, &path)?
            }
        };

        let upstream = Upstream::from_latency(&config.latency).map_err(|e| {
            mr_core::error::Error::InvalidState(format!("could not build the upstream client: {e}"))
        })?;
        Ok(Self::new(config, snapshot, upstream))
    }

    fn recompile(
        config: &Config,
        path: &std::path::Path,
    ) -> mr_core::error::Result<RoutingSnapshot> {
        let fresh = RoutingSnapshot::compile(config)?;
        if let Err(e) = fresh.write_to(path) {
            tracing::warn!(error = %e, "could not persist the compiled snapshot");
        }
        Ok(fresh)
    }

    pub fn table(&self) -> arc_swap::Guard<Arc<RouteTable>> {
        self.table.load()
    }

    pub fn install(&self, snapshot: RoutingSnapshot) {
        self.table.store(Arc::new(RouteTable::new(snapshot)));
    }

    pub fn reload(&self) -> mr_core::error::Result<u64> {
        let config = Config::load_default()?;
        for advisory in config
            .validate()
            .into_iter()
            .filter(|p| mr_core::config::is_advisory(p))
        {
            tracing::warn!(problem = %advisory, "configuration advisory");
        }
        let problems = config.validate_fatal();
        if !problems.is_empty() {
            return Err(mr_core::error::Error::Config(format!(
                "refusing to reload an invalid configuration: {}",
                problems.join("; ")
            )));
        }
        self.reload_guard(&config)?;
        let snapshot = RoutingSnapshot::compile(&config)?;
        let digest = snapshot.digest();
        if let Err(e) = snapshot.write_to(&mr_core::config::snapshot_path()) {
            tracing::warn!(error = %e, "could not persist the recompiled snapshot");
        }
        self.install_reloaded(&config, snapshot);
        Ok(digest)
    }

    fn reload_guard(&self, config: &Config) -> mr_core::error::Result<()> {
        let Some(addr) = self.bind_addr else {
            return Ok(());
        };
        let keys_configured = !config.client_keys.is_empty();
        if !crate::startup::keyless_bind_is_allowed(
            addr,
            keys_configured,
            config.no_key_required,
            config.allow_remote_without_key,
        ) {
            return Err(mr_core::error::Error::Config(format!(
                "refusing to reload a configuration that would leave {addr} serving without client keys"
            )));
        }
        Ok(())
    }

    fn install_reloaded(&self, config: &Config, snapshot: RoutingSnapshot) {
        self.keys.store(Arc::new(key_ring(config)));
        self.quota_config
            .store(std::sync::Arc::new(config.quota.clone()));
        self.rate_limit_retry
            .store(std::sync::Arc::new(config.rate_limit_retry.clone()));
        self.debug_log_messages
            .store(config.debug_log_messages, Ordering::Relaxed);
        self.install(snapshot);
    }

    pub fn upstream(&self) -> &Upstream {
        &self.upstream
    }

    pub fn keys_are_configured(&self) -> bool {
        !self.keys.load().entries.is_empty()
    }

    pub fn key_count(&self) -> usize {
        self.keys.load().entries.len()
    }

    pub fn hash_presented(key: &str) -> [u8; 32] {
        let mut h = Sha256::new();
        h.update(key.as_bytes());
        h.finalize().into()
    }

    pub fn authenticate(&self, presented: Option<&str>) -> AuthOutcome {
        let keys = self.keys.load();
        if keys.entries.is_empty() {
            if keys.declared {
                return match presented {
                    Some(_) => AuthOutcome::Rejected,
                    None => AuthOutcome::Missing,
                };
            }
            return AuthOutcome::Open;
        }
        let Some(key) = presented else {
            return AuthOutcome::Missing;
        };
        let hash = Self::hash_presented(key);
        for entry in &keys.entries {
            if entry.matches(&hash) {
                return AuthOutcome::Ok(entry.clone());
            }
        }
        AuthOutcome::Rejected
    }
}

#[derive(Debug, Clone)]
pub enum AuthOutcome {
    Ok(KeyEntry),
    Open,
    Missing,
    Rejected,
}

impl AuthOutcome {
    pub fn is_allowed(&self) -> bool {
        matches!(self, AuthOutcome::Ok(_) | AuthOutcome::Open)
    }

    pub fn key_id(&self) -> Option<&str> {
        match self {
            AuthOutcome::Ok(k) => Some(&k.id),
            _ => None,
        }
    }
}

struct KeyRing {
    declared: bool,
    entries: Vec<KeyEntry>,
}

fn key_ring(config: &Config) -> KeyRing {
    KeyRing {
        declared: !config.client_keys.is_empty(),
        entries: config
            .client_keys
            .iter()
            .filter_map(KeyEntry::from_config)
            .collect(),
    }
}
