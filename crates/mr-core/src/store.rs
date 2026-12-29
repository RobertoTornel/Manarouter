use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::config::restrict_directory;
use crate::dialect::AccountState;
use crate::error::{Error, Result};
use crate::ids::{new_id, AccountId, Millis, OAuthCredentialId, Revision};
use crate::secret::looks_like_a_credential;
use crate::SCHEMA_VERSION;

const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

const MIGRATIONS: &[&str] = &[
    MIGRATION_V1,
    MIGRATION_V2,
    MIGRATION_V3,
    MIGRATION_V4,
    MIGRATION_V5,
    MIGRATION_V6,
    MIGRATION_V7,
    MIGRATION_V8,
    MIGRATION_V9,
    MIGRATION_V10,
];

const MIGRATION_V1: &str = r#"
CREATE TABLE IF NOT EXISTS account_health (
    account_id           TEXT PRIMARY KEY,
    state                TEXT NOT NULL,
    reset_at             INTEGER,
    consecutive_failures INTEGER NOT NULL DEFAULT 0,
    last_failure_kind    TEXT,
    last_failure_reason  TEXT,
    created_at           INTEGER NOT NULL,
    updated_at           INTEGER NOT NULL,
    revision             INTEGER NOT NULL DEFAULT 1,
    deleted_at           INTEGER
);

CREATE TABLE IF NOT EXISTS usage (
    id                TEXT PRIMARY KEY,
    account_id        TEXT NOT NULL,
    model             TEXT NOT NULL,
    prompt_tokens     INTEGER,
    completion_tokens INTEGER,
    duration_ms       INTEGER NOT NULL,
    winner_step       INTEGER,
    loser_steps       TEXT NOT NULL DEFAULT '[]',
    occurred_at       INTEGER NOT NULL,
    created_at        INTEGER NOT NULL,
    updated_at        INTEGER NOT NULL,
    revision          INTEGER NOT NULL DEFAULT 1,
    deleted_at        INTEGER
);

CREATE INDEX IF NOT EXISTS usage_by_time ON usage(occurred_at);
CREATE INDEX IF NOT EXISTS usage_by_account ON usage(account_id, occurred_at);
CREATE INDEX IF NOT EXISTS usage_by_model ON usage(model, occurred_at);

CREATE TABLE IF NOT EXISTS oauth_credential (
    id          TEXT PRIMARY KEY,
    platform    TEXT NOT NULL,
    vault_ref   TEXT NOT NULL,
    label       TEXT NOT NULL DEFAULT '',
    scopes      TEXT NOT NULL DEFAULT '[]',
    expires_at  INTEGER,
    single_use  INTEGER NOT NULL DEFAULT 0,
    consumed_at INTEGER,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    revision    INTEGER NOT NULL DEFAULT 1,
    deleted_at  INTEGER
);

CREATE INDEX IF NOT EXISTS oauth_by_platform ON oauth_credential(platform);

