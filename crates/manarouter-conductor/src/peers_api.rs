//! Peer-to-peer config & credential sync, pairing codes, conflict resolution, and lead failover.
//!
//! Designed primarily for Tailscale networks where one peer acts as the **lead** and other
//! peers sync providers, credentials/API keys, combos, aliases, client keys, proxies, people,
//! and shared settings from it.
//!
//! Key guarantees:
//! * **Pairing codes:** new peers join only with a short-lived, single-use code generated in the
//!   lead peer's panel (`POST /api/peers/pairing-code`). The shared cluster bearer token is stored
//!   in each peer's encrypted vault (`system/peer_cluster_token`), never in `config.json`.
//! * **No silent overwrites:** every synced entity is compared with a 3-way merge against the
//!   last-agreed base snapshot in `peer_sync_state`. When both local and remote changed
//!   differently, a durable `peer_conflict` row is recorded for the operator to resolve in the
//!   panel (`keep_local` or `use_remote`).
//! * **Propagation:** local changes on a member peer are pushed to the lead; other members pull
//!   them on their next sync tick.
//! * **Automatic failover:** if the lead stops answering heartbeats for `failover_timeout_secs`,
//!   reachable peers deterministically elect a new lead (lowest `(priority, peer_id)`), bump
//!   `lead_epoch`, and announce it. When the old lead returns, it sees the higher epoch, demotes
//!   to `member`, and syncs from the new lead.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use mr_core::config::{Config, PeerEntry, PeerRole};
use mr_core::model::{Alias, ClientKey, Combo, Provider};
use mr_core::now_millis;
use mr_core::peer::{
    constant_time_eq, elect_lead, generate_cluster_token, generate_pairing_code,
    normalize_pairing_code, payload_digest, three_way_merge, MergeAction, CLUSTER_TOKEN_VAULT_KEY,
    PAIRING_CODE_TTL_SECS,
};
use mr_core::quota::http::QuotaRequest;
use mr_core::store::PeerConflict;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::api::{ApiError, ApiResult};
use crate::state::AppState;

const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Maximum wrong pairing-code attempts before the active code is invalidated.
const MAX_PAIRING_ATTEMPTS: u32 = 5;

/// One active single-use pairing code held in memory on the lead peer (hashed).
#[derive(Debug, Clone)]
struct PendingPairingCode {
    hash: String,
    expires_at: i64,
    attempts: u32,
}

/// Runtime-only peer sync coordinator state (not persisted in `config.json`).
#[derive(Debug, Default)]
struct PeerRuntime {
    pairing_code: Option<PendingPairingCode>,
    last_sync_at: Option<i64>,
    last_lead_ok_at: Option<i64>,
    last_error: Option<String>,
}

fn runtime() -> &'static Arc<RwLock<PeerRuntime>> {
    static RT: OnceLock<Arc<RwLock<PeerRuntime>>> = OnceLock::new();
    RT.get_or_init(|| Arc::new(RwLock::new(PeerRuntime::default())))
}

/// One entity carried in a sync bundle or push payload.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SyncEntity {
    pub entity_type: String,
    pub entity_id: String,
    pub payload: String,
    pub digest: String,
    #[serde(default)]
    pub base_digest: Option<String>,
}

/// Full sync snapshot exchanged between lead and member peers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncBundle {
    pub config_rev: u64,
    pub lead_epoch: u64,
    pub lead_peer_id: String,
    pub lead_url: String,
    pub members: Vec<PeerEntry>,
    pub entities: Vec<SyncEntity>,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        // --- Operator panel routes (session-authenticated by api::guard) ---
        .route("/api/peers/status", get(get_status))
        .route("/api/peers/config", put(put_config))
        .route("/api/peers/pairing-code", post(create_pairing_code))
        .route("/api/peers/join", post(join_cluster))
        .route("/api/peers/sync", post(trigger_sync))
        .route("/api/peers/promote", post(promote_self))
        .route("/api/peers/{id}", delete(remove_peer))
        .route("/api/peers/conflicts", get(list_conflicts))
        .route("/api/peers/conflicts/{id}/resolve", post(resolve_conflict))
        // --- Peer-to-peer RPC routes (bearer token or pairing code auth) ---
        .route("/api/peers/rpc/join", post(rpc_join))
        .route("/api/peers/rpc/heartbeat", post(rpc_heartbeat))
        .route("/api/peers/rpc/bundle", get(rpc_bundle))
        .route("/api/peers/rpc/push", post(rpc_push))
        .route("/api/peers/rpc/promote", post(rpc_promote))
}

// ---------------------------------------------------------------------------
// Helpers: identity, auth, entity extraction & application
// ---------------------------------------------------------------------------

async fn ensure_identity(state: &AppState) -> Result<(String, String, String), String> {
    let mut cfg = state.current_config().await;
    let mut dirty = false;
    let id = match cfg.sync.instance_id.clone() {
        Some(id) if !id.trim().is_empty() => id,
        _ => {
            let id = Uuid::now_v7().to_string();
            cfg.sync.instance_id = Some(id.clone());
            dirty = true;
            id
        }
    };
    let name = match cfg.sync.label.clone() {
        Some(name) if !name.trim().is_empty() => name,
        _ => {
            let host = default_hostname();
            cfg.sync.label = Some(host.clone());
            dirty = true;
            host
        }
    };
    let url = match cfg.sync.advertise_url.clone() {
        Some(u) if !u.trim().is_empty() => normalize_url(&u),
        _ => {
            let host = if cfg.control.host == "0.0.0.0" || cfg.control.host == "::" {
                "127.0.0.1".to_owned()
            } else {
                cfg.control.host.clone()
            };
            format!("http://{host}:{}", state.running_control_port())
        }
    };
    if dirty {
        // Callers do not hold the mutation lock here. Re-read under it and fill only the two
        // identity fields, so a concurrent edit is not overwritten by this stale copy.
        let _mutation = state.mutation_lock.lock().await;
        let mut fresh = state.current_config().await;
        if fresh
            .sync
            .instance_id
            .as_deref()
            .is_none_or(|v| v.trim().is_empty())
        {
            fresh.sync.instance_id = Some(id.clone());
        }
        if fresh
            .sync
            .label
            .as_deref()
            .is_none_or(|v| v.trim().is_empty())
        {
            fresh.sync.label = Some(name.clone());
        }
        let id = fresh.sync.instance_id.clone().unwrap_or(id);
        state
            .commit_locked(fresh)
            .await
            .map_err(|e| format!("could not persist peer identity: {e:?}"))?;
        return Ok((id, name, url));
    }
    Ok((id, name, url))
}

fn default_hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "manarouter-peer".to_owned())
}

fn validate_peer_url(raw: &str) -> Result<String, ApiError> {
    let normalized = normalize_url(raw);
    let parsed: axum::http::Uri = normalized
        .parse()
        .map_err(|_| ApiError::bad("invalid_peer_url", "peer URL is not a valid URL"))?;
    let host = parsed
        .host()
        .ok_or_else(|| ApiError::bad("invalid_peer_url", "peer URL has no host"))?;
    if parsed.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(ApiError::bad(
            "invalid_peer_url",
            "peer URL must not contain credentials",
        ));
    }
    match parsed.scheme_str() {
        Some("https") => Ok(normalized),
        Some("http") => {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            let allowed_plain = if let Ok(ip) = bare.parse::<std::net::IpAddr>() {
                match ip {
                    std::net::IpAddr::V4(v4) => {
                        v4.is_loopback()
                            || (v4.octets()[0] == 100 && (64..=127).contains(&v4.octets()[1]))
                    }
                    std::net::IpAddr::V6(v6) => v6.is_loopback(),
                }
            } else {
                bare.eq_ignore_ascii_case("localhost")
                    || bare.to_ascii_lowercase().ends_with(".ts.net")
            };
            if allowed_plain {
                Ok(normalized)
            } else {
                Err(ApiError::bad(
                    "insecure_peer_url",
                    "peer sync URLs outside loopback/Tailscale must use https://",
                ))
            }
        }
        _ => Err(ApiError::bad(
            "invalid_peer_url",
            "peer URL must use http:// or https://",
        )),
    }
}

fn normalize_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

async fn read_cluster_token(state: &AppState) -> Option<String> {
    let vault = state.vault.lock().await;
    vault.get(CLUSTER_TOKEN_VAULT_KEY).ok().flatten()
}