-- WITHOUT ROWID: the log is only ever read back through its primary key, so the B-tree key *is*
-- the row and the append path does not pay for a second indirection.
CREATE TABLE IF NOT EXISTS oplog (
    entity       TEXT NOT NULL,
    id           TEXT NOT NULL,
    revision     INTEGER NOT NULL,
    op           TEXT NOT NULL,
    updated_at   INTEGER NOT NULL,
    payload_hash TEXT NOT NULL,
    synced_at    INTEGER,
    PRIMARY KEY (entity, id, revision)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS oplog_pending ON oplog(synced_at);
"#;

const MIGRATION_V2: &str = r#"
CREATE TABLE IF NOT EXISTS key_usage (
    id                TEXT PRIMARY KEY,
    client_key_id     TEXT NOT NULL,
    prompt_tokens     INTEGER,
    completion_tokens INTEGER,
    occurred_at       INTEGER NOT NULL,
    created_at        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS key_usage_by_key_time ON key_usage(client_key_id, occurred_at);

CREATE TABLE IF NOT EXISTS provider_quota_state (
    provider_id TEXT NOT NULL,
    account_id  TEXT NOT NULL,
    fetched_at  INTEGER NOT NULL,
    source      TEXT NOT NULL,
    payload     TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (provider_id, account_id)
);
"#;

const MIGRATION_V3: &str = r#"
CREATE TABLE IF NOT EXISTS usage_tokens (
    usage_id           TEXT PRIMARY KEY,
    cached_tokens      INTEGER,
    cache_write_tokens INTEGER,
    generation_ms      INTEGER,
    created_at         INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS usage_tokens_by_usage ON usage_tokens(usage_id);
"#;

const MIGRATION_V4: &str = r#"
CREATE TABLE IF NOT EXISTS key_usage_bytes (
    usage_id       TEXT PRIMARY KEY,
    request_bytes  INTEGER,
    response_bytes INTEGER,
    created_at     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS key_usage_bytes_by_usage ON key_usage_bytes(usage_id);
"#;

const MIGRATION_V5: &str = r#"
CREATE TABLE IF NOT EXISTS gpu_usage (
    usage_id          TEXT PRIMARY KEY,
    provider_id       TEXT NOT NULL,
    model             TEXT NOT NULL,
    duration_ms       INTEGER NOT NULL,
    gpu_seconds       REAL NOT NULL,
    cost_usd          REAL,
    created_at        INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS gpu_usage_by_provider_time ON gpu_usage(provider_id, created_at);
"#;

const MIGRATION_V6: &str = r#"
CREATE TABLE IF NOT EXISTS account_spend (
    id                 TEXT PRIMARY KEY,
    provider_id        TEXT NOT NULL,
    account_id         TEXT NOT NULL,
    prompt_tokens      INTEGER,
    completion_tokens  INTEGER,
    occurred_at        INTEGER NOT NULL,
    created_at         INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS account_spend_by_account_time ON account_spend(account_id, occurred_at);
"#;

const MIGRATION_V7: &str = r#"
ALTER TABLE account_spend ADD COLUMN cost_cents INTEGER;
"#;

const MIGRATION_V8: &str = r#"
ALTER TABLE account_spend ADD COLUMN model TEXT;
"#;

const MIGRATION_V9: &str = r#"
ALTER TABLE gpu_usage ADD COLUMN account_id TEXT;
"#;

const MIGRATION_V10: &str = r#"
CREATE TABLE IF NOT EXISTS peer_sync_state (
    entity_type TEXT NOT NULL,
    entity_id   TEXT NOT NULL,
    digest      TEXT NOT NULL,
    payload     TEXT NOT NULL,
    updated_at  INTEGER NOT NULL,
    PRIMARY KEY (entity_type, entity_id)
);

CREATE TABLE IF NOT EXISTS peer_conflict (
    id             TEXT PRIMARY KEY,
    entity_type    TEXT NOT NULL,
    entity_id      TEXT NOT NULL,
    base_payload   TEXT,
    local_payload  TEXT NOT NULL,
    remote_payload TEXT NOT NULL,
    source_peer    TEXT,
    created_at     INTEGER NOT NULL
);
"#;

const _: () = assert!(
    MIGRATIONS.len() == SCHEMA_VERSION as usize,
    "MIGRATIONS and SCHEMA_VERSION must be bumped together"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    Transient,
    Permanent,
}

impl FailureKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "transient" => Some(Self::Transient),
            "permanent" => Some(Self::Permanent),
            _ => None,
        }
    }
}

impl fmt::Display for FailureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHealth {
    pub account_id: AccountId,
    pub state: AccountState,
    pub reset_at: Option<Millis>,
    pub consecutive_failures: u32,
    pub last_failure_kind: Option<FailureKind>,
    pub last_failure_reason: Option<String>,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: Revision,
    pub deleted_at: Option<Millis>,
}

impl AccountHealth {
    pub fn retry_due(&self, now: Millis) -> bool {
        self.deleted_at.is_none() && self.reset_at.is_some_and(|at| at <= now)
    }
}

#[derive(Debug)]
struct RawAccountHealth {
    account_id: String,
    state: String,
    reset_at: Option<i64>,
    consecutive_failures: i64,
    last_failure_kind: Option<String>,
    last_failure_reason: Option<String>,
    created_at: i64,
    updated_at: i64,
    revision: i64,
    deleted_at: Option<i64>,
}

impl RawAccountHealth {
    fn into_typed(self) -> Result<AccountHealth> {
        let state = parse_state(&self.state)?;
        let kind = match self.last_failure_kind.as_deref() {
            None => None,
            Some(s) => Some(
                FailureKind::parse(s)
                    .ok_or_else(|| Error::Store(format!("unknown failure kind {s:?}")))?,
            ),
        };
        Ok(AccountHealth {
            account_id: AccountId::from_raw(self.account_id),
            state,
            reset_at: self.reset_at.map(Millis::from_millis),
            consecutive_failures: u32::try_from(
                self.consecutive_failures.clamp(0, i64::from(u32::MAX)),
            )
            .unwrap_or(u32::MAX),
            last_failure_kind: kind,
            last_failure_reason: self.last_failure_reason,
            created_at: Millis::from_millis(self.created_at),
            updated_at: Millis::from_millis(self.updated_at),
            revision: u64::try_from(self.revision).unwrap_or(0),
            deleted_at: self.deleted_at.map(Millis::from_millis),
        })
    }
}

fn parse_state(s: &str) -> Result<AccountState> {
    match s {
        "ready" => Ok(AccountState::Ready),
        "disabled" => Ok(AccountState::Disabled),
        "rate-limited" => Ok(AccountState::RateLimited),
        "backoff" => Ok(AccountState::Backoff),
        "auth-failed" => Ok(AccountState::AuthFailed),
        "quota-exhausted" => Ok(AccountState::QuotaExhausted),
        other => Err(Error::Store(format!("unknown account state {other:?}"))),
    }
}

const ACCOUNT_COLUMNS: &str = "account_id, state, reset_at, consecutive_failures, \
     last_failure_kind, last_failure_reason, created_at, updated_at, revision, deleted_at";

fn row_to_raw_account(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawAccountHealth> {
    Ok(RawAccountHealth {
        account_id: row.get(0)?,
        state: row.get(1)?,
        reset_at: row.get(2)?,
        consecutive_failures: row.get(3)?,
        last_failure_kind: row.get(4)?,
        last_failure_reason: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        revision: row.get(8)?,
        deleted_at: row.get(9)?,
    })
}

enum AccountChange {
    Failure {
        kind: FailureKind,
        reason: String,
        cooldown_millis: i64,
    },
    Success,
    SetState {
        state: AccountState,
        reset_at: Option<Millis>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub id: String,
    pub account_id: AccountId,
    pub model: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub duration_ms: u64,
    pub winner_step: Option<u16>,
    pub loser_steps: Vec<u16>,
    pub occurred_at: Millis,
}

impl UsageRecord {
    pub fn new(
        account_id: impl Into<AccountId>,
        model: impl Into<String>,
        duration_ms: u64,
    ) -> Self {
        Self {
            id: new_id(),
            account_id: account_id.into(),
            model: model.into(),
            prompt_tokens: None,
            completion_tokens: None,
            duration_ms,
            winner_step: None,
            loser_steps: Vec::new(),
            occurred_at: Millis::now(),
        }
    }

    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    pub fn with_hedge(mut self, winner: Option<u16>, losers: Vec<u16>) -> Self {
        self.winner_step = winner;
        self.loser_steps = losers;
        self
    }

    pub fn at(mut self, at: Millis) -> Self {
        self.occurred_at = at;
        self
    }
}

#[derive(Debug)]
#[allow(dead_code)]
struct RawUsage {
    id: String,
    account_id: String,
    model: String,
    prompt_tokens: Option<i64>,
    completion_tokens: Option<i64>,
    duration_ms: i64,
    winner_step: Option<i64>,
    loser_steps: String,
    occurred_at: i64,
    created_at: i64,
    updated_at: i64,
    revision: i64,
    deleted_at: Option<i64>,
}

impl RawUsage {
    fn into_typed(self) -> Result<UsageRecord> {
        let loser_steps: Vec<u16> = serde_json::from_str(&self.loser_steps)
            .map_err(|e| Error::Store(format!("usage.loser_steps is not JSON: {e}")))?;
        Ok(UsageRecord {
            id: self.id,
            account_id: AccountId::from_raw(self.account_id),
            model: self.model,
            prompt_tokens: self.prompt_tokens.and_then(|v| u64::try_from(v).ok()),
            completion_tokens: self.completion_tokens.and_then(|v| u64::try_from(v).ok()),
            duration_ms: u64::try_from(self.duration_ms).unwrap_or(0),
            winner_step: self.winner_step.and_then(|v| u16::try_from(v).ok()),
            loser_steps,
            occurred_at: Millis::from_millis(self.occurred_at),
        })
    }
}

const USAGE_COLUMNS: &str = "id, account_id, model, prompt_tokens, completion_tokens, \
     duration_ms, winner_step, loser_steps, occurred_at, created_at, updated_at, revision, \
     deleted_at";

fn row_to_raw_usage(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawUsage> {
    Ok(RawUsage {
        id: row.get(0)?,
        account_id: row.get(1)?,
        model: row.get(2)?,
        prompt_tokens: row.get(3)?,
        completion_tokens: row.get(4)?,
        duration_ms: row.get(5)?,
        winner_step: row.get(6)?,
        loser_steps: row.get(7)?,
        occurred_at: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        revision: row.get(11)?,
        deleted_at: row.get(12)?,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuUsageRecord {
    pub account_id: Option<String>,
    pub usage_id: String,
    pub provider_id: String,
    pub model: String,
    pub duration_ms: u64,
    pub gpu_seconds: f64,
    pub cost_usd: Option<f64>,
    pub created_at: Millis,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuUsageAggregate {
    pub requests: u64,
    pub gpu_seconds: f64,
    pub cost_usd: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAggregate {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_duration_ms: u64,
    pub max_duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGroup {
    pub key: String,
    pub totals: UsageAggregate,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageRecord {
    pub id: String,
    pub client_key_id: String,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub occurred_at: Millis,
    pub created_at: Millis,
    pub request_bytes: Option<u64>,
    pub response_bytes: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub generation_ms: Option<u64>,
}

impl KeyUsageRecord {
    pub fn new(client_key_id: impl Into<String>, now: Millis) -> Self {
        Self {
            id: crate::ids::new_id(),
            client_key_id: client_key_id.into(),
            prompt_tokens: None,
            completion_tokens: None,
            occurred_at: now,
            created_at: now,
            request_bytes: None,
            response_bytes: None,
            cached_tokens: None,
            cache_write_tokens: None,
            generation_ms: None,
        }
    }

    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    pub fn with_token_breakdown(
        mut self,
        cached: Option<u64>,
        cache_write: Option<u64>,
        generation_ms: Option<u64>,
    ) -> Self {
        self.cached_tokens = cached;
        self.cache_write_tokens = cache_write;
        self.generation_ms = generation_ms;
        self
    }

    pub fn with_bytes(mut self, request: Option<u64>, response: Option<u64>) -> Self {
        self.request_bytes = request;
        self.response_bytes = response;
        self
    }

    pub fn at(mut self, at: Millis) -> Self {
        self.occurred_at = at;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageBytes {
    pub request_bytes: Option<u64>,
    pub response_bytes: Option<u64>,
}

pub type KeyUsageRow = KeyUsageRecord;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyWindowUsage {
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl KeyWindowUsage {
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTokenBreakdown {
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub generation_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerConflict {
    pub id: String,
    pub entity_type: String,
    pub entity_id: String,
    pub base_payload: Option<String>,
    pub local_payload: String,
    pub remote_payload: String,
    pub source_peer: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaState {
    pub provider_id: String,
    pub account_id: AccountId,
    pub fetched_at: Millis,
    pub source: String,
    pub payload: String,
    pub created_at: Millis,
    pub updated_at: Millis,
}

impl ProviderQuotaState {
    pub fn new(
        provider_id: impl Into<String>,
        account_id: AccountId,
        source: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        let now = Millis::now();
        Self {
            provider_id: provider_id.into(),
            account_id,
            fetched_at: now,
            source: source.into(),
            payload: payload.into(),
            created_at: now,
            updated_at: now,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSpendRecord {
    pub id: String,
    pub provider_id: String,
    pub account_id: AccountId,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cost_cents: Option<u64>,
    pub model: Option<String>,
    pub occurred_at: Millis,
    pub created_at: Millis,
}

impl AccountSpendRecord {
    pub fn new(provider_id: impl Into<String>, account_id: AccountId, occurred_at: Millis) -> Self {
        Self {
            id: new_id(),
            provider_id: provider_id.into(),
            account_id,
            prompt_tokens: None,
            completion_tokens: None,
            cost_cents: None,
            model: None,
            occurred_at,
            created_at: Millis::now(),
        }
    }

    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    pub fn with_cost_cents(mut self, cost_cents: Option<u64>) -> Self {
        self.cost_cents = cost_cents;
        self
    }

    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }
}

impl Store {
    pub fn record_account_spend(&self, record: &AccountSpendRecord) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "INSERT INTO account_spend (id, provider_id, account_id, prompt_tokens, \
             completion_tokens, cost_cents, model, occurred_at, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) \
             ON CONFLICT(id) DO NOTHING",
            params![
                record.id,
                record.provider_id,
                record.account_id.as_str(),
                record
                    .prompt_tokens
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                record
                    .completion_tokens
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                record
                    .cost_cents
                    .map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                record.model,
                record.occurred_at.as_millis(),
                record.created_at.as_millis(),
            ],
        )?;
        Ok(())
    }

    pub fn settle_account_spend(
        &self,
        id: &str,
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
        cost_cents: Option<u64>,
    ) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "UPDATE account_spend SET \
             prompt_tokens = COALESCE(?1, prompt_tokens), \
             completion_tokens = COALESCE(?2, completion_tokens), \
             cost_cents = COALESCE(?3, cost_cents) \
             WHERE id = ?4",
            params![
                prompt_tokens.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                completion_tokens.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                cost_cents.map(|v| i64::try_from(v).unwrap_or(i64::MAX)),
                id,
            ],
        )?;
        Ok(())
    }

    pub fn account_spend_since(
        &self,
        account_id: &str,
        since_ms: u64,
    ) -> Result<Vec<crate::account_quota::SpendEvent>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT prompt_tokens, completion_tokens, cost_cents, model, occurred_at FROM account_spend \
             WHERE account_id = ?1 AND occurred_at >= ?2 ORDER BY occurred_at ASC, id ASC",
        )?;
        let rows = stmt.query_map(params![account_id, since_ms], |row| read_spend_event(row, 0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn account_spend_by_provider_since(
        &self,
        provider_id: &str,
        since_ms: u64,
    ) -> Result<std::collections::BTreeMap<AccountId, Vec<crate::account_quota::SpendEvent>>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT account_id, prompt_tokens, completion_tokens, cost_cents, model, occurred_at FROM account_spend \
             WHERE provider_id = ?1 AND occurred_at >= ?2 ORDER BY account_id ASC, occurred_at ASC",
        )?;
        let rows = stmt.query_map(params![provider_id, since_ms], |row| {
            Ok((AccountId::from_raw(row.get::<_, String>(0)?), read_spend_event(row, 1)?))
        })?;
        let mut out: std::collections::BTreeMap<AccountId, Vec<crate::account_quota::SpendEvent>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (account, event) = row?;
            out.entry(account).or_default().push(event);
        }
        Ok(out)
    }

    pub fn prune_account_spend(&self, before: Millis) -> Result<u64> {
        let guard = self.guard()?;
        let removed = guard.execute(
            "DELETE FROM account_spend WHERE occurred_at < ?1",
            params![before.as_millis()],
        )?;
        Ok(u64::try_from(removed).unwrap_or(0))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthCredentialRecord {
    pub id: OAuthCredentialId,
    pub platform: String,
    pub vault_ref: String,
    pub label: String,
    pub scopes: Vec<String>,
    pub expires_at: Option<Millis>,
    pub single_use: bool,
    pub consumed_at: Option<Millis>,
    pub created_at: Millis,
    pub updated_at: Millis,
    pub revision: Revision,
    pub deleted_at: Option<Millis>,
}

impl OAuthCredentialRecord {
    pub fn new(platform: impl Into<String>, vault_ref: impl Into<String>) -> Self {
        let now = Millis::now();
        Self {
            id: OAuthCredentialId::generate(),
            platform: platform.into(),
            vault_ref: vault_ref.into(),
            label: String::new(),
            scopes: Vec::new(),
            expires_at: None,
            single_use: false,
            consumed_at: None,
            created_at: now,
            updated_at: now,
            revision: 0,
            deleted_at: None,
        }
    }

    pub fn with_scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }

    pub fn with_expiry(mut self, expires_at: Millis) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    pub fn single_use(mut self) -> Self {
        self.single_use = true;
        self
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }
}

#[derive(Debug)]
struct RawOAuthCredential {
    id: String,
    platform: String,
    vault_ref: String,
    label: String,
    scopes: String,
    expires_at: Option<i64>,
    single_use: i64,
    consumed_at: Option<i64>,
    created_at: i64,
    updated_at: i64,
    revision: i64,
    deleted_at: Option<i64>,
}

impl RawOAuthCredential {
    fn into_typed(self) -> Result<OAuthCredentialRecord> {
        let scopes: Vec<String> = serde_json::from_str(&self.scopes)
            .map_err(|e| Error::Store(format!("oauth_credential.scopes is not JSON: {e}")))?;
        Ok(OAuthCredentialRecord {
            id: OAuthCredentialId::from_raw(self.id),
            platform: self.platform,
            vault_ref: self.vault_ref,
            label: self.label,
            scopes,
            expires_at: self.expires_at.map(Millis::from_millis),
            single_use: self.single_use != 0,
            consumed_at: self.consumed_at.map(Millis::from_millis),
            created_at: Millis::from_millis(self.created_at),
            updated_at: Millis::from_millis(self.updated_at),
            revision: u64::try_from(self.revision).unwrap_or(0),
            deleted_at: self.deleted_at.map(Millis::from_millis),
        })
    }
}

const OAUTH_COLUMNS: &str = "id, platform, vault_ref, label, scopes, expires_at, single_use, \
     consumed_at, created_at, updated_at, revision, deleted_at";

fn row_to_raw_oauth(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawOAuthCredential> {
    Ok(RawOAuthCredential {
        id: row.get(0)?,
        platform: row.get(1)?,
        vault_ref: row.get(2)?,
        label: row.get(3)?,
        scopes: row.get(4)?,
        expires_at: row.get(5)?,
        single_use: row.get(6)?,
        consumed_at: row.get(7)?,
        created_at: row.get(8)?,
        updated_at: row.get(9)?,
        revision: row.get(10)?,
        deleted_at: row.get(11)?,
    })
}

fn reject_credential_material(what: &str, value: &str, id: &str) -> Result<()> {
    if looks_like_a_credential(value) {
        return Err(Error::Store(format!(
            "{what} of credential {id} looks like a token, not a reference; store the token in \
             the vault and keep only its id here (docs/21-security.md §3)"
        )));
    }
    Ok(())
}

pub fn payload_hash(bytes: &[u8]) -> String {
    crate::ids::sha256_hex(bytes)
}

fn read_spend_event(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<crate::account_quota::SpendEvent> {
    let prompt: Option<i64> = row.get(offset)?;
    let completion: Option<i64> = row.get(offset + 1)?;
    let cost: Option<i64> = row.get(offset + 2)?;
    let model: Option<String> = row.get(offset + 3)?;
    let occurred_at: i64 = row.get(offset + 4)?;
    Ok(crate::account_quota::SpendEvent {
        at_ms: u64::try_from(occurred_at).unwrap_or(0),
        input_tokens: prompt.and_then(|v| u64::try_from(v).ok()),
        output_tokens: completion.and_then(|v| u64::try_from(v).ok()),
        cost_cents: cost.and_then(|v| u64::try_from(v).ok()),
        model,
    })
}

fn read_provider_quota_state(row: &rusqlite::Row<'_>) -> rusqlite::Result<ProviderQuotaState> {
    Ok(ProviderQuotaState {
        provider_id: row.get(0)?,
        account_id: AccountId::from(row.get::<_, String>(1)?),
        fetched_at: Millis::from_millis(row.get(2)?),
        source: row.get(3)?,
        payload: row.get(4)?,
        created_at: Millis::from_millis(row.get(5)?),
        updated_at: Millis::from_millis(row.get(6)?),
    })
}

fn read_peer_conflict(row: &rusqlite::Row<'_>) -> rusqlite::Result<PeerConflict> {
    Ok(PeerConflict {
        id: row.get(0)?,
        entity_type: row.get(1)?,
        entity_id: row.get(2)?,
        base_payload: row.get(3)?,
        local_payload: row.get(4)?,
        remote_payload: row.get(5)?,
        source_peer: row.get(6)?,
        created_at: row.get(7)?,
    })
}

fn append_oplog(
    conn: &Connection,
    entity: &str,
    id: &str,
    revision: Revision,
    op: &str,
    now: Millis,
    payload: &[u8],
) -> Result<()> {
    let hash = payload_hash(payload);
    let revision = i64::try_from(revision).unwrap_or(i64::MAX);
    conn.execute(
        "INSERT OR IGNORE INTO oplog (entity, id, revision, op, updated_at, payload_hash, \
         synced_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![entity, id, revision, op, now.as_millis(), hash],
    )?;
    Ok(())
}

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
    path: Option<PathBuf>,
}

impl fmt::Debug for Store {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Store")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    Error::Store(format!("cannot create {}: {e}", parent.display()))
                })?;
                restrict_directory(parent)?;
            }
        }
        let mut conn = Connection::open(path)?;
        configure(&mut conn, true)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: Some(path.to_path_buf()),
        })
    }

    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure(&mut conn, false)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: None,
        })
    }

    pub fn schema_version(&self) -> Result<u32> {
        let guard = self.guard()?;
        let version: u32 = guard.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        Ok(version)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn record_usage(&self, record: &UsageRecord) -> Result<()> {
        self.insert_usage_batch(std::slice::from_ref(record))
            .map(|_| ())
    }

    pub fn usage_totals(&self, from: Millis, to: Millis) -> Result<UsageAggregate> {
        let guard = self.guard()?;
        let totals = guard.query_row(
            &format!("SELECT {AGGREGATE_COLUMNS} FROM usage WHERE {OCCURRED_RANGE}"),
            params![from.as_millis(), to.as_millis()],
            |row| aggregate_from(row, 0),
        )?;
        Ok(totals)
    }

    pub fn usage_by_account(&self, from: Millis, to: Millis) -> Result<Vec<UsageGroup>> {
        self.usage_grouped("account_id", from, to)
    }

    pub fn usage_by_model(&self, from: Millis, to: Millis) -> Result<Vec<UsageGroup>> {
        self.usage_grouped("model", from, to)
    }

    pub fn record_gpu_usage(&self, record: &GpuUsageRecord) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "INSERT INTO gpu_usage (usage_id, provider_id, model, duration_ms, gpu_seconds, \
             cost_usd, created_at, account_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(usage_id) DO NOTHING",
            params![
                record.usage_id,
                record.provider_id,
                record.model,
                record.duration_ms,
                record.gpu_seconds,
                record.cost_usd,
                record.created_at.as_millis(),
                record.account_id,
            ],
        )?;
        Ok(())
    }

    pub fn gpu_usage_totals(&self, from: Millis, to: Millis) -> Result<GpuUsageAggregate> {
        let guard = self.guard()?;
        guard
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(gpu_seconds), 0), \
             COALESCE(SUM(cost_usd), 0) FROM gpu_usage WHERE created_at >= ?1 AND created_at < ?2",
                params![from.as_millis(), to.as_millis()],
                |row| {
                    Ok(GpuUsageAggregate {
                        requests: row.get(0)?,
                        gpu_seconds: row.get(1)?,
                        cost_usd: row.get(2)?,
                    })
                },
            )
            .map_err(Into::into)
    }

    pub fn gpu_usage_totals_by_provider_model_since(
        &self,
        since_ms: u64,
    ) -> Result<Vec<(String, String, f64)>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT provider_id, model, COALESCE(SUM(cost_usd), 0) FROM gpu_usage \
             WHERE created_at >= ?1 GROUP BY 1, 2 ORDER BY 3 DESC",
        )?;
        let rows = stmt
            .query_map(params![since_ms as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
    pub fn gpu_usage_totals_by_account(
        &self,
        from: Millis,
        to: Millis,
    ) -> Result<Vec<(String, GpuUsageAggregate)>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT COALESCE(account_id, ''), COUNT(*), COALESCE(SUM(gpu_seconds), 0), \
             COALESCE(SUM(cost_usd), 0) FROM gpu_usage WHERE created_at >= ?1 AND created_at < ?2 \
             GROUP BY 1 ORDER BY 4 DESC",
        )?;
        let rows = stmt
            .query_map(params![from.as_millis(), to.as_millis()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    GpuUsageAggregate {
                        requests: row.get(1)?,
                        gpu_seconds: row.get(2)?,
                        cost_usd: row.get(3)?,
                    },
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn usage_records(&self, from: Millis, to: Millis, limit: u32) -> Result<Vec<UsageRecord>> {
        let guard = self.guard()?;
        let sql = format!(
            "SELECT {USAGE_COLUMNS} FROM usage WHERE {OCCURRED_RANGE} \
             ORDER BY occurred_at DESC, id LIMIT ?3"
        );
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(
            params![from.as_millis(), to.as_millis(), i64::from(limit)],
            row_to_raw_usage,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?.into_typed()?);
        }
        Ok(out)
    }

    pub fn record_account_failure(
        &self,
        account_id: &AccountId,
        kind: FailureKind,
        reason: impl Into<String>,
        cooldown: Duration,
        now: Millis,
    ) -> Result<AccountHealth> {
        let reason = reason.into();
        reject_credential_material("failure reason", &reason, account_id.as_str())?;
        let cooldown_millis = i64::try_from(cooldown.as_millis()).unwrap_or(i64::MAX);
        self.write_account_change(
            account_id,
            AccountChange::Failure {
                kind,
                reason,
                cooldown_millis,
            },
            now,
        )
    }

    pub fn record_account_success(
        &self,
        account_id: &AccountId,
        now: Millis,
    ) -> Result<AccountHealth> {
        self.write_account_change(account_id, AccountChange::Success, now)
    }

    pub fn set_account_state(
        &self,
        account_id: &AccountId,
        state: AccountState,
        reset_at: Option<Millis>,
        now: Millis,
    ) -> Result<AccountHealth> {
        self.write_account_change(account_id, AccountChange::SetState { state, reset_at }, now)
    }

    pub fn account_health(&self, account_id: &AccountId) -> Result<Option<AccountHealth>> {
        self.fetch_account(account_id, false)
    }

    pub fn account_health_including_deleted(
        &self,
        account_id: &AccountId,
    ) -> Result<Option<AccountHealth>> {
        self.fetch_account(account_id, true)
    }

    pub fn list_account_health(&self, include_deleted: bool) -> Result<Vec<AccountHealth>> {
        let guard = self.guard()?;
        let sql = if include_deleted {
            format!("SELECT {ACCOUNT_COLUMNS} FROM account_health ORDER BY account_id")
        } else {
            format!(
                "SELECT {ACCOUNT_COLUMNS} FROM account_health WHERE deleted_at IS NULL \
                 ORDER BY account_id"
            )
        };
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_raw_account)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?.into_typed()?);
        }
        Ok(out)
    }

    pub fn delete_account_health(&self, account_id: &AccountId, now: Millis) -> Result<bool> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE account_health SET deleted_at = ?2, updated_at = ?2, \
             revision = revision + 1 WHERE account_id = ?1 AND deleted_at IS NULL",
            params![account_id.as_str(), now.as_millis()],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        let raw: RawAccountHealth = tx.query_row(
            &format!("SELECT {ACCOUNT_COLUMNS} FROM account_health WHERE account_id = ?1"),
            params![account_id.as_str()],
            row_to_raw_account,
        )?;
        let revision = u64::try_from(raw.revision).unwrap_or(0);
        let health = raw.into_typed()?;
        let payload = serde_json::to_vec(&health)?;
        append_oplog(
            &tx,
            "account_health",
            account_id.as_str(),
            revision,
            "delete",
            now,
            &payload,
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn due_for_reset(&self, now: Millis) -> Result<Vec<AccountHealth>> {
        let guard = self.guard()?;
        let sql = format!(
            "SELECT {ACCOUNT_COLUMNS} FROM account_health \
             WHERE deleted_at IS NULL AND reset_at IS NOT NULL AND reset_at <= ?1 \
             ORDER BY account_id"
        );
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(params![now.as_millis()], row_to_raw_account)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?.into_typed()?);
        }
        Ok(out)
    }

    pub fn put_oauth_credential(
        &self,
        record: &OAuthCredentialRecord,
        now: Millis,
    ) -> Result<Revision> {
        let id = record.id.as_str();
        reject_credential_material("vault_ref", &record.vault_ref, id)?;
        reject_credential_material("label", &record.label, id)?;
        let scopes = serde_json::to_string(&record.scopes)?;

        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existed = tx
            .query_row(
                "SELECT revision FROM oauth_credential WHERE id = ?1",
                params![id],
                |row| row.get::<_, i64>(0),
            )
            .optional()?
            .is_some();
        let revision: i64 = tx.query_row(
            "INSERT INTO oauth_credential (id, platform, vault_ref, label, scopes, expires_at, \
             single_use, consumed_at, created_at, updated_at, revision, deleted_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, 1, NULL) \
             ON CONFLICT(id) DO UPDATE SET \
               platform = excluded.platform, vault_ref = excluded.vault_ref, \
               label = excluded.label, scopes = excluded.scopes, \
               expires_at = excluded.expires_at, single_use = excluded.single_use, \
               consumed_at = excluded.consumed_at, updated_at = excluded.updated_at, \
               revision = oauth_credential.revision + 1, deleted_at = excluded.deleted_at \
             RETURNING revision",
            params![
                id,
                record.platform,
                record.vault_ref,
                record.label,
                scopes,
                record.expires_at.map(Millis::as_millis),
                i64::from(record.single_use),
                record.consumed_at.map(Millis::as_millis),
                now.as_millis()
            ],
            |row| row.get(0),
        )?;
        let raw: RawOAuthCredential = tx.query_row(
            &format!("SELECT {OAUTH_COLUMNS} FROM oauth_credential WHERE id = ?1"),
            params![id],
            row_to_raw_oauth,
        )?;
        let typed = raw.into_typed()?;
        let payload = serde_json::to_vec(&typed)?;
        let revision = u64::try_from(revision).unwrap_or(0);
        append_oplog(
            &tx,
            "oauth_credential",
            id,
            revision,
            if existed { "update" } else { "insert" },
            now,
            &payload,
        )?;
        tx.commit()?;
        Ok(revision)
    }

    pub fn get_oauth_credential(
        &self,
        id: &OAuthCredentialId,
    ) -> Result<Option<OAuthCredentialRecord>> {
        self.fetch_oauth(id, false)
    }

    pub fn get_oauth_credential_including_deleted(
        &self,
        id: &OAuthCredentialId,
    ) -> Result<Option<OAuthCredentialRecord>> {
        self.fetch_oauth(id, true)
    }

    pub fn list_oauth_credentials(
        &self,
        include_deleted: bool,
    ) -> Result<Vec<OAuthCredentialRecord>> {
        let guard = self.guard()?;
        let sql = if include_deleted {
            format!("SELECT {OAUTH_COLUMNS} FROM oauth_credential ORDER BY id")
        } else {
            format!(
                "SELECT {OAUTH_COLUMNS} FROM oauth_credential WHERE deleted_at IS NULL \
                 ORDER BY id"
            )
        };
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map([], row_to_raw_oauth)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?.into_typed()?);
        }
        Ok(out)
    }

    pub fn consume_oauth_credential(&self, id: &OAuthCredentialId, now: Millis) -> Result<bool> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE oauth_credential SET consumed_at = ?2, updated_at = ?2, \
             revision = revision + 1 WHERE id = ?1 AND deleted_at IS NULL AND single_use = 1 \
             AND consumed_at IS NULL",
            params![id.as_str(), now.as_millis()],
        )?;
        if changed == 1 {
            let raw: RawOAuthCredential = tx.query_row(
                &format!("SELECT {OAUTH_COLUMNS} FROM oauth_credential WHERE id = ?1"),
                params![id.as_str()],
                row_to_raw_oauth,
            )?;
            let revision = u64::try_from(raw.revision).unwrap_or(0);
            let typed = raw.into_typed()?;
            let payload = serde_json::to_vec(&typed)?;
            append_oplog(
                &tx,
                "oauth_credential",
                id.as_str(),
                revision,
                "update",
                now,
                &payload,
            )?;
            tx.commit()?;
            return Ok(true);
        }
        let row: Option<(i64, Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT single_use, consumed_at, deleted_at FROM oauth_credential WHERE id = ?1",
                params![id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            None | Some((_, _, Some(_))) => Err(Error::NotFound(format!("oauth credential {id}"))),
            Some((0, _, _)) => Err(Error::InvalidState(format!(
                "oauth credential {id} is not marked single-use"
            ))),
            Some((_, None, None)) | Some((_, Some(_), None)) => Ok(false),
        }
    }

    pub fn delete_oauth_credential(&self, id: &OAuthCredentialId, now: Millis) -> Result<bool> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE oauth_credential SET deleted_at = ?2, updated_at = ?2, \
             revision = revision + 1 WHERE id = ?1 AND deleted_at IS NULL",
            params![id.as_str(), now.as_millis()],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        let raw: RawOAuthCredential = tx.query_row(
            &format!("SELECT {OAUTH_COLUMNS} FROM oauth_credential WHERE id = ?1"),
            params![id.as_str()],
            row_to_raw_oauth,
        )?;
        let revision = u64::try_from(raw.revision).unwrap_or(0);
        let typed = raw.into_typed()?;
        let payload = serde_json::to_vec(&typed)?;
        append_oplog(
            &tx,
            "oauth_credential",
            id.as_str(),
            revision,
            "delete",
            now,
            &payload,
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn pending_changes(&self) -> Result<u64> {
        let guard = self.guard()?;
        let count: i64 = guard.query_row(
            "SELECT COUNT(*) FROM oplog WHERE synced_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    fn guard(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| Error::Store("store lock poisoned by a panicked writer".into()))
    }

    fn fetch_account(
        &self,
        id: &AccountId,
        include_deleted: bool,
    ) -> Result<Option<AccountHealth>> {
        let guard = self.guard()?;
        let sql = if include_deleted {
            format!("SELECT {ACCOUNT_COLUMNS} FROM account_health WHERE account_id = ?1")
        } else {
            format!(
                "SELECT {ACCOUNT_COLUMNS} FROM account_health \
                 WHERE account_id = ?1 AND deleted_at IS NULL"
            )
        };
        let raw: Option<RawAccountHealth> = guard
            .query_row(&sql, params![id.as_str()], row_to_raw_account)
            .optional()?;
        raw.map(RawAccountHealth::into_typed).transpose()
    }

    fn fetch_oauth(
        &self,
        id: &OAuthCredentialId,
        include_deleted: bool,
    ) -> Result<Option<OAuthCredentialRecord>> {
        let guard = self.guard()?;
        let sql = if include_deleted {
            format!("SELECT {OAUTH_COLUMNS} FROM oauth_credential WHERE id = ?1")
        } else {
            format!(
                "SELECT {OAUTH_COLUMNS} FROM oauth_credential \
                 WHERE id = ?1 AND deleted_at IS NULL"
            )
        };
        let raw: Option<RawOAuthCredential> = guard
            .query_row(&sql, params![id.as_str()], row_to_raw_oauth)
            .optional()?;
        raw.map(RawOAuthCredential::into_typed).transpose()
    }

    fn write_account_change(
        &self,
        account_id: &AccountId,
        change: AccountChange,
        now: Millis,
    ) -> Result<AccountHealth> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<RawAccountHealth> = tx
            .query_row(
                &format!("SELECT {ACCOUNT_COLUMNS} FROM account_health WHERE account_id = ?1"),
                params![account_id.as_str()],
                row_to_raw_account,
            )
            .optional()?;

        let previous_failures = existing
            .as_ref()
            .map_or(0, |r| r.consecutive_failures.max(0));
        let created_at = existing.as_ref().map_or(now.as_millis(), |r| r.created_at);
        let existed = existing.is_some();

        let (state, reset_at, failures, kind_raw, reason_raw) = match change {
            AccountChange::Failure {
                kind,
                reason,
                cooldown_millis,
            } => {
                let state = match kind {
                    FailureKind::Transient => AccountState::Backoff,
                    FailureKind::Permanent => AccountState::AuthFailed,
                };
                let reset_at = match kind {
                    FailureKind::Transient => Some(now.plus_millis(cooldown_millis)),
                    FailureKind::Permanent => None,
                };
                (
                    state,
                    reset_at,
                    previous_failures.saturating_add(1),
                    Some(kind.as_str().to_string()),
                    Some(reason),
                )
            }
            AccountChange::Success => (AccountState::Ready, None, 0, None, None),
            AccountChange::SetState { state, reset_at } => {
                let kind = existing.as_ref().and_then(|r| r.last_failure_kind.clone());
                let reason = existing
                    .as_ref()
                    .and_then(|r| r.last_failure_reason.clone());
                (state, reset_at, previous_failures, kind, reason)
            }
        };
        let state_str = state.as_str();
        let reset_millis = reset_at.map(Millis::as_millis);

        let revision: i64 = if existed {
            tx.query_row(
                "UPDATE account_health SET state = ?2, reset_at = ?3, consecutive_failures = ?4, \
                 last_failure_kind = ?5, last_failure_reason = ?6, updated_at = ?7, \
                 deleted_at = NULL, revision = revision + 1 \
                 WHERE account_id = ?1 RETURNING revision",
                params![
                    account_id.as_str(),
                    state_str,
                    reset_millis,
                    failures,
                    kind_raw,
                    reason_raw,
                    now.as_millis()
                ],
                |row| row.get(0),
            )?
        } else {
            tx.query_row(
                "INSERT INTO account_health (account_id, state, reset_at, consecutive_failures, \
                 last_failure_kind, last_failure_reason, created_at, updated_at, revision, \
                 deleted_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, 1, NULL) \
                 RETURNING revision",
                params![
                    account_id.as_str(),
                    state_str,
                    reset_millis,
                    failures,
                    kind_raw,
                    reason_raw,
                    created_at
                ],
                |row| row.get(0),
            )?
        };

        let raw: RawAccountHealth = tx.query_row(
            &format!("SELECT {ACCOUNT_COLUMNS} FROM account_health WHERE account_id = ?1"),
            params![account_id.as_str()],
            row_to_raw_account,
        )?;
        let health = raw.into_typed()?;
        let payload = serde_json::to_vec(&health)?;
        append_oplog(
            &tx,
            "account_health",
            account_id.as_str(),
            u64::try_from(revision).unwrap_or(0),
            if existed { "update" } else { "insert" },
            now,
            &payload,
        )?;
        tx.commit()?;
        Ok(health)
    }

    fn insert_usage_batch(&self, batch: &[UsageRecord]) -> Result<u64> {
        if batch.is_empty() {
            return Ok(0);
        }
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut written = 0u64;
        for record in batch {
            let losers = serde_json::to_string(&record.loser_steps)?;
            let now = Millis::now().as_millis();
            let n = tx.execute(
                "INSERT INTO usage (id, account_id, model, prompt_tokens, completion_tokens, \
                 duration_ms, winner_step, loser_steps, occurred_at, created_at, updated_at, \
                 revision, deleted_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, 1, \
                 NULL) ON CONFLICT(id) DO NOTHING",
                params![
                    record.id,
                    record.account_id.as_str(),
                    record.model,
                    record.prompt_tokens,
                    record.completion_tokens,
                    record.duration_ms,
                    record.winner_step,
                    losers,
                    record.occurred_at.as_millis(),
                    now,
                ],
            )?;
            written += u64::try_from(n).unwrap_or(0);
        }
        tx.commit()?;
        Ok(written)
    }

    fn usage_grouped(&self, key_col: &str, from: Millis, to: Millis) -> Result<Vec<UsageGroup>> {
        let guard = self.guard()?;
        let sql = format!(
            "SELECT {key_col}, {AGGREGATE_COLUMNS} FROM usage WHERE {OCCURRED_RANGE} \
             GROUP BY {key_col} ORDER BY {key_col}"
        );
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(params![from.as_millis(), to.as_millis()], |row| {
            let key: String = row.get(0)?;
            let totals = aggregate_from(row, 1)?;
            Ok(UsageGroup { key, totals })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn record_key_usage(&self, record: &KeyUsageRecord) -> Result<()> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO key_usage (id, client_key_id, prompt_tokens, completion_tokens, \
             occurred_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(id) DO NOTHING",
            params![
                record.id,
                record.client_key_id,
                record.prompt_tokens,
                record.completion_tokens,
                record.occurred_at.as_millis(),
                record.created_at.as_millis(),
            ],
        )?;
        if record.request_bytes.is_some() || record.response_bytes.is_some() {
            tx.execute(
                "INSERT INTO key_usage_bytes (usage_id, request_bytes, response_bytes, created_at) \
                 VALUES (?1, ?2, ?3, ?4) ON CONFLICT(usage_id) DO NOTHING",
                params![
                    record.id,
                    record.request_bytes,
                    record.response_bytes,
                    record.created_at.as_millis(),
                ],
            )?;
        }
        if record.cached_tokens.is_some()
            || record.cache_write_tokens.is_some()
            || record.generation_ms.is_some()
        {
            tx.execute(
                "INSERT INTO usage_tokens (usage_id, cached_tokens, cache_write_tokens, \
                 generation_ms, created_at) VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(usage_id) DO UPDATE SET cached_tokens = excluded.cached_tokens, \
                 cache_write_tokens = excluded.cache_write_tokens, \
                 generation_ms = excluded.generation_ms",
                params![
                    record.id,
                    record.cached_tokens,
                    record.cache_write_tokens,
                    record.generation_ms,
                    record.created_at.as_millis(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn key_usage_bytes(&self, usage_id: &str) -> Result<Option<KeyUsageBytes>> {
        let guard = self.guard()?;
        let row = guard
            .query_row(
                "SELECT request_bytes, response_bytes FROM key_usage_bytes WHERE usage_id = ?1",
                params![usage_id],
                |row| {
                    Ok(KeyUsageBytes {
                        request_bytes: row.get(0)?,
                        response_bytes: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn recent_key_usage(
        &self,
        limit: u32,
        client_key_id: Option<&str>,
    ) -> Result<Vec<KeyUsageRow>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT k.id, k.client_key_id, k.prompt_tokens, k.completion_tokens, k.occurred_at, \
             k.created_at, b.request_bytes, b.response_bytes, t.cached_tokens, \
             t.cache_write_tokens, t.generation_ms FROM key_usage k \
             LEFT JOIN key_usage_bytes b ON b.usage_id = k.id \
             LEFT JOIN usage_tokens t ON t.usage_id = k.id \
             WHERE (?2 IS NULL OR k.client_key_id = ?2) \
             ORDER BY k.occurred_at DESC, k.created_at DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit, client_key_id], |row| {
            Ok(KeyUsageRow {
                id: row.get(0)?,
                client_key_id: row.get(1)?,
                prompt_tokens: row.get(2)?,
                completion_tokens: row.get(3)?,
                occurred_at: Millis::from_millis(row.get(4)?),
                created_at: Millis::from_millis(row.get(5)?),
                request_bytes: row.get(6)?,
                response_bytes: row.get(7)?,
                cached_tokens: row.get(8)?,
                cache_write_tokens: row.get(9)?,
                generation_ms: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn key_window_usage(&self, client_key_id: &str, since: Millis) -> Result<KeyWindowUsage> {
        let guard = self.guard()?;
        let row = guard.query_row(
            "SELECT COUNT(*), COALESCE(SUM(prompt_tokens), 0), COALESCE(SUM(completion_tokens), 0) \
             FROM key_usage WHERE client_key_id = ?1 AND occurred_at >= ?2",
            params![client_key_id, since.as_millis()],
            |row| {
                Ok(KeyWindowUsage {
                    requests: row.get::<_, i64>(0)? as u64,
                    prompt_tokens: row.get::<_, i64>(1)? as u64,
                    completion_tokens: row.get::<_, i64>(2)? as u64,
                })
            },
        )?;
        Ok(row)
    }

    pub fn key_window_usage_many(
        &self,
        since: Millis,
        client_key_ids: &[String],
    ) -> Result<std::collections::HashMap<String, KeyWindowUsage>> {
        let mut out = std::collections::HashMap::with_capacity(client_key_ids.len());
        for key in client_key_ids {
            out.insert(key.clone(), KeyWindowUsage::default());
        }
        if client_key_ids.is_empty() {
            return Ok(out);
        }
        let guard = self.guard()?;
        let placeholders = vec!["?"; client_key_ids.len()].join(", ");
        let sql = format!(
            "SELECT client_key_id, COUNT(*), COALESCE(SUM(prompt_tokens), 0), \
             COALESCE(SUM(completion_tokens), 0) FROM key_usage \
             WHERE client_key_id IN ({placeholders}) AND occurred_at >= ? \
             GROUP BY client_key_id"
        );
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = client_key_ids
            .iter()
            .map(|k| Box::new(k.clone()) as Box<dyn rusqlite::ToSql>)
            .collect();
        params.push(Box::new(since.as_millis()));
        let mut stmt = guard.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), |row| {
            let key: String = row.get(0)?;
            Ok((
                key,
                KeyWindowUsage {
                    requests: row.get::<_, i64>(1)? as u64,
                    prompt_tokens: row.get::<_, i64>(2)? as u64,
                    completion_tokens: row.get::<_, i64>(3)? as u64,
                },
            ))
        })?;
        for row in rows {
            let (key, usage) = row?;
            out.insert(key, usage);
        }
        Ok(out)
    }

    pub fn prune_key_usage(&self, before: Millis) -> Result<u64> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM usage_tokens WHERE usage_id IN \
             (SELECT id FROM key_usage WHERE occurred_at < ?1)",
            params![before.as_millis()],
        )?;
        tx.execute(
            "DELETE FROM key_usage_bytes WHERE usage_id IN \
             (SELECT id FROM key_usage WHERE occurred_at < ?1)",
            params![before.as_millis()],
        )?;
        let removed = tx.execute(
            "DELETE FROM key_usage WHERE occurred_at < ?1",
            params![before.as_millis()],
        )?;
        tx.commit()?;
        Ok(u64::try_from(removed).unwrap_or(0))
    }

    pub fn put_provider_quota_state(&self, row: &ProviderQuotaState) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "INSERT INTO provider_quota_state (provider_id, account_id, fetched_at, source, \
             payload, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(provider_id, account_id) DO UPDATE SET \
             fetched_at = excluded.fetched_at, source = excluded.source, \
             payload = excluded.payload, updated_at = excluded.updated_at",
            params![
                row.provider_id,
                row.account_id.as_str(),
                row.fetched_at.as_millis(),
                row.source,
                row.payload,
                row.created_at.as_millis(),
                row.updated_at.as_millis(),
            ],
        )?;
        Ok(())
    }

    pub fn provider_quota_payload(
        &self,
        provider_id: &str,
        account_id: &str,
    ) -> Result<Option<(Millis, String)>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare_cached(
            "SELECT fetched_at, payload FROM provider_quota_state
             WHERE provider_id = ?1 AND account_id = ?2",
        )?;
        let row = stmt
            .query_row(params![provider_id, account_id], |row| {
                Ok((Millis::from_millis(row.get(0)?), row.get(1)?))
            })
            .optional()?;
        Ok(row)
    }

    pub fn provider_quota_state(&self, provider_id: &str) -> Result<Vec<ProviderQuotaState>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT provider_id, account_id, fetched_at, source, payload, created_at, updated_at \
             FROM provider_quota_state WHERE provider_id = ?1 ORDER BY account_id",
        )?;
        let rows = stmt.query_map(params![provider_id], read_provider_quota_state)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn all_provider_quota_state(&self) -> Result<Vec<ProviderQuotaState>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT provider_id, account_id, fetched_at, source, payload, created_at, updated_at \
             FROM provider_quota_state ORDER BY provider_id, account_id",
        )?;
        let rows = stmt.query_map([], read_provider_quota_state)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn delete_provider_quota_state(&self, provider_id: &str, account_id: &str) -> Result<bool> {
        let guard = self.guard()?;
        let removed = guard.execute(
            "DELETE FROM provider_quota_state WHERE provider_id = ?1 AND account_id = ?2",
            params![provider_id, account_id],
        )?;
        Ok(removed > 0)
    }

    pub fn delete_provider_state(
        &self,
        provider_id: &str,
        oauth_ids: &[OAuthCredentialId],
    ) -> Result<()> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM provider_quota_state WHERE provider_id = ?1",
            params![provider_id],
        )?;
        for id in oauth_ids {
            tx.execute(
                "DELETE FROM oauth_credential WHERE id = ?1",
                params![id.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn rename_provider(
        &self,
        old_id: &str,
        new_id: &str,
        oauth_vault_renames: &[(String, String)],
    ) -> Result<()> {
        let mut guard = self.guard()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE provider_quota_state SET provider_id = ?2 WHERE provider_id = ?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE gpu_usage SET provider_id = ?2 WHERE provider_id = ?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE account_spend SET provider_id = ?2 WHERE provider_id = ?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE peer_sync_state SET entity_id = ?2 WHERE entity_type = 'provider' AND entity_id = ?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE peer_conflict SET entity_id = ?2 WHERE entity_type = 'provider' AND entity_id = ?1",
            params![old_id, new_id],
        )?;
        tx.execute(
            "UPDATE oplog SET id = ?2 WHERE entity = 'provider' AND id = ?1",
            params![old_id, new_id],
        )?;
        for (old_ref, new_ref) in oauth_vault_renames {
            tx.execute(
                "UPDATE oauth_credential SET vault_ref = ?2 WHERE vault_ref = ?1",
                params![old_ref, new_ref],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn put_peer_sync_state(
        &self,
        entity_type: &str,
        entity_id: &str,
        digest: &str,
        payload: &str,
    ) -> Result<()> {
        let now = crate::now_millis();
        let guard = self.guard()?;
        guard.execute(
            "INSERT INTO peer_sync_state (entity_type, entity_id, digest, payload, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(entity_type, entity_id) DO UPDATE SET \
               digest = excluded.digest, payload = excluded.payload, updated_at = excluded.updated_at",
            params![entity_type, entity_id, digest, payload, now],
        )?;
        Ok(())
    }

    pub fn all_peer_sync_state(&self) -> Result<Vec<(String, String, String, String)>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT entity_type, entity_id, digest, payload FROM peer_sync_state \
             ORDER BY entity_type, entity_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn put_peer_conflict(&self, conflict: &PeerConflict) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "DELETE FROM peer_conflict WHERE entity_type = ?1 AND entity_id = ?2",
            params![conflict.entity_type, conflict.entity_id],
        )?;
        guard.execute(
            "INSERT INTO peer_conflict \
             (id, entity_type, entity_id, base_payload, local_payload, remote_payload, source_peer, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                conflict.id,
                conflict.entity_type,
                conflict.entity_id,
                conflict.base_payload,
                conflict.local_payload,
                conflict.remote_payload,
                conflict.source_peer,
                conflict.created_at,
            ],
        )?;
        Ok(())
    }

    pub fn list_peer_conflicts(&self) -> Result<Vec<PeerConflict>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT id, entity_type, entity_id, base_payload, local_payload, remote_payload, source_peer, created_at \
             FROM peer_conflict ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], read_peer_conflict)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn get_peer_conflict(&self, id: &str) -> Result<Option<PeerConflict>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT id, entity_type, entity_id, base_payload, local_payload, remote_payload, source_peer, created_at \
             FROM peer_conflict WHERE id = ?1",
        )?;
        Ok(stmt.query_row(params![id], read_peer_conflict).optional()?)
    }

    pub fn delete_peer_conflict(&self, id: &str) -> Result<bool> {
        let guard = self.guard()?;
        let removed = guard.execute("DELETE FROM peer_conflict WHERE id = ?1", params![id])?;
        Ok(removed > 0)
    }

    pub fn record_usage_tokens(
        &self,
        usage_id: &str,
        cached_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        generation_ms: Option<u64>,
    ) -> Result<()> {
        let guard = self.guard()?;
        guard.execute(
            "INSERT INTO usage_tokens (usage_id, cached_tokens, cache_write_tokens, generation_ms, \
             created_at) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(usage_id) DO UPDATE SET cached_tokens = excluded.cached_tokens, \
             cache_write_tokens = excluded.cache_write_tokens, generation_ms = excluded.generation_ms",
            params![
                usage_id,
                cached_tokens,
                cache_write_tokens,
                generation_ms,
                Millis::now().as_millis(),
            ],
        )?;
        Ok(())
    }

    pub fn usage_tokens(&self, usage_id: &str) -> Result<Option<UsageTokenBreakdown>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT cached_tokens, cache_write_tokens, generation_ms FROM usage_tokens \
             WHERE usage_id = ?1",
        )?;
        let mut rows = stmt.query_map(params![usage_id], |row| {
            Ok(UsageTokenBreakdown {
                cached_tokens: row.get::<_, Option<i64>>(0)?.map(|v| v as u64),
                cache_write_tokens: row.get::<_, Option<i64>>(1)?.map(|v| v as u64),
                generation_ms: row.get::<_, Option<i64>>(2)?.map(|v| v as u64),
            })
        })?;
        match rows.next() {
            Some(row) => Ok(Some(row?)),
            None => Ok(None),
        }
    }
}