async fn write_cluster_token(state: &AppState, token: &str) -> Result<(), String> {
    let mut vault = state.vault.lock().await;
    vault
        .put_and_flush(CLUSTER_TOKEN_VAULT_KEY, token)
        .map_err(|e| format!("could not store cluster token in vault: {e}"))
}

async fn verify_peer_bearer(state: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    let Some(expected) = read_cluster_token(state).await else {
        return Err(ApiError::unauthorized("this peer has no cluster token"));
    };
    let supplied = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| {
            v.strip_prefix("Bearer ")
                .or_else(|| v.strip_prefix("bearer "))
        })
        .map(str::trim)
        .unwrap_or("");
    if supplied.is_empty() || !constant_time_eq(supplied, &expected) {
        return Err(ApiError::unauthorized("invalid peer cluster token"));
    }
    Ok(())
}

/// Extract all syncable entities (config items + vault secrets) as canonical JSON strings.
async fn collect_local_entities(state: &AppState) -> BTreeMap<(String, String), SyncEntity> {
    let cfg = state.current_config().await;
    let mut out = BTreeMap::new();

    let mut insert = |entity_type: &str, entity_id: &str, value: &Value| {
        if let Ok(payload) = serde_json::to_string(value) {
            let digest = payload_digest(&payload);
            out.insert(
                (entity_type.to_owned(), entity_id.to_owned()),
                SyncEntity {
                    entity_type: entity_type.to_owned(),
                    entity_id: entity_id.to_owned(),
                    payload,
                    digest,
                    base_digest: None,
                },
            );
        }
    };

    for p in &cfg.providers {
        if let Ok(v) = serde_json::to_value(p) {
            insert("provider", p.id.as_str(), &v);
        }
    }
    for c in &cfg.combos {
        if let Ok(v) = serde_json::to_value(c) {
            insert("combo", c.id.as_str(), &v);
        }
    }
    for a in &cfg.aliases {
        if let Ok(v) = serde_json::to_value(a) {
            insert("alias", &a.from, &v);
        }
    }
    for k in &cfg.client_keys {
        if let Ok(v) = serde_json::to_value(k) {
            insert("client_key", k.id.as_str(), &v);
        }
    }
    if let Ok(v) = serde_json::to_value(&cfg.proxies) {
        insert("settings", "proxies", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.people) {
        insert("settings", "people", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.quota) {
        insert("settings", "quota", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.quota_probe) {
        insert("settings", "quota_probe", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.rate_limit_retry) {
        insert("settings", "rate_limit_retry", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.routing) {
        insert("settings", "routing", &v);
    }
    if let Ok(v) = serde_json::to_value(&cfg.updates) {
        insert("settings", "updates", &v);
    }

    // Vault secrets (provider API keys, OAuth tokens, etc.), excluding the cluster token itself.
    {
        let vault = state.vault.lock().await;
        for id in vault.ids() {
            if id == CLUSTER_TOKEN_VAULT_KEY {
                continue;
            }
            if let Ok(Some(val)) = vault.get(&id) {
                let v = json!({ "value": val });
                insert("secret", &id, &v);
            }
        }
    }

    out
}

/// Apply one accepted entity (`entity_type`, `entity_id`, `payload`) to local config or vault.
async fn apply_entity_locally(
    state: &AppState,
    cfg: &mut Config,
    entity_type: &str,
    entity_id: &str,
    payload: Option<&str>,
) -> Result<bool, String> {
    let mut cfg_changed = false;
    match entity_type {
        "provider" => match payload {
            Some(raw) => {
                let item: Provider = serde_json::from_str(raw)
                    .map_err(|e| format!("invalid provider {entity_id}: {e}"))?;
                if let Some(slot) = cfg.providers.iter_mut().find(|p| p.id == item.id) {
                    *slot = item;
                } else {
                    cfg.providers.push(item);
                }
                cfg_changed = true;
            }
            None => {
                let before = cfg.providers.len();
                cfg.providers.retain(|p| p.id.as_str() != entity_id);
                cfg_changed = cfg.providers.len() != before;
            }
        },
        "combo" => match payload {
            Some(raw) => {
                let item: Combo = serde_json::from_str(raw)
                    .map_err(|e| format!("invalid combo {entity_id}: {e}"))?;
                if let Some(slot) = cfg.combos.iter_mut().find(|c| c.id == item.id) {
                    *slot = item;
                } else {
                    cfg.combos.push(item);
                }
                cfg_changed = true;
            }
            None => {
                let before = cfg.combos.len();
                cfg.combos.retain(|c| c.id.as_str() != entity_id);
                cfg_changed = cfg.combos.len() != before;
            }
        },
        "alias" => match payload {
            Some(raw) => {
                let item: Alias = serde_json::from_str(raw)
                    .map_err(|e| format!("invalid alias {entity_id}: {e}"))?;
                if let Some(slot) = cfg.aliases.iter_mut().find(|a| a.from == item.from) {
                    *slot = item;
                } else {
                    cfg.aliases.push(item);
                }
                cfg_changed = true;
            }
            None => {
                let before = cfg.aliases.len();
                cfg.aliases.retain(|a| a.from != entity_id);
                cfg_changed = cfg.aliases.len() != before;
            }
        },
        "client_key" => match payload {
            Some(raw) => {
                let item: ClientKey = serde_json::from_str(raw)
                    .map_err(|e| format!("invalid client_key {entity_id}: {e}"))?;
                if let Some(slot) = cfg.client_keys.iter_mut().find(|k| k.id == item.id) {
                    *slot = item;
                } else {
                    cfg.client_keys.push(item);
                }
                cfg_changed = true;
            }
            None => {
                let before = cfg.client_keys.len();
                cfg.client_keys.retain(|k| k.id.as_str() != entity_id);
                cfg_changed = cfg.client_keys.len() != before;
            }
        },
        "settings" => {
            if let Some(raw) = payload {
                let val: Value = serde_json::from_str(raw)
                    .map_err(|e| format!("invalid settings {entity_id}: {e}"))?;
                match entity_id {
                    "proxies" => {
                        cfg.proxies = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "people" => {
                        cfg.people = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "quota" => {
                        cfg.quota = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "quota_probe" => {
                        cfg.quota_probe = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "rate_limit_retry" => {
                        cfg.rate_limit_retry =
                            serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "routing" => {
                        cfg.routing = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    "updates" => {
                        cfg.updates = serde_json::from_value(val).map_err(|e| e.to_string())?;
                        cfg_changed = true;
                    }
                    _ => {}
                }
            }
        }
        "secret" if entity_id != CLUSTER_TOKEN_VAULT_KEY => {
            let mut vault = state.vault.lock().await;
            match payload {
                Some(raw) => {
                    let val: Value = serde_json::from_str(raw)
                        .map_err(|e| format!("invalid secret {entity_id}: {e}"))?;
                    if let Some(secret) = val.get("value").and_then(Value::as_str) {
                        vault
                            .put_and_flush(entity_id, secret)
                            .map_err(|e| format!("could not write secret {entity_id}: {e}"))?;
                    }
                }
                None => {
                    vault.delete(entity_id);
                    let _ = vault.flush();
                }
            }
        }
        _ => {}
    }
    Ok(cfg_changed)
}

fn load_base_map(state: &AppState) -> BTreeMap<(String, String), (String, String)> {
    state
        .store
        .all_peer_sync_state()
        .unwrap_or_default()
        .into_iter()
        .map(|(t, id, digest, payload)| ((t, id), (digest, payload)))
        .collect()
}

fn record_base(state: &AppState, entity_type: &str, entity_id: &str, digest: &str, payload: &str) {
    let _ = state
        .store
        .put_peer_sync_state(entity_type, entity_id, digest, payload);
}

/// A conflict as the panel sees it. A `secret` entity's payload is the secret itself, so the
/// panel gets a placeholder (an empty payload still means absent) and the operator picks a side
/// without the value ever leaving the vault.
fn conflict_view(conflict: &PeerConflict) -> Value {
    let mut value = serde_json::to_value(conflict).unwrap_or(Value::Null);
    if conflict.entity_type == "secret" {
        if let Some(object) = value.as_object_mut() {
            for field in ["base_payload", "local_payload", "remote_payload"] {
                let present =
                    matches!(object.get(field), Some(Value::String(text)) if !text.is_empty());
                if present {
                    object.insert(
                        field.to_owned(),
                        Value::String("(secret value hidden)".to_owned()),
                    );
                }
            }
        }
    }
    value
}

fn build_conflict(
    entity_type: &str,
    entity_id: &str,
    base_payload: Option<String>,
    local_payload: String,
    remote_payload: String,
    source_peer: Option<String>,
) -> PeerConflict {
    PeerConflict {
        id: Uuid::now_v7().to_string(),
        entity_type: entity_type.to_owned(),
        entity_id: entity_id.to_owned(),
        base_payload,
        local_payload,
        remote_payload,
        source_peer,
        created_at: now_millis(),
    }
}

/// The priority the cluster knows this peer by (set at join), so a heartbeat does not reset it.
fn own_priority(cfg: &Config, my_id: &str) -> u32 {
    cfg.sync
        .members
        .iter()
        .find(|m| m.id == my_id)
        .map(|m| m.priority)
        .unwrap_or(100)
}

fn upsert_member(members: &mut Vec<PeerEntry>, entry: PeerEntry) {
    if let Some(existing) = members.iter_mut().find(|m| m.id == entry.id) {
        existing.name = entry.name;
        existing.url = entry.url;
        existing.priority = entry.priority;
        existing.last_seen_at = entry.last_seen_at.or(existing.last_seen_at);
        existing.version = entry.version.or_else(|| existing.version.clone());
        existing.config_rev = entry.config_rev.max(existing.config_rev);
    } else {
        members.push(entry);
    }
}

/// Snapshot current local entities into `peer_sync_state` as the initial agreed baseline.
async fn snapshot_baseline(state: &AppState) {
    let entities = collect_local_entities(state).await;
    for ((t, id), entity) in entities {
        record_base(state, &t, &id, &entity.digest, &entity.payload);
    }
}

// ---------------------------------------------------------------------------
// Operator panel handlers
// ---------------------------------------------------------------------------

async fn build_status_json(state: &AppState) -> Value {
    let cfg = state.current_config().await;
    let rt = runtime().read().await;
    let conflicts: Vec<Value> = state
        .store
        .list_peer_conflicts()
        .unwrap_or_default()
        .iter()
        .map(conflict_view)
        .collect();
    let has_token = read_cluster_token(state).await.is_some();
    json!({
        "enabled": cfg.sync.enabled,
        "instance_id": cfg.sync.instance_id,
        "label": cfg.sync.label,
        "advertise_url": cfg.sync.advertise_url,
        "role": cfg.sync.role,
        "lead_peer_id": cfg.sync.lead_peer_id,
        "lead_url": cfg.sync.lead_url,
        "lead_epoch": cfg.sync.lead_epoch,
        "config_rev": cfg.sync.config_rev,
        "sync_interval_secs": cfg.sync.sync_interval_secs,
        "failover_timeout_secs": cfg.sync.failover_timeout_secs,
        "has_cluster_token": has_token,
        "version": CURRENT_VERSION,
        "last_sync_at": rt.last_sync_at,
        "last_lead_ok_at": rt.last_lead_ok_at,
        "last_error": rt.last_error,
        "members": cfg.sync.members,
        "conflict_count": conflicts.len(),
        "conflicts": conflicts,
    })
}

async fn get_status(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    Ok(Json(build_status_json(&state).await))
}

#[derive(Debug, Deserialize)]
struct PeerConfigBody {
    enabled: Option<bool>,
    label: Option<String>,
    advertise_url: Option<String>,
    role: Option<PeerRole>,
    sync_interval_secs: Option<u64>,
    failover_timeout_secs: Option<u64>,
}

async fn put_config(
    State(state): State<AppState>,
    Json(body): Json<PeerConfigBody>,
) -> ApiResult<Json<Value>> {
    let (id, default_name, default_url) =
        ensure_identity(&state).await.map_err(ApiError::internal)?;
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    if let Some(enabled) = body.enabled {
        cfg.sync.enabled = enabled;
    }
    if let Some(label) = body.label {
        let trimmed = label.trim();
        cfg.sync.label = if trimmed.is_empty() {
            Some(default_name.clone())
        } else {
            Some(trimmed.to_owned())
        };
    }
    if let Some(url) = body.advertise_url {
        let trimmed = url.trim();
        cfg.sync.advertise_url = if trimmed.is_empty() {
            None
        } else {
            Some(validate_peer_url(trimmed)?)
        };
    }
    if let Some(secs) = body.sync_interval_secs {
        cfg.sync.sync_interval_secs = secs.max(5);
    }
    if let Some(secs) = body.failover_timeout_secs {
        cfg.sync.failover_timeout_secs = secs.max(15);
    }
    if let Some(role) = body.role {
        cfg.sync.role = role;
        if role == PeerRole::Lead {
            let my_url = cfg
                .sync
                .advertise_url
                .clone()
                .unwrap_or_else(|| default_url.clone());
            let my_name = cfg
                .sync
                .label
                .clone()
                .unwrap_or_else(|| default_name.clone());
            cfg.sync.lead_peer_id = Some(id.clone());
            cfg.sync.lead_url = Some(my_url.clone());
            if cfg.sync.lead_epoch == 0 {
                cfg.sync.lead_epoch = 1;
            }
            if cfg.sync.config_rev == 0 {
                cfg.sync.config_rev = 1;
            }
            upsert_member(
                &mut cfg.sync.members,
                PeerEntry {
                    id,
                    name: my_name,
                    url: my_url,
                    priority: 10,
                    last_seen_at: Some(now_millis()),
                    version: Some(CURRENT_VERSION.to_owned()),
                    config_rev: cfg.sync.config_rev,
                },
            );
            if read_cluster_token(&state).await.is_none() {
                let token = generate_cluster_token();
                write_cluster_token(&state, &token)
                    .await
                    .map_err(ApiError::internal)?;
            }
            snapshot_baseline(&state).await;
        }
    }
    state.commit_locked(cfg).await?;
    Ok(Json(build_status_json(&state).await))
}

async fn create_pairing_code(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let (id, name, url) = ensure_identity(&state).await.map_err(ApiError::internal)?;
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    if cfg.sync.role != PeerRole::Lead {
        return Err(ApiError::bad(
            "not_lead",
            "only the lead peer can generate a pairing code",
        ));
    }
    if !cfg.sync.enabled {
        cfg.sync.enabled = true;
    }
    cfg.sync.lead_peer_id = Some(id.clone());
    cfg.sync.lead_url = Some(url.clone());
    if cfg.sync.lead_epoch == 0 {
        cfg.sync.lead_epoch = 1;
    }
    if cfg.sync.config_rev == 0 {
        cfg.sync.config_rev = 1;
    }
    upsert_member(
        &mut cfg.sync.members,
        PeerEntry {
            id: id.clone(),
            name,
            url: url.clone(),
            priority: 10,
            last_seen_at: Some(now_millis()),
            version: Some(CURRENT_VERSION.to_owned()),
            config_rev: cfg.sync.config_rev,
        },
    );
    state.commit_locked(cfg).await?;
    if read_cluster_token(&state).await.is_none() {
        let token = generate_cluster_token();
        write_cluster_token(&state, &token)
            .await
            .map_err(ApiError::internal)?;
    }

    let code = generate_pairing_code();
    let normalized = normalize_pairing_code(&code);
    let hash = payload_digest(&normalized);
    let expires_at = now_millis() + PAIRING_CODE_TTL_SECS * 1000;
    {
        let mut rt = runtime().write().await;
        rt.pairing_code = Some(PendingPairingCode {
            hash,
            expires_at,
            attempts: 0,
        });
    }
    Ok(Json(json!({
        "code": code,
        "expires_at": expires_at,
        "lead_peer_id": id,
        "lead_url": url,
    })))
}

#[derive(Debug, Deserialize)]
struct JoinBody {
    lead_url: String,
    code: String,
    name: Option<String>,
    advertise_url: Option<String>,
    priority: Option<u32>,
}

async fn join_cluster(
    State(state): State<AppState>,
    Json(body): Json<JoinBody>,
) -> ApiResult<Json<Value>> {
    let lead_url = validate_peer_url(&body.lead_url)?;
    if body.code.trim().is_empty() {
        return Err(ApiError::bad(
            "invalid_join",
            "lead_url and pairing code are required",
        ));
    }
    let (my_id, default_name, default_url) =
        ensure_identity(&state).await.map_err(ApiError::internal)?;
    let my_name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or(default_name);
    let my_url = body
        .advertise_url
        .as_deref()
        .map(normalize_url)
        .filter(|s| !s.is_empty())
        .unwrap_or(default_url);
    // The lead validates this URL too, but only after it has consumed the single-use pairing code.
    let my_url = validate_peer_url(&my_url)?;
    let priority = body.priority.unwrap_or(100);

    let http = crate::quota_api::shared_http().map_err(|e| ApiError::internal(e.to_string()))?;
    let req_body = serde_json::to_vec(&json!({
        "code": body.code,
        "peer": {
            "id": my_id,
            "name": my_name,
            "url": my_url,
            "priority": priority,
            "version": CURRENT_VERSION,
        }
    }))
    .map_err(|e| ApiError::internal(e.to_string()))?;
    let req = QuotaRequest::post_json(format!("{lead_url}/api/peers/rpc/join"), req_body)
        .timeout(Duration::from_secs(20));
    let resp = http
        .request(req)
        .await
        .map_err(|e| ApiError::bad("lead_unreachable", format!("could not reach lead: {e}")))?;
    if !resp.is_success() {
        return Err(ApiError::bad(
            "join_rejected",
            format!(
                "lead rejected join (HTTP {}): {}",
                resp.status,
                resp.body_str()
            ),
        ));
    }
    let data: Value = resp
        .json()
        .map_err(|e| ApiError::internal(format!("invalid join response: {e}")))?;
    let cluster_token = data
        .get("cluster_token")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::internal("lead response missing cluster_token"))?;
    write_cluster_token(&state, cluster_token)
        .await
        .map_err(ApiError::internal)?;

    let bundle: SyncBundle = serde_json::from_value(
        data.get("bundle")
            .cloned()
            .ok_or_else(|| ApiError::internal("lead response missing bundle"))?,
    )
    .map_err(|e| ApiError::internal(format!("invalid sync bundle: {e}")))?;

    {
        let _mutation = state.mutation_lock.lock().await;
        let mut cfg = state.current_config().await;
        cfg.sync.enabled = true;
        cfg.sync.label = Some(my_name);
        cfg.sync.advertise_url = Some(my_url);
        cfg.sync.role = PeerRole::Member;
        cfg.sync.lead_peer_id = Some(bundle.lead_peer_id.clone());
        cfg.sync.lead_url = Some(lead_url);
        cfg.sync.lead_epoch = bundle.lead_epoch;
        cfg.sync.config_rev = bundle.config_rev;
        cfg.sync.members = bundle.members.clone();
        state.commit_locked(cfg).await?;
    }

    // Apply initial bundle using 3-way merge so pre-existing local entries aren't silently clobbered.
    let (_applied, conflicts) = merge_bundle_into_local(&state, &bundle, true)
        .await
        .map_err(ApiError::internal)?;
    {
        let mut rt = runtime().write().await;
        let now = now_millis();
        rt.last_sync_at = Some(now);
        rt.last_lead_ok_at = Some(now);
        rt.last_error = None;
    }
    let mut status = build_status_json(&state).await;
    status["join_conflicts"] = json!(conflicts);
    Ok(Json(status))
}

async fn trigger_sync(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    match sync_once(&state).await {
        Ok(summary) => {
            let mut status = build_status_json(&state).await;
            status["sync_summary"] = summary;
            Ok(Json(status))
        }
        Err(err) => {
            let mut rt = runtime().write().await;
            rt.last_error = Some(err.clone());
            Err(ApiError::bad("sync_failed", err))
        }
    }
}

async fn promote_self(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    promote_local_to_lead(&state)
        .await
        .map_err(ApiError::internal)?;
    Ok(Json(build_status_json(&state).await))
}

async fn remove_peer(
    State(state): State<AppState>,
    Path(peer_id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    let before = cfg.sync.members.len();
    cfg.sync.members.retain(|m| m.id != peer_id);
    if cfg.sync.members.len() == before {
        return Err(ApiError::not_found(format!("no peer with id {peer_id}")));
    }
    state.commit_locked(cfg).await?;
    Ok(Json(build_status_json(&state).await))
}

async fn list_conflicts(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let conflicts = state
        .store
        .list_peer_conflicts()
        .map_err(|e| ApiError::internal(format!("could not list peer conflicts: {e}")))?;
    let conflicts: Vec<Value> = conflicts.iter().map(conflict_view).collect();
    Ok(Json(json!({ "conflicts": conflicts })))
}

#[derive(Debug, Deserialize)]
struct ResolveConflictBody {
    choice: String,
}

async fn resolve_conflict(
    State(state): State<AppState>,
    Path(conflict_id): Path<String>,
    Json(body): Json<ResolveConflictBody>,
) -> ApiResult<Json<Value>> {
    let conflict = state
        .store
        .get_peer_conflict(&conflict_id)
        .map_err(|e| ApiError::internal(e.to_string()))?
        .ok_or_else(|| ApiError::not_found(format!("no conflict with id {conflict_id}")))?;
    let chosen_payload = match body.choice.as_str() {
        "keep_local" => conflict.local_payload.clone(),
        "use_remote" => conflict.remote_payload.clone(),
        other => {
            return Err(ApiError::bad(
                "invalid_choice",
                format!("choice must be keep_local or use_remote (got {other})"),
            ))
        }
    };
    let payload_opt = if chosen_payload.is_empty() {
        None
    } else {
        Some(chosen_payload.as_str())
    };
    let mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    let changed = apply_entity_locally(
        &state,
        &mut cfg,
        &conflict.entity_type,
        &conflict.entity_id,
        payload_opt,
    )
    .await
    .map_err(ApiError::internal)?;
    if changed {
        cfg.sync.config_rev = cfg.sync.config_rev.saturating_add(1);
        state.commit_locked(cfg.clone()).await?;
    }
    let chosen_digest = payload_digest(&chosen_payload);
    record_base(
        &state,
        &conflict.entity_type,
        &conflict.entity_id,
        &chosen_digest,
        &chosen_payload,
    );
    let _ = state.store.delete_peer_conflict(&conflict_id);
    // The network push below must not run under the mutation lock.
    drop(mutation);

    // If we are a member and chose keep_local, propagate the decision back to the lead.
    if cfg.sync.role == PeerRole::Member && body.choice == "keep_local" {
        if let (Some(lead_url), Some(token)) =
            (cfg.sync.lead_url.clone(), read_cluster_token(&state).await)
        {
            let remote_digest = payload_digest(&conflict.remote_payload);
            let push_entity = SyncEntity {
                entity_type: conflict.entity_type.clone(),
                entity_id: conflict.entity_id.clone(),
                payload: chosen_payload,
                digest: chosen_digest,
                base_digest: Some(remote_digest),
            };
            let _ = push_entities_to_lead(&lead_url, &token, &[push_entity], &cfg).await;
        }
    }

    Ok(Json(build_status_json(&state).await))
}

// ---------------------------------------------------------------------------
// Peer-to-peer RPC handlers (authenticated with pairing code or cluster token)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct RpcJoinBody {
    code: String,
    peer: PeerEntry,
}

async fn rpc_join(
    State(state): State<AppState>,
    Json(body): Json<RpcJoinBody>,
) -> ApiResult<Json<Value>> {
    let supplied_hash = payload_digest(&normalize_pairing_code(&body.code));
    let now = now_millis();
    let failed = {
        let mut rt = runtime().write().await;
        let Some(pending) = rt.pairing_code.as_mut() else {
            return Err(ApiError::unauthorized("invalid or expired pairing code"));
        };
        if pending.expires_at < now {
            rt.pairing_code = None;
            true
        } else if !constant_time_eq(&pending.hash, &supplied_hash) {
            pending.attempts = pending.attempts.saturating_add(1);
            if pending.attempts >= MAX_PAIRING_ATTEMPTS {
                rt.pairing_code = None;
            }
            true
        } else {
            // Single-use: consume immediately.
            rt.pairing_code = None;
            false
        }
    };
    if failed {
        tokio::time::sleep(Duration::from_millis(250)).await;
        return Err(ApiError::unauthorized("invalid or expired pairing code"));
    }

    let (lead_id, lead_name, lead_url) =
        ensure_identity(&state).await.map_err(ApiError::internal)?;
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    if cfg.sync.role != PeerRole::Lead {
        return Err(ApiError::bad(
            "not_lead",
            "this peer is no longer the cluster lead",
        ));
    }
    let mut joining = body.peer;
    joining.url = validate_peer_url(&joining.url)?;
    joining.last_seen_at = Some(now);
    upsert_member(&mut cfg.sync.members, joining);
    upsert_member(
        &mut cfg.sync.members,
        PeerEntry {
            id: lead_id.clone(),
            name: lead_name,
            url: lead_url.clone(),
            priority: 10,
            last_seen_at: Some(now),
            version: Some(CURRENT_VERSION.to_owned()),
            config_rev: cfg.sync.config_rev,
        },
    );
    state.commit_locked(cfg).await?;

    let token = match read_cluster_token(&state).await {
        Some(t) => t,
        None => {
            let t = generate_cluster_token();
            write_cluster_token(&state, &t)
                .await
                .map_err(ApiError::internal)?;
            t
        }
    };
    let bundle = build_bundle(&state).await;
    Ok(Json(json!({
        "cluster_token": token,
        "bundle": bundle,
    })))
}

#[derive(Debug, Deserialize)]
struct RpcHeartbeatBody {
    peer_id: String,
    name: String,
    url: String,
    priority: Option<u32>,
    version: Option<String>,
    config_rev: Option<u64>,
    lead_epoch: Option<u64>,
}

async fn rpc_heartbeat(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RpcHeartbeatBody>,
) -> ApiResult<Json<Value>> {
    verify_peer_bearer(&state, &headers).await?;
    // The lead later sends the cluster token to this URL, so it gets the same check a join does.
    let member_url = validate_peer_url(&body.url)?;
    let (my_id, my_name, my_url) = ensure_identity(&state).await.map_err(ApiError::internal)?;
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    upsert_member(
        &mut cfg.sync.members,
        PeerEntry {
            id: body.peer_id,
            name: body.name,
            url: member_url,
            priority: body.priority.unwrap_or(100),
            last_seen_at: Some(now_millis()),
            version: body.version,
            config_rev: body.config_rev.unwrap_or(0),
        },
    );
    // Do not overwrite higher epoch from caller here; promote RPC handles epoch transitions.
    let _ = body.lead_epoch;
    let role = cfg.sync.role;
    let lead_peer_id = cfg
        .sync
        .lead_peer_id
        .clone()
        .unwrap_or_else(|| my_id.clone());
    let lead_url = cfg.sync.lead_url.clone().unwrap_or_else(|| my_url.clone());
    let lead_epoch = cfg.sync.lead_epoch;
    let config_rev = cfg.sync.config_rev;
    let members = cfg.sync.members.clone();
    state.commit_locked(cfg).await?;

    Ok(Json(json!({
        "peer_id": my_id,
        "name": my_name,
        "url": my_url,
        "role": role,
        "lead_peer_id": lead_peer_id,
        "lead_url": lead_url,
        "lead_epoch": lead_epoch,
        "config_rev": config_rev,
        "version": CURRENT_VERSION,
        "members": members,
    })))
}

#[derive(Deserialize, Default)]
struct BundleQuery {
    #[serde(default)]
    metadata: bool,
}

async fn rpc_bundle(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<BundleQuery>,
) -> ApiResult<Response> {
    verify_peer_bearer(&state, &headers).await?;
    if query.metadata {
        let cfg = state.current_config().await;
        return Ok(Json(json!({
            "peer_id": cfg.sync.instance_id,
            "role": cfg.sync.role,
            "lead_peer_id": cfg.sync.lead_peer_id,
            "lead_epoch": cfg.sync.lead_epoch,
        }))
        .into_response());
    }
    Ok(Json(build_bundle(&state).await).into_response())
}

#[derive(Debug, Deserialize)]
struct RpcPushBody {
    source_peer: Option<String>,
    entities: Vec<SyncEntity>,
}

async fn rpc_push(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RpcPushBody>,
) -> (StatusCode, Json<Value>) {
    if let Err(_err) = verify_peer_bearer(&state, &headers).await {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "invalid peer cluster token" })),
        );
    }
    let _mutation = state.mutation_lock.lock().await;
    let local_map = collect_local_entities(&state).await;
    let mut cfg = state.current_config().await;
    let mut accepted = Vec::new();
    let mut conflicts = Vec::new();
    let mut cfg_changed = false;

    for incoming in body.entities {
        let key = (incoming.entity_type.clone(), incoming.entity_id.clone());
        let local_payload = local_map.get(&key).map(|e| e.payload.as_str());
        let local_digest = local_map.get(&key).map(|e| e.digest.as_str());
        let base_digest = incoming.base_digest.as_deref();
        let incoming_payload = if incoming.payload.is_empty() {
            None
        } else {
            Some(incoming.payload.as_str())
        };
        let action = three_way_merge(base_digest, local_digest, Some(incoming.digest.as_str()));
        match action {
            MergeAction::Unchanged => {
                accepted.push(format!("{}:{}", incoming.entity_type, incoming.entity_id));
            }
            MergeAction::TakeRemote => {
                match apply_entity_locally(
                    &state,
                    &mut cfg,
                    &incoming.entity_type,
                    &incoming.entity_id,
                    incoming_payload,
                )
                .await
                {
                    Ok(changed) => {
                        cfg_changed |= changed;
                        record_base(
                            &state,
                            &incoming.entity_type,
                            &incoming.entity_id,
                            &incoming.digest,
                            &incoming.payload,
                        );
                        accepted.push(format!("{}:{}", incoming.entity_type, incoming.entity_id));
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "peer push apply failed");
                    }
                }
            }
            MergeAction::PushLocal | MergeAction::Conflict => {
                // Both sides diverged: never silently overwrite. Record conflict on the lead.
                let conflict = build_conflict(
                    &incoming.entity_type,
                    &incoming.entity_id,
                    incoming.base_digest.clone(),
                    local_payload.unwrap_or("").to_owned(),
                    incoming.payload.clone(),
                    body.source_peer.clone(),
                );
                let _ = state.store.put_peer_conflict(&conflict);
                conflicts.push(conflict);
            }
        }
    }

    if cfg_changed {
        cfg.sync.config_rev = cfg.sync.config_rev.saturating_add(1);
        let _ = state.commit_locked(cfg.clone()).await;
    }

    let status = if conflicts.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::CONFLICT
    };
    (
        status,
        Json(json!({
            "accepted": accepted,
            "conflicts": conflicts,
            "config_rev": cfg.sync.config_rev,
        })),
    )
}

#[derive(Debug, Deserialize)]
struct RpcPromoteBody {
    new_lead_id: String,
    new_lead_url: String,
    lead_epoch: u64,
}

async fn rpc_promote(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<RpcPromoteBody>,
) -> ApiResult<Json<Value>> {
    verify_peer_bearer(&state, &headers).await?;
    let new_lead_url = validate_peer_url(&body.new_lead_url)?;
    let _mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    if body.lead_epoch > cfg.sync.lead_epoch {
        cfg.sync.role = if cfg.sync.instance_id.as_deref() == Some(body.new_lead_id.as_str()) {
            PeerRole::Lead
        } else {
            PeerRole::Member
        };
        cfg.sync.lead_peer_id = Some(body.new_lead_id);
        cfg.sync.lead_url = Some(new_lead_url);
        cfg.sync.lead_epoch = body.lead_epoch;
        state.commit_locked(cfg.clone()).await?;
        let mut rt = runtime().write().await;
        rt.last_lead_ok_at = Some(now_millis());
    }
    Ok(Json(json!({
        "lead_epoch": cfg.sync.lead_epoch,
        "role": cfg.sync.role,
        "lead_peer_id": cfg.sync.lead_peer_id,
    })))
}

async fn build_bundle(state: &AppState) -> SyncBundle {
    let cfg = state.current_config().await;
    let entities = collect_local_entities(state).await.into_values().collect();
    SyncBundle {
        config_rev: cfg.sync.config_rev,
        lead_epoch: cfg.sync.lead_epoch,
        lead_peer_id: cfg.sync.lead_peer_id.unwrap_or_default(),
        lead_url: cfg.sync.lead_url.unwrap_or_default(),
        members: cfg.sync.members,
        entities,
    }
}

// ---------------------------------------------------------------------------
// 3-way merge, push, and failover logic
// ---------------------------------------------------------------------------

async fn merge_bundle_into_local(
    state: &AppState,
    bundle: &SyncBundle,
    is_initial_join: bool,
) -> Result<(usize, usize), String> {
    // Held from the first read of the configuration to its commit; released before the push.
    let mutation = state.mutation_lock.lock().await;
    let local_map = collect_local_entities(state).await;
    let base_map = load_base_map(state);
    let remote_map: BTreeMap<(String, String), &SyncEntity> = bundle
        .entities
        .iter()
        .map(|e| ((e.entity_type.clone(), e.entity_id.clone()), e))
        .collect();

    let mut all_keys: BTreeSet<(String, String)> = BTreeSet::new();
    all_keys.extend(local_map.keys().cloned());
    all_keys.extend(remote_map.keys().cloned());
    all_keys.extend(base_map.keys().cloned());

    let mut cfg = state.current_config().await;
    let mut cfg_changed = false;
    let mut applied = 0usize;
    let mut conflicts = 0usize;
    let mut to_push = Vec::new();

    for key in all_keys {
        let base_entry = base_map.get(&key);
        let base_digest = base_entry.map(|(d, _)| d.as_str());
        let base_payload = base_entry.map(|(_, p)| p.clone());
        let local_entity = local_map.get(&key);
        let remote_entity = remote_map.get(&key).copied();

        let action = three_way_merge(
            base_digest,
            local_entity.map(|e| e.digest.as_str()),
            remote_entity.map(|e| e.digest.as_str()),
        );

        match action {
            MergeAction::Unchanged => {
                if let Some(l) = local_entity {
                    record_base(state, &key.0, &key.1, &l.digest, &l.payload);
                }
            }
            MergeAction::TakeRemote => {
                let payload = remote_entity.map(|e| e.payload.as_str());
                let changed =
                    apply_entity_locally(state, &mut cfg, &key.0, &key.1, payload).await?;
                cfg_changed |= changed;
                if let Some(r) = remote_entity {
                    record_base(state, &key.0, &key.1, &r.digest, &r.payload);
                } else {
                    record_base(state, &key.0, &key.1, "", "");
                }
                applied += 1;
            }
            MergeAction::PushLocal => {
                if is_initial_join {
                    // Nothing to push before join completes; keep local untouched.
                    continue;
                }
                if let Some(l) = local_entity {
                    let mut entity = l.clone();
                    entity.base_digest = base_digest.map(str::to_owned);
                    to_push.push(entity);
                }
            }
            MergeAction::Conflict => {
                // On initial join, if the only difference is an empty local default vs lead settings,
                // take remote cleanly; otherwise record an explicit conflict for the operator.
                let is_empty_settings_default = is_initial_join
                    && key.0 == "settings"
                    && matches!(local_entity.map(|e| e.payload.as_str()), Some("[]"));
                if is_empty_settings_default {
                    if let Some(r) = remote_entity {
                        let changed = apply_entity_locally(
                            state,
                            &mut cfg,
                            &key.0,
                            &key.1,
                            Some(r.payload.as_str()),
                        )
                        .await?;
                        cfg_changed |= changed;
                        record_base(state, &key.0, &key.1, &r.digest, &r.payload);
                        applied += 1;
                    }
                } else {
                    let conflict = build_conflict(
                        &key.0,
                        &key.1,
                        base_payload,
                        local_entity.map(|e| e.payload.clone()).unwrap_or_default(),
                        remote_entity.map(|e| e.payload.clone()).unwrap_or_default(),
                        Some(bundle.lead_peer_id.clone()),
                    );
                    let _ = state.store.put_peer_conflict(&conflict);
                    conflicts += 1;
                }
            }
        }
    }

    if cfg_changed {
        cfg.sync.config_rev = cfg.sync.config_rev.max(bundle.config_rev);
        state
            .commit_locked(cfg.clone())
            .await
            .map_err(|e| format!("could not commit merged config: {e:?}"))?;
    }
    drop(mutation);

    if !to_push.is_empty() {
        if let (Some(lead_url), Some(token)) =
            (cfg.sync.lead_url.clone(), read_cluster_token(state).await)
        {
            match push_entities_to_lead(&lead_url, &token, &to_push, &cfg).await {
                Ok(resp) => {
                    if let Some(accepted) = resp.get("accepted").and_then(Value::as_array) {
                        for item in accepted.iter().filter_map(Value::as_str) {
                            if let Some((t, id)) = item.split_once(':') {
                                if let Some(sent) = to_push
                                    .iter()
                                    .find(|e| e.entity_type == t && e.entity_id == id)
                                {
                                    record_base(state, t, id, &sent.digest, &sent.payload);
                                }
                            }
                        }
                    }
                    if let Some(pushed_conflicts) = resp.get("conflicts").and_then(Value::as_array)
                    {
                        for c in pushed_conflicts {
                            if let Ok(parsed) = serde_json::from_value::<PeerConflict>(c.clone()) {
                                let _ = state.store.put_peer_conflict(&parsed);
                                conflicts += 1;
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "could not push local updates to lead");
                }
            }
        }
    }

    Ok((applied, conflicts))
}

async fn push_entities_to_lead(
    lead_url: &str,
    token: &str,
    entities: &[SyncEntity],
    cfg: &Config,
) -> Result<Value, String> {
    let http = crate::quota_api::shared_http().map_err(|e| e.to_string())?;
    let payload = serde_json::to_vec(&json!({
        "source_peer": cfg.sync.instance_id,
        "entities": entities,
    }))
    .map_err(|e| e.to_string())?;
    let req = QuotaRequest::post_json(
        format!("{}/api/peers/rpc/push", normalize_url(lead_url)),
        payload,
    )
    .bearer(token)
    .timeout(Duration::from_secs(20));
    let resp = http.request(req).await.map_err(|e| e.to_string())?;
    resp.json().map_err(|e| e.to_string())
}

#[derive(Debug, Deserialize)]
struct PeerMetadata {
    peer_id: String,
    role: PeerRole,
    lead_peer_id: Option<String>,
    lead_epoch: u64,
}

// Only a directly contacted, known lead can nominate itself. For concurrent promotions
// at the same epoch, the election order makes the choice deterministic when peers reconnect.
fn accept_lead_observation(
    cfg: &mut Config,
    contacted: &PeerEntry,
    observed: &PeerMetadata,
) -> bool {
    if !cfg.sync.enabled
        || cfg.sync.role != PeerRole::Lead
        || observed.role != PeerRole::Lead
        || observed.peer_id != contacted.id
        || observed.lead_peer_id.as_deref() != Some(contacted.id.as_str())
        || cfg.sync.instance_id.as_deref() == Some(contacted.id.as_str())
    {
        return false;
    }
    let Some(known) = cfg.sync.members.iter().find(|m| m.id == contacted.id) else {
        return false;
    };
    let Ok(url) = validate_peer_url(&known.url) else {
        return false;
    };
    if validate_peer_url(&contacted.url).ok().as_deref() != Some(url.as_str()) {
        return false;
    }
    let Some(my_id) = cfg.sync.instance_id.as_deref() else {
        return false;
    };
    let wins_tie = (known.priority, known.id.as_str()) < (own_priority(cfg, my_id), my_id);
    if observed.lead_epoch < cfg.sync.lead_epoch
        || (observed.lead_epoch == cfg.sync.lead_epoch && !wins_tie)
    {
        return false;
    }
    cfg.sync.role = PeerRole::Member;
    cfg.sync.lead_peer_id = Some(known.id.clone());
    cfg.sync.lead_url = Some(url);
    cfg.sync.lead_epoch = observed.lead_epoch;
    true
}

async fn reconcile_lead(state: &AppState, snapshot: &Config) -> Result<(), String> {
    let Some(token) = read_cluster_token(state).await else {
        return Ok(());
    };
    let http = crate::quota_api::shared_http().map_err(|e| e.to_string())?;
    for member in &snapshot.sync.members {
        if snapshot.sync.instance_id.as_deref() == Some(member.id.as_str()) {
            continue;
        }
        let Ok(url) = validate_peer_url(&member.url) else {
            continue;
        };
        let req = QuotaRequest::get(format!("{url}/api/peers/rpc/bundle?metadata=true"))
            .bearer(&token)
            .timeout(Duration::from_secs(4));
        let Ok(response) = http.request(req).await else {
            continue;
        };
        if !response.is_success() {
            continue;
        }
        let Ok(observed) = serde_json::from_slice::<PeerMetadata>(&response.body) else {
            continue;
        };
        let _mutation = state.mutation_lock.lock().await;
        let mut current = state.current_config().await;
        if accept_lead_observation(&mut current, member, &observed) {
            state
                .commit_locked(current)
                .await
                .map_err(|e| format!("could not commit lead recovery: {e:?}"))?;
            runtime().write().await.last_lead_ok_at = Some(now_millis());
            break;
        }
    }
    Ok(())
}

async fn sync_once(state: &AppState) -> Result<Value, String> {
    let (my_id, my_name, my_url) = ensure_identity(state).await?;
    let cfg = state.current_config().await;
    if !cfg.sync.enabled {
        return Ok(json!({ "status": "disabled" }));
    }
    if cfg.sync.role == PeerRole::Lead {
        reconcile_lead(state, &cfg).await?;
        let mut rt = runtime().write().await;
        rt.last_sync_at = Some(now_millis());
        rt.last_error = None;
        return Ok(json!({ "status": "lead", "config_rev": cfg.sync.config_rev }));
    }
    let Some(lead_url) = cfg.sync.lead_url.clone() else {
        return Err("no lead_url configured".to_owned());
    };
    let Some(token) = read_cluster_token(state).await else {
        return Err("no cluster token stored in vault".to_owned());
    };

    let http = crate::quota_api::shared_http().map_err(|e| e.to_string())?;
    // 1. Heartbeat to lead
    let hb_body = serde_json::to_vec(&json!({
        "peer_id": my_id,
        "name": my_name,
        "url": my_url,
        "priority": own_priority(&cfg, &my_id),
        "version": CURRENT_VERSION,
        "config_rev": cfg.sync.config_rev,
        "lead_epoch": cfg.sync.lead_epoch,
    }))
    .map_err(|e| e.to_string())?;
    let hb_req = QuotaRequest::post_json(
        format!("{}/api/peers/rpc/heartbeat", normalize_url(&lead_url)),
        hb_body,
    )
    .bearer(&token)
    .timeout(Duration::from_secs(10));
    let hb_resp = http.request(hb_req).await.map_err(|e| e.to_string())?;
    if !hb_resp.is_success() {
        return Err(format!("lead heartbeat returned HTTP {}", hb_resp.status));
    }
    let hb: Value = hb_resp.json().map_err(|e| e.to_string())?;
    {
        let mut rt = runtime().write().await;
        rt.last_lead_ok_at = Some(now_millis());
        rt.last_error = None;
    }

    // A redirect is only useful for a known peer and must still be newer when committed.
    let remote_epoch = hb.get("lead_epoch").and_then(Value::as_u64).unwrap_or(0);
    if let (Some(new_id), Some(new_url)) = (
        hb.get("lead_peer_id").and_then(Value::as_str),
        hb.get("lead_url").and_then(Value::as_str),
    ) {
        if let Ok(new_url) = validate_peer_url(new_url) {
            let _mutation = state.mutation_lock.lock().await;
            let mut next = state.current_config().await;
            if next.sync.enabled
                && next.sync.role == PeerRole::Member
                && next.sync.lead_url.as_deref() == Some(lead_url.as_str())
                && remote_epoch > next.sync.lead_epoch
                && next.sync.members.iter().any(|m| {
                    m.id == new_id
                        && validate_peer_url(&m.url).ok().as_deref() == Some(new_url.as_str())
                })
            {
                next.sync.lead_peer_id = Some(new_id.to_owned());
                next.sync.lead_url = Some(new_url);
                next.sync.lead_epoch = remote_epoch;
                state
                    .commit_locked(next)
                    .await
                    .map_err(|e| format!("could not commit lead redirect: {e:?}"))?;
                // Never merge a bundle from the former lead after accepting a redirect.
                return Ok(json!({ "status": "redirected" }));
            }
        }
    }

    if remote_epoch > cfg.sync.lead_epoch {
        return Err("lead reported a newer epoch without a usable known lead".to_owned());
    }

    // 2. Fetch bundle and 3-way merge
    let bundle_req =
        QuotaRequest::get(format!("{}/api/peers/rpc/bundle", normalize_url(&lead_url)))
            .bearer(&token)
            .timeout(Duration::from_secs(20));
    let bundle_resp = http.request(bundle_req).await.map_err(|e| e.to_string())?;
    if !bundle_resp.is_success() {
        return Err(format!("lead bundle returned HTTP {}", bundle_resp.status));
    }
    let bundle: SyncBundle = serde_json::from_slice(&bundle_resp.body)
        .map_err(|e| format!("invalid bundle JSON: {e}"))?;

    let (applied, conflicts) = merge_bundle_into_local(state, &bundle, false).await?;
    {
        let _mutation = state.mutation_lock.lock().await;
        let mut next = state.current_config().await;
        next.sync.members = bundle.members;
        next.sync.lead_epoch = next.sync.lead_epoch.max(bundle.lead_epoch);
        let _ = state.commit_locked(next).await;
    }
    {
        let mut rt = runtime().write().await;
        rt.last_sync_at = Some(now_millis());
        rt.last_error = None;
    }
    Ok(json!({
        "status": "synced",
        "applied": applied,
        "conflicts": conflicts,
        "config_rev": bundle.config_rev,
    }))
}

async fn promote_local_to_lead(state: &AppState) -> Result<(), String> {
    let (my_id, my_name, my_url) = ensure_identity(state).await?;
    let mutation = state.mutation_lock.lock().await;
    let mut cfg = state.current_config().await;
    cfg.sync.role = PeerRole::Lead;
    cfg.sync.lead_peer_id = Some(my_id.clone());
    cfg.sync.lead_url = Some(my_url.clone());
    cfg.sync.lead_epoch = cfg.sync.lead_epoch.saturating_add(1);
    upsert_member(
        &mut cfg.sync.members,
        PeerEntry {
            id: my_id.clone(),
            name: my_name,
            url: my_url.clone(),
            priority: 10,
            last_seen_at: Some(now_millis()),
            version: Some(CURRENT_VERSION.to_owned()),
            config_rev: cfg.sync.config_rev,
        },
    );
    let new_epoch = cfg.sync.lead_epoch;
    let members = cfg.sync.members.clone();
    state
        .commit_locked(cfg)
        .await
        .map_err(|e| format!("could not commit lead promotion: {e:?}"))?;
    drop(mutation);
    {
        let mut rt = runtime().write().await;
        rt.last_lead_ok_at = Some(now_millis());
        rt.last_error = None;
    }

    if let Some(token) = read_cluster_token(state).await {
        if let Ok(http) = crate::quota_api::shared_http() {
            for member in members {
                if member.id == my_id {
                    continue;
                }
                let payload = serde_json::to_vec(&json!({
                    "new_lead_id": my_id,
                    "new_lead_url": my_url,
                    "lead_epoch": new_epoch,
                }))
                .unwrap_or_default();
                let req = QuotaRequest::post_json(
                    format!("{}/api/peers/rpc/promote", normalize_url(&member.url)),
                    payload,
                )
                .bearer(&token)
                .timeout(Duration::from_secs(5));
                let _ = http.request(req).await;
            }
        }
    }
    tracing::info!(lead_id = %my_id, epoch = new_epoch, "promoted self to cluster lead");
    Ok(())
}

async fn maybe_failover(state: &AppState) {
    let cfg = state.current_config().await;
    if !cfg.sync.enabled || cfg.sync.role == PeerRole::Lead {
        return;
    }
    let now = now_millis();
    let last_ok = {
        let rt = runtime().read().await;
        rt.last_lead_ok_at
    };
    let Some(last_ok) = last_ok else {
        // Record initial timestamp on first boot so we don't fail over immediately on startup.
        runtime().write().await.last_lead_ok_at = Some(now);
        return;
    };
    let timeout_ms = (cfg.sync.failover_timeout_secs.max(15) as i64) * 1000;
    if now - last_ok < timeout_ms {
        return;
    }

    let Some(my_id) = cfg.sync.instance_id.clone() else {
        return;
    };
    let mut candidates: Vec<(u32, String)> = vec![(own_priority(&cfg, &my_id), my_id.clone())];
    if let Some(token) = read_cluster_token(state).await {
        if let Ok(http) = crate::quota_api::shared_http() {
            for m in &cfg.sync.members {
                if m.id == my_id || Some(m.id.as_str()) == cfg.sync.lead_peer_id.as_deref() {
                    continue;
                }
                let req =
                    QuotaRequest::get(format!("{}/api/peers/rpc/bundle", normalize_url(&m.url)))
                        .bearer(&token)
                        .timeout(Duration::from_secs(4));
                if let Ok(resp) = http.request(req).await {
                    if resp.is_success() {
                        candidates.push((m.priority, m.id.clone()));
                    }
                }
            }
        }
    }
    let refs: Vec<(u32, &str)> = candidates.iter().map(|(p, id)| (*p, id.as_str())).collect();
    if elect_lead(&refs).as_deref() == Some(my_id.as_str()) {
        if let Err(e) = promote_local_to_lead(state).await {
            tracing::warn!(error = %e, "lead failover promotion failed");
        }
    }
}

/// Spawn the background peer sync and lead-failover loop.
pub fn spawn_peer_sync(state: AppState) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(5)).await;
        loop {
            let cfg = state.current_config().await;
            if cfg.sync.enabled {
                if let Err(err) = sync_once(&state).await {
                    {
                        let mut rt = runtime().write().await;
                        rt.last_error = Some(err.clone());
                    }
                    tracing::debug!(error = %err, "peer sync cycle failed");
                    if cfg.sync.role == PeerRole::Member {
                        maybe_failover(&state).await;
                    }
                }
            }
            let wait = Duration::from_secs(cfg.sync.sync_interval_secs.max(5));
            tokio::time::sleep(wait).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recovery_fixture() -> (Config, PeerEntry, PeerMetadata) {
        let mut cfg = Config::default();
        cfg.sync.enabled = true;
        cfg.sync.instance_id = Some("old".into());
        cfg.sync.role = PeerRole::Lead;
        cfg.sync.lead_peer_id = Some("old".into());
        cfg.sync.lead_epoch = 2;
        let old = PeerEntry {
            id: "old".into(),
            url: "http://127.0.0.1:1001".into(),
            priority: 20,
            ..Default::default()
        };
        let peer = PeerEntry {
            id: "new".into(),
            url: "http://127.0.0.1:1002".into(),
            priority: 10,
            ..Default::default()
        };
        cfg.sync.members = vec![old, peer.clone()];
        let observed = PeerMetadata {
            peer_id: "new".into(),
            role: PeerRole::Lead,
            lead_peer_id: Some("new".into()),
            lead_epoch: 3,
        };
        (cfg, peer, observed)
    }

    #[test]
    fn returning_lead_accepts_only_current_known_direct_lead_observations() {
        let (mut cfg, peer, mut observed) = recovery_fixture();
        observed.peer_id = "other".into();
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
        observed.peer_id = peer.id.clone();
        observed.role = PeerRole::Member;
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
        observed.role = PeerRole::Lead;
        observed.lead_peer_id = Some("other".into());
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
        observed.lead_peer_id = Some(peer.id.clone());
        let mut changed = peer.clone();
        changed.url = "http://127.0.0.1:1003".into();
        assert!(!accept_lead_observation(&mut cfg, &changed, &observed));
        cfg.sync.lead_epoch = 4; // Another promotion completed while the request was in flight.
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
        cfg.sync.lead_epoch = 2;
        assert!(accept_lead_observation(&mut cfg, &peer, &observed));
        assert_eq!(cfg.sync.role, PeerRole::Member);
        assert_eq!(cfg.sync.lead_peer_id.as_deref(), Some("new"));
        assert_eq!(cfg.sync.lead_url.as_deref(), Some(peer.url.as_str()));
        assert_eq!(cfg.sync.lead_epoch, 3);
    }

    #[test]
    fn concurrent_equal_epoch_leads_use_known_election_order() {
        let (mut cfg, peer, mut observed) = recovery_fixture();
        observed.lead_epoch = 2;
        assert!(accept_lead_observation(&mut cfg, &peer, &observed));
        let (mut cfg, peer, mut observed) = recovery_fixture();
        observed.lead_epoch = 2;
        cfg.sync.members[0].priority = 5;
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
        cfg.sync.members.retain(|m| m.id != peer.id);
        observed.lead_epoch = 3;
        assert!(!accept_lead_observation(&mut cfg, &peer, &observed));
    }

    #[tokio::test]
    async fn lead_sync_recovers_through_authenticated_metadata_route() {
        use crate::auth::PanelAuth;
        use crate::state::{ServeDirs, StateFiles};

        fn state(dir: &tempfile::TempDir, cfg: Config) -> AppState {
            let path = dir.path();
            AppState::new(
                cfg,
                StateFiles {
                    config_path: path.join("config.json"),
                    snapshot_path: path.join("snapshot"),
                    database_path: path.join("state.sqlite"),
                    dirs: ServeDirs::default(),
                },
                PanelAuth::resolve("127.0.0.1", None, false).unwrap(),
                0,
                0,
            )
            .unwrap()
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let peer_url = format!("http://{}", listener.local_addr().unwrap());
        let (mut old_cfg, mut peer, _) = recovery_fixture();
        peer.url = peer_url.clone();
        old_cfg.sync.members[1] = peer;
        old_cfg.sync.advertise_url = Some("http://127.0.0.1:1001".into());
        old_cfg.sync.label = Some("old".into());
        let mut new_cfg = old_cfg.clone();
        new_cfg.sync.instance_id = Some("new".into());
        new_cfg.sync.lead_peer_id = Some("new".into());
        new_cfg.sync.lead_url = Some(peer_url.clone());
        new_cfg.sync.lead_epoch = 3;
        let old_dir = tempfile::tempdir().unwrap();
        let new_dir = tempfile::tempdir().unwrap();
        let old = state(&old_dir, old_cfg);
        let new = state(&new_dir, new_cfg);
        write_cluster_token(&old, "synthetic-cluster-token")
            .await
            .unwrap();
        write_cluster_token(&new, "synthetic-cluster-token")
            .await
            .unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, crate::api::router(new))
                .await
                .unwrap();
        });
        let http = crate::quota_api::shared_http().unwrap();
        let metadata_url = format!("{peer_url}/api/peers/rpc/bundle?metadata=true");
        let unauthorized = http
            .request(QuotaRequest::get(metadata_url.clone()))
            .await
            .unwrap();
        assert_eq!(unauthorized.status, 401);
        let response = http
            .request(QuotaRequest::get(metadata_url).bearer("synthetic-cluster-token"))
            .await
            .unwrap();
        assert!(response.is_success());
        let metadata = response.json().unwrap();
        assert_eq!(metadata["peer_id"], "new");
        assert!(metadata.get("entities").is_none());
        sync_once(&old).await.unwrap();
        let recovered = old.current_config().await;
        assert_eq!(recovered.sync.role, PeerRole::Member);
        assert_eq!(recovered.sync.lead_peer_id.as_deref(), Some("new"));
        assert_eq!(recovered.sync.lead_url.as_deref(), Some(peer_url.as_str()));
        assert_eq!(recovered.sync.lead_epoch, 3);
        let persisted: Config =
            serde_json::from_slice(&std::fs::read(old_dir.path().join("config.json")).unwrap())
                .unwrap();
        assert_eq!(persisted.sync.lead_epoch, 3);
        assert_eq!(persisted.sync.role, PeerRole::Member);
        server.abort();
    }

    #[test]
    fn secret_conflicts_never_carry_the_secret_to_the_panel() {
        let conflict = build_conflict(
            "secret",
            "provider/p/account/a",
            Some(r#"{"value":"old-secret"}"#.to_owned()),
            r#"{"value":"local-secret"}"#.to_owned(),
            String::new(),
            None,
        );
        let view = conflict_view(&conflict).to_string();
        assert!(!view.contains("old-secret") && !view.contains("local-secret"));
        // An empty payload still means "absent on that side".
        assert_eq!(conflict_view(&conflict)["remote_payload"], "");

        let other = build_conflict(
            "alias",
            "a",
            None,
            "{\"from\":\"a\"}".into(),
            "x".into(),
            None,
        );
        assert_eq!(conflict_view(&other)["local_payload"], "{\"from\":\"a\"}");
    }
}