const AGGREGATE_COLUMNS: &str = "COUNT(*), COALESCE(SUM(prompt_tokens), 0), \
     COALESCE(SUM(completion_tokens), 0), COALESCE(SUM(duration_ms), 0), \
     COALESCE(MAX(duration_ms), 0)";

const OCCURRED_RANGE: &str = "occurred_at >= ?1 AND occurred_at < ?2";

fn aggregate_from(row: &rusqlite::Row<'_>, offset: usize) -> rusqlite::Result<UsageAggregate> {
    fn cell(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<u64> {
        let value: Option<i64> = row.get(idx)?;
        Ok(value.map_or(0, |v| u64::try_from(v).unwrap_or(0)))
    }

    Ok(UsageAggregate {
        requests: cell(row, offset)?,
        prompt_tokens: cell(row, offset + 1)?,
        completion_tokens: cell(row, offset + 2)?,
        total_duration_ms: cell(row, offset + 3)?,
        max_duration_ms: cell(row, offset + 4)?,
    })
}

fn configure(conn: &mut Connection, file_backed: bool) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if file_backed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::Store(format!(
                "journal_mode is {mode:?} after requesting WAL; refusing to open the store in a \
                 mode where readers and writers block each other"
            )));
        }
    }
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |row| row.get(0))?;
    if foreign_keys != 1 {
        return Err(Error::Store(
            "foreign_keys could not be enabled on this connection".into(),
        ));
    }
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<()> {
    let current: u32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if (current as usize) > MIGRATIONS.len() {
        return Err(Error::Store(format!(
            "database schema version {current} is newer than this build supports ({SCHEMA_VERSION}); \
             refusing to open it rather than run a migration set this build does not have — \
             upgrade the binary, or move the file aside to start fresh"
        )));
    }
    if (current as usize) == MIGRATIONS.len() {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let current: u32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if (current as usize) >= MIGRATIONS.len() {
        return Ok(());
    }
    set_user_version(&tx, 0)?;
    let mut applied = current;
    for (offset, migration) in MIGRATIONS[(current as usize)..].iter().enumerate() {
        if (current as usize) + offset == 6 && table_has_column(&tx, "account_spend", "cost_cents")?
        {
        } else if (current as usize) + offset == 7
            && table_has_column(&tx, "account_spend", "model")?
        {
        } else if (current as usize) + offset == 8
            && table_has_column(&tx, "gpu_usage", "account_id")?
        {
        } else {
            tx.execute_batch(migration)?;
        }
        applied += 1;
        set_user_version(&tx, applied)?;
    }
    tx.commit()?;
    Ok(())
}

fn table_has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let columns = statement.query_map([], |row| row.get::<_, String>(1))?;
    for column_name in columns {
        if column_name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn set_user_version(conn: &Connection, version: u32) -> Result<()> {
    conn.pragma_update(None, "user_version", 0u32)?;
    conn.pragma_update(None, "user_version", version)?;
    Ok(())
}
