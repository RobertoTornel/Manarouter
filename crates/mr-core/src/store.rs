//! The runtime store: SQLite for everything the router must still know after a restart.
//!
//! ## What lives here — and what deliberately does not
//!
//! * **Usage records** — which account served which model, how many prompt and completion tokens
//!   the upstream reported, how long it took, and which hedge participant won and which lost.
//! * **Account health** — the cooldown state machine, its reset instant, its consecutive-failure
//!   counter and its transient/permanent failure classification, so a permanently rejected
//!   account is not retried forever.
//! * **OAuth credential metadata** — credential id, platform, the vault reference, scopes, expiry
//!   and a single-use marker. **Never a token value**: the access and refresh tokens live
//!   encrypted in the vault (`crate::secret`), and this table only ever names their id.
//!   `docs/21-security.md` §3 makes "a leaked database file contains no credential material" a
//!   testable claim, and a test below reads the raw database bytes to check it.
//! * **An `oplog`** — the append-only write log that v2 cross-instance sync will replay
//!   (`plan.md` §18). v1 writes it from day one and only ever counts its pending rows.
//!
//! The *authored* configuration (providers, accounts, combos) is **not** here: that is JSON the
//! operator can hand-edit, kept in `config.json` so the database is never the only description of
//! the routing policy. This file is pure runtime state, so a corrupted or deleted database costs
//! history and cooldowns, never the configuration.
//!
//! ## The four v2 invariants, enforced from the first migration
//!
//! 1. Every row is keyed by a UUIDv7 string (`crate::ids::new_id`), never an autoincrement, so two
//!    instances can merge without id collisions.
//! 2. Every row carries `created_at`/`updated_at` (milliseconds since the epoch, UTC) and a
//!    monotonic `revision`, both maintained here — the repository layer is the only writer
//!    (`plan.md` §18 invariant 4), which is the choke point a replication log hooks into.
//! 3. Removal is a `deleted_at` **tombstone**, never `DELETE FROM …`. A hard delete is
//!    indistinguishable from "the peer never had it": if instance A deletes a credential and
//!    instance B never had one, replaying nothing keeps B's copy alive forever, silently. A
//!    tombstone is an event with a timestamp, so a merge can tell "removed" from "never existed"
//!    and the losing value stays visible instead of being silently lost (`plan.md` §18
//!    invariant 2).
//! 4. Timestamps are milliseconds (`crate::ids::Millis`) because quota windows are minutes long
//!    and latency reporting needs sub-second resolution — seconds would make a hedge race and its
//!    usage row disagree about when things happened.
//!

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::restrict_directory;
use crate::dialect::AccountState;
use crate::error::{Error, Result};
use crate::ids::{new_id, AccountId, Millis, OAuthCredentialId, Revision};
use crate::secret::looks_like_a_credential;
use crate::SCHEMA_VERSION;

/// How long a connection waits for a lock held by another process before failing.
///
/// The conductor and the panel are separate processes over the same file; without a timeout the
/// loser of a write race gets an immediate `SQLITE_BUSY` and the operator sees a random
/// "database is locked" error. This bounds the wait, it does not change who wins: SQLite's
/// locking guarantees the write is either applied or not, never half-applied.
const BUSY_TIMEOUT: Duration = Duration::from_millis(5_000);

/// Every migration this build knows how to apply, in order.
///
/// The migration for schema version *n* lives at index *n − 1*, and `PRAGMA user_version` holds
/// how many have already been applied, so the runner is simply `migrations[user_version..]`.
///
/// Each migration must be **idempotent** (`IF NOT EXISTS`): the version bump rides in the same
/// transaction as the migration it names, but if a future edit ever splits them, a re-run after a
/// crash must not fail — a migration that errors on its second attempt bricks `open` for a
/// database whose contents are actually fine.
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

/// Schema v1: four tables, their indexes, and the revision/tombstone columns every row carries
/// for v2 sync (see the module docs).
///
/// ### Why the `oplog` is written now, in v1, when v1 only counts it
///
/// The oplog is append-only history of every mutation: `(entity, id, revision, op, updated_at,
/// payload_hash)`. v2 cross-instance sync replays it. If v1 did not write it, then at v2 the
/// router would face a **backfill**: invent history it never kept, which means guessing revisions
/// and timestamps for every existing row — or shipping a sync that treats every record as "new",
/// so the first sync between two instances duplicates or clobbers work that was already done.
/// Writing one small append-only row per mutation from day one costs microseconds today and is
/// the difference between a sync layer with provenance and one that starts amnesia-struck.
///
/// The oplog stores a **hash** of the payload, not the payload: it cannot leak a secret to a peer,
/// and the losing value of a merge is already retained by the tombstone/revision columns of the
/// row itself. v1 reads this table for exactly one thing: [`Store::pending_changes`].
///
/// Usage rows are deliberately **not** oplogged: usage is instance-local telemetry (each instance
/// has its own traffic; replicating it would attribute requests to machines that never served
/// them), and `plan.md` §18 scopes sync to credentials, combos and settings. Every sync-relevant
/// entity is logged.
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

/// Schema v2: the per-key usage ledger and the provider quota cache.
///
/// ### Two new tables, not an `ALTER`
///
/// `ALTER TABLE ... ADD COLUMN` is **not idempotent** in SQLite — running it twice fails with
/// "duplicate column name" — and the migration runner's invariant is that a re-run after a crash
/// must never fail. A migration that errors on its second attempt bricks `open` for a database
/// whose contents are actually fine. So v2 adds tables rather than columns.
///
/// ### `key_usage` is a ledger, not a counter
///
/// Each row is one request's token spend, stamped with when it happened. A stored counter plus a
/// `window_started_at` would be a **tumbling** window: it resets mid-traffic and silently hands
/// back quota the operator has already spent. Rolling windows need the history, so the history is
/// what is kept.
///
/// ### `provider_quota_state` is a cache, not a source of truth
///
/// The provider's own quota is fetched over the network and is only as fresh as the last fetch.
/// Rows are keyed by `(provider_id, account_id)` and carry the fetched payload verbatim, so the
/// panel can show the last known state without a network call.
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

/// Schema v3: the per-usage token side table.
///
/// `usage` carries prompt and completion tokens. This table carries what the *provider* reported
/// about those tokens — how many were served from the prompt cache, how many the request wrote
/// into the cache, and how long the generation window was — because those numbers are not
/// available for every provider and are needed to divide tokens by time honestly.
///
/// It is a side table rather than more columns on `usage` for the same reason v2 used new tables:
/// `ALTER TABLE ... ADD COLUMN` is not idempotent, and the migration runner must survive a
/// re-run.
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

/// Schema v4: the byte counts of one request, beside its usage row.
///
/// The relay observes two facts about every metered request without doing any arithmetic: how
/// many bytes the request body was, and how many bytes the response was. Those two numbers are
/// what the *panel* process turns into a token estimate when the provider reported no counts of
/// its own — the division happens there, off the router's request path, and the rule both sides
/// share lives in `mr_core::usage`.
///
/// The counts are kept in a **side table** rather than as two more columns on `key_usage` for the
/// same reason v2 used new tables instead of `ALTER TABLE ... ADD COLUMN`: the migration runner's
/// invariant is that a re-run after a crash must not fail, and adding a column is not idempotent.
///
/// A missing column is `NULL` here, which means "the relay did not observe it" — never "zero".
const MIGRATION_V4: &str = r#"
CREATE TABLE IF NOT EXISTS key_usage_bytes (
    usage_id       TEXT PRIMARY KEY,
    request_bytes  INTEGER,
    response_bytes INTEGER,
    created_at     INTEGER NOT NULL
);

CREATE INDEX IF NOT EXISTS key_usage_bytes_by_usage ON key_usage_bytes(usage_id);
"#;

/// Schema v5: self-hosted GPU billing, stored beside a key usage row.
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

/// Schema v6: what each account has spent, against the windows the operator declared.
///
/// A declared quota window needs a history to be measured against, and the history cannot be a
/// copy of `key_usage` — that table is keyed by client key, so an account's spend drawn from it
/// would lose the account each row was spent on. One row per dialled account, appended once, is
/// the whole ledger: rolling windows need the events themselves, not a counter that would reset
/// and hand back quota the operator has already spent.
///
/// Token columns are nullable for exactly the reason `usage` makes them nullable: a response that
/// reported no counts is an unknown spend, and a stored zero would make `SUM` under-report. A
/// missing row after a rebuild is a known-zero window, not an unknown one.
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

/// Schema v7 adds the upstream-reported spend to `account_spend`, in US cents. The column is
/// nullable for the same reason the token columns are: an upstream that reports no cost is an
/// unknown spend, and a stored zero would under-report a money window.
const MIGRATION_V7: &str = r#"
ALTER TABLE account_spend ADD COLUMN cost_cents INTEGER;
"#;

/// Schema v8 adds the model a spend row was dialled with to `account_spend`.
///
/// The column is nullable for the reason every added column here is nullable — `ALTER TABLE
/// ADD COLUMN` is not idempotent, and a pre-v8 row has no model to invent — and `NULL` reads as
/// "unknown model", not "no model": in the pool arithmetic that credits the event to *every* pool
/// rather than to none, because under-attribution is the direction that spends an operator's real
/// allowance. The one consumer today is the Antigravity spend pools (`SpendPool`), which cannot
/// be measured from the provider's own aggregate report and need to know which model each dial
/// served; a row recorded before this migration simply under-parks those pools until it ages out
/// of the longest window.
const MIGRATION_V8: &str = r#"
ALTER TABLE account_spend ADD COLUMN model TEXT;
"#;

/// Schema v9 records which rental account served each GPU-billed request.
///
/// A rental deployment fronts several accounts as one provider, and the ledger until now
/// recorded only the provider, so an account's share of the spend could not be reported — and
/// a per-account allowance could not be enforced. Nullable, because a request that predates
/// the column, or one whose account the caller did not know, is an *unknown* attribution, not
/// a zero: sums keep counting it, attribution lists simply leave it out.
const MIGRATION_V9: &str = r#"
ALTER TABLE gpu_usage ADD COLUMN account_id TEXT;
"#;

/// Schema v10 adds peer-to-peer sync base digests and durable operator-resolved conflict records.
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

/// Compile-time guarantee that every migration has a schema version and vice versa.
///
/// A mismatch is a programmer error, not a runtime condition, so the compiler catches it rather
/// than a panic on the open path — this build must never open a database whose version it cannot
/// account for.
const _: () = assert!(
    MIGRATIONS.len() == SCHEMA_VERSION as usize,
    "MIGRATIONS and SCHEMA_VERSION must be bumped together"
);

// -------------------------------------------------------------------------------------------------
// Failure classification
// -------------------------------------------------------------------------------------------------

/// How an account attempt failed, which decides whether it is ever tried again automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FailureKind {
    /// The upstream said "later": a timeout, a 5xx, a 429. Retry after a cooldown.
    Transient,
    /// The credential itself is refused: a 401 that survived a refresh, a revoked grant, an
    /// account removed from the plan. Retrying this forever would burn latency on an answer that
    /// will not change until a human intervenes — the classification exists so that "permanent"
    /// maps to a state with **no** reset instant and therefore no automatic retry.
    Permanent,
}

impl FailureKind {
    /// The stable string stored in the database.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Permanent => "permanent",
        }
    }

    /// Parse the stored string; `None` for anything else.
    ///
    /// An unknown value can only mean corruption (a newer build is refused at `open`), and it
    /// must surface as an error rather than being silently classified as retryable:
    /// misclassifying a permanent failure as transient is exactly the "retried forever" bug this
    /// enum exists to prevent.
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

// -------------------------------------------------------------------------------------------------
// Account health
// -------------------------------------------------------------------------------------------------

/// The persisted health of one account: its state, when it may be tried again, and how it failed.
///
/// This is the row the scheduler reads so a rate-limited account is skipped until its reset and a
/// permanently dead one is skipped until an operator looks at it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountHealth {
    /// The account this describes.
    pub account_id: AccountId,
    /// Current state (`ready`, `backoff`, `auth-failed`, …), from the config vocabulary.
    pub state: AccountState,
    /// When the cooldown expires, or `None` when there is no scheduled retry.
    ///
    /// `None` on a *failure* row means permanent: nothing re-arms it automatically, which is how
    /// a rejected OAuth grant stops being retried forever. `None` on a `ready` row simply means
    /// "no cooldown".
    pub reset_at: Option<Millis>,
    /// Failures since the last success. The panel's "flapping account" warning reads this; it
    /// resets only on a success, never on time passing (an account that fails every other hour
    /// must not look healthy just because its cooldowns expired).
    pub consecutive_failures: u32,
    /// Whether the last failure was transient or permanent.
    pub last_failure_kind: Option<FailureKind>,
    /// Short human-readable reason (HTTP status, provider error code) for the panel.
    pub last_failure_reason: Option<String>,
    /// When this row was first created.
    pub created_at: Millis,
    /// Last write, per `plan.md` §18 invariant 2.
    pub updated_at: Millis,
    /// Monotonic revision, bumped by every write through the repository layer.
    pub revision: Revision,
    /// Tombstone instant; the row is kept so a sync peer can see the removal.
    pub deleted_at: Option<Millis>,
}

impl AccountHealth {
    /// Whether a cooldown has elapsed as of `now` — i.e. the scheduler may probe again.
    ///
    /// A row with `reset_at: None` is never due. That is the permanent-failure path: an
    /// `AuthFailed` account stays out of rotation until a human or a successful token refresh
    /// writes a new state, instead of being re-probed until the end of time.
    pub fn retry_due(&self, now: Millis) -> bool {
        self.deleted_at.is_none() && self.reset_at.is_some_and(|at| at <= now)
    }
}

/// One row of [`AccountHealth`] as SQLite holds it: strings and integers, no interpretation.
///
/// Kept separate from the typed struct so a parse failure is reported as [`Error::Store`] with
/// the offending value, not swallowed inside a rusqlite conversion error.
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
            // A negative or absurd streak can only come from a corrupted row; clamp rather than
            // let a wrapped integer display as "four billion failures".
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

/// Parse an [`AccountState`] from its stable string form (`AccountState::as_str`).
fn parse_state(s: &str) -> Result<AccountState> {
    match s {
        "ready" => Ok(AccountState::Ready),
        "disabled" => Ok(AccountState::Disabled),
        "rate-limited" => Ok(AccountState::RateLimited),
        "backoff" => Ok(AccountState::Backoff),
        "auth-failed" => Ok(AccountState::AuthFailed),
        "quota-exhausted" => Ok(AccountState::QuotaExhausted),
        // A newer build cannot have written this — `open` refuses newer schema versions — so an
        // unknown state is corruption, and defaulting it to `Ready` would route live traffic at a
        // broken account. Fail the read instead: a visible error beats a silent wrong answer.
        other => Err(Error::Store(format!("unknown account state {other:?}"))),
    }
}

/// The `account_health` columns, in the order [`row_to_raw_account`] reads them.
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

/// What changed about an account, so all three entry points share one write path — and one
/// oplog-append path. A write that bypassed this enum would bypass the log, and a gap in the log
/// is a silent divergence between instances in v2.
enum AccountChange {
    /// An attempt failed: bump the streak, classify, and arm (or deliberately do not arm) a
    /// cooldown.
    Failure {
        kind: FailureKind,
        reason: String,
        cooldown_millis: i64,
    },
    /// An attempt succeeded: usable again, streak over, failure fields cleared.
    Success,
    /// An explicit state change — operator disable, a 429 with `retry-after`, a quota reset.
    SetState {
        state: AccountState,
        reset_at: Option<Millis>,
    },
}

// -------------------------------------------------------------------------------------------------
// Usage
// -------------------------------------------------------------------------------------------------

/// One request, recorded after the upstream call finished.
///
/// Built on the request path but written by the writer thread. `prompt_tokens` and
/// `completion_tokens` are both optional because a streamed response may report none: the relay
/// sees `usage` in the final SSE frame only if the upstream chose to send one. A type that forced
/// `0` would conflate "reported zero tokens" with "reported nothing", and quota math that
/// silently treats unknown as zero under-reports real consumption.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    /// UUIDv7, minted once. Usage rows are never updated, so the id never changes either.
    pub id: String,
    /// Which account served (or was debited for) the request. Quota attribution keys on this.
    pub account_id: AccountId,
    /// The model as the client asked for it — a combo name or `provider/model`.
    pub model: String,
    /// Prompt tokens, or `None` when the upstream did not report any.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens, or `None` when the upstream did not report any.
    pub completion_tokens: Option<u64>,
    /// How long the upstream call took, in milliseconds.
    pub duration_ms: u64,
    /// Which hedge participant won: the combo-step index (as in `HedgeSpec::participants`) whose
    /// reply was committed to the client, or `None` when the request was not part of a race.
    pub winner_step: Option<u16>,
    /// The participants that lost the race.
    ///
    /// Recorded alongside the winner because a loser is not free: under
    /// `winner_metric = first_complete_token` every loser has already produced billable output,
    /// and reconciliation has to account for tokens no client ever saw (`docs/07-hedged-race.md`).
    pub loser_steps: Vec<u16>,
    /// When the request happened, in milliseconds since the epoch.
    pub occurred_at: Millis,
}

impl UsageRecord {
    /// A record with a fresh UUIDv7 id and the current timestamp.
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

    /// Set the token counts the upstream actually reported; `None` stays "unknown".
    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    /// Record which participant won and which lost.
    pub fn with_hedge(mut self, winner: Option<u16>, losers: Vec<u16>) -> Self {
        self.winner_step = winner;
        self.loser_steps = losers;
        self
    }

    /// Pin the timestamp — for tests, and for replaying a record captured earlier.
    pub fn at(mut self, at: Millis) -> Self {
        self.occurred_at = at;
        self
    }
}

/// One row of [`UsageRecord`] as SQLite holds it, before parsing.
#[derive(Debug)]
// The four audit columns are selected and bound but never read back into the typed record: they
// exist for the sync protocol in `docs/22-sync-design.md`, which reads them through its own query.
// Silencing this here is deliberate — removing the fields would silently change `USAGE_COLUMNS` and
// therefore the column order that `row_to_raw_usage` indexes by position.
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
        // A negative token count is not "unknown", it is corruption — and wrapping it into a
        // huge unsigned value would poison every sum built on this table in a way no later query
        // could detect. Unknown and corrupt both fold to `None`.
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

/// The `usage` columns, in the order [`row_to_raw_usage`] reads them.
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

/// One self-hosted endpoint billing record, persisted independently of public token rates.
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

/// A compact aggregate of self-hosted endpoint GPU billing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuUsageAggregate {
    pub requests: u64,
    pub gpu_seconds: f64,
    pub cost_usd: f64,
}

/// Aggregates over a time range, computed by SQLite in a single pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageAggregate {
    /// Number of recorded requests in the range.
    pub requests: u64,
    /// Sum of *reported* prompt tokens. Requests that reported none contribute nothing: a `NULL`
    /// is unknown, so this struct reports sums and counts but no per-request average — an
    /// average would need a denominator of "requests that reported tokens", which would be
    /// silently wrong if folded into `requests`.
    pub prompt_tokens: u64,
    /// Sum of reported completion tokens.
    pub completion_tokens: u64,
    /// Total upstream time, for "where did the latency go" panels.
    pub total_duration_ms: u64,
    /// The slowest single request in the range.
    pub max_duration_ms: u64,
}

/// An aggregate grouped by one key: an account id or a model name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageGroup {
    /// The account id or model name this row covers.
    pub key: String,
    /// The aggregates for that key.
    pub totals: UsageAggregate,
}

// -------------------------------------------------------------------------------------------------
// Per-key usage ledger
// -------------------------------------------------------------------------------------------------

/// One request's token spend, attributed to a client key.
///
/// This is an immutable ledger row: it is written once, when the request finishes, and never
/// updated. Rolling windows are computed from it, which is what makes them *rolling* — a window
/// that started at 09:00 does not forget what happened at 08:55 when it is read at 09:30.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageRecord {
    /// The row id (a UUIDv7 string).
    pub id: String,
    /// The client key that made the request.
    pub client_key_id: String,
    /// Prompt tokens the upstream reported, if it reported any.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the upstream reported, if it reported any.
    pub completion_tokens: Option<u64>,
    /// When the request happened, in milliseconds since the epoch.
    pub occurred_at: Millis,
    /// When the row was written, in milliseconds since the epoch.
    pub created_at: Millis,
    /// How many bytes the request body was, when the relay observed it.
    ///
    /// This is a *measurement*, not a token count: the relay counts bytes on the request path
    /// because counting bytes is not arithmetic, and the panel process turns it into an estimate
    /// later. `None` means "not observed" — never zero.
    pub request_bytes: Option<u64>,
    /// How many bytes the response was, when the relay observed it.
    ///
    /// `None` means "not observed" — a request that failed before the response body existed has no
    /// response size, and saying "0 bytes" would be a claim about a response that never came.
    pub response_bytes: Option<u64>,
    /// Prompt tokens the provider served from its cache, if it reported any.
    pub cached_tokens: Option<u64>,
    /// Prompt tokens the provider wrote into its cache, if it reported any.
    pub cache_write_tokens: Option<u64>,
    /// How long the provider spent generating, if the stream revealed it.
    ///
    /// This is what tokens-per-second divides by. `None` means "the window was never observed", and
    /// [`crate::usage::tokens_per_second`] then declines to state a rate rather than inventing one.
    pub generation_ms: Option<u64>,
}

impl KeyUsageRecord {
    /// Build a record for a key, stamping it with the current time.
    ///
    /// The id is a fresh UUIDv7, so two concurrent requests for the same key never collide.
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

    /// Attach the tokens the upstream reported.
    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    /// Attach the provider's cache split and the generation window, when it reported them.
    ///
    /// Each is independently optional: a provider that reports cached tokens but no timing leaves
    /// `generation_ms` `None`, so a rate is declined rather than computed from a guess.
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

    /// Attach the byte counts the relay observed.
    ///
    /// These are the raw measurements; the token estimate they imply is the panel's business, and
    /// the ledger keeps saying only what was actually observed.
    pub fn with_bytes(mut self, request: Option<u64>, response: Option<u64>) -> Self {
        self.request_bytes = request;
        self.response_bytes = response;
        self
    }

    /// Move the occurrence time, for a caller that already knows when the request happened.
    pub fn at(mut self, at: Millis) -> Self {
        self.occurred_at = at;
        self
    }
}

/// The byte counts the relay observed for one request.
///
/// Both fields are optional and mean exactly what they say: `None` is "the relay did not observe
/// it", never "zero". A request that never reached the upstream has no response size, and a
/// response of no bytes at all is a different fact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageBytes {
    /// How many bytes the request body was.
    pub request_bytes: Option<u64>,
    /// How many bytes the response was.
    pub response_bytes: Option<u64>,
}

/// One row of the per-key ledger, as the panel reads it.
///
/// The token columns are what the provider reported and nothing else: `NULL` means the provider
/// said nothing. The byte columns are what the relay measured. Turning the second into the first
/// is the panel's job, and the panel marks the result as an estimate when it does it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyUsageRow {
    /// The row id (a UUIDv7 string).
    pub id: String,
    /// The client key that made the request.
    pub client_key_id: String,
    /// Prompt tokens the upstream reported, if it reported any.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the upstream reported, if it reported any.
    pub completion_tokens: Option<u64>,
    /// When the request happened, in milliseconds since the epoch.
    pub occurred_at: Millis,
    /// When the row was written, in milliseconds since the epoch.
    pub created_at: Millis,
    /// How many bytes the request body was, when the relay observed it.
    pub request_bytes: Option<u64>,
    /// How many bytes the response was, when the relay observed it.
    pub response_bytes: Option<u64>,
    /// Prompt tokens served from the provider's cache, if reported.
    pub cached_tokens: Option<u64>,
    /// Prompt tokens written into the provider's cache, if reported.
    pub cache_write_tokens: Option<u64>,
    /// How long the provider spent generating, if observed.
    pub generation_ms: Option<u64>,
}

/// The token totals of one key over one window.
///
/// The three sums are kept separate rather than added together because the two limits are
/// different: a request cap counts *requests*, and a token cap counts tokens. A window that
/// collapsed them into one number could not answer either question.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyWindowUsage {
    /// Number of requests recorded in the window.
    pub requests: u64,
    /// Prompt tokens in the window.
    pub prompt_tokens: u64,
    /// Completion tokens in the window.
    pub completion_tokens: u64,
}

impl KeyWindowUsage {
    /// Prompt plus completion tokens.
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

// -------------------------------------------------------------------------------------------------
// The per-usage token side table
// -------------------------------------------------------------------------------------------------

/// The token breakdown a provider reported for one request.
///
/// Every field is optional: a provider that reports cached tokens but not a generation window
/// leaves that field `None` rather than inventing a zero. `None` means "not reported"; `Some(0)`
/// means "reported as zero".
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTokenBreakdown {
    /// Tokens served from the prompt cache.
    pub cached_tokens: Option<u64>,
    /// Tokens the request wrote into the prompt cache.
    pub cache_write_tokens: Option<u64>,
    /// How long the generation window was, in milliseconds.
    pub generation_ms: Option<u64>,
}

// -------------------------------------------------------------------------------------------------
// Peer sync conflict queue
// -------------------------------------------------------------------------------------------------

/// A stored peer-to-peer sync conflict awaiting an operator decision in the panel.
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

// -------------------------------------------------------------------------------------------------
// Provider quota cache
// -------------------------------------------------------------------------------------------------

/// The last known quota state of one provider account.
///
/// The provider's quota is fetched over the network, so this is a **cache**: it is exactly as
/// fresh as `fetched_at` says, and the panel must present it as such. The payload is the
/// serialized fetch result, stored verbatim so a panel change does not need a migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderQuotaState {
    /// The provider this belongs to.
    pub provider_id: String,
    /// The account within that provider.
    pub account_id: AccountId,
    /// When the fetch happened, in milliseconds since the epoch.
    pub fetched_at: Millis,
    /// Where the numbers came from (`provider`, `manual`, …).
    pub source: String,
    /// The serialized fetch result.
    pub payload: String,
    /// When the row was first written.
    pub created_at: Millis,
    /// When the row was last updated.
    pub updated_at: Millis,
}

impl ProviderQuotaState {
    /// Build a cache row, stamped with the current time.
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

// -------------------------------------------------------------------------------------------------
// Per-account spend ledger
// -------------------------------------------------------------------------------------------------

/// One request's spend, attributed to the account that served it.
///
/// Appended once when the relay dials the account, and updated once when the upstream's reported
/// counts arrive — a dialled request is a fact about the account immediately, while its token cost
/// is unknown until the reply. The row is keyed by its request id, so recording the dial and then
/// settling the same request touches one row rather than two tables.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountSpendRecord {
    /// The row id (a UUIDv7 string). One per dialled request.
    pub id: String,
    /// The provider the account belongs to.
    pub provider_id: String,
    /// The account that was dialled.
    pub account_id: AccountId,
    /// Prompt tokens the upstream reported, if it reported any.
    pub prompt_tokens: Option<u64>,
    /// Completion tokens the upstream reported, if it reported any.
    pub completion_tokens: Option<u64>,
    /// Upstream-reported spend in US cents, if it reported any.
    pub cost_cents: Option<u64>,
    /// The model the request was dialled with, when the caller knew it.
    ///
    /// `None` is "unknown", never "no model": the pool arithmetic credits an unknown-model row
    /// to every pool, so a generic window is unaffected and a pooled one may park early rather
    /// than under-count.
    pub model: Option<String>,
    /// When the request was dialled, in milliseconds since the epoch.
    pub occurred_at: Millis,
    /// When the row was written, in milliseconds since the epoch.
    pub created_at: Millis,
}

impl AccountSpendRecord {
    /// A request dialled at `occurred_at`, with no reported tokens yet.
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

    /// Attach the token counts the upstream reported.
    pub fn with_tokens(mut self, prompt: Option<u64>, completion: Option<u64>) -> Self {
        self.prompt_tokens = prompt;
        self.completion_tokens = completion;
        self
    }

    /// Attach the upstream-reported spend in US cents.
    pub fn with_cost_cents(mut self, cost_cents: Option<u64>) -> Self {
        self.cost_cents = cost_cents;
        self
    }

    /// Attribute the dial to the model it was about.
    ///
    /// The pooled windows read this off the ledger row, so a writer that knows the model must
    /// say so: an unattributed row is charged to every pool.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }
}

impl Store {
    /// Append one dialled request to the per-account spend ledger.
    ///
    /// The request counts the moment the relay chooses the account, not when the answer arrives:
    /// a refusal still spent a request against the plan, and counting only fulfilled requests
    /// would let a dead account be dialled without limit. Re-recording the same id is a no-op
    /// (`ON CONFLICT DO NOTHING`), which makes a retry safe.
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

    /// Attach the upstream's reported token counts to the spend row for one request.
    ///
    /// Idempotent in the useful direction: a second answer carrying the same counts replaces them
    /// rather than adding a second row, so a reply that streams its usage in pieces cannot
    /// double-count. Counts that are unknown stay unknown: a `None` field is left as it was
    /// instead of being written as zero.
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

    /// The spend events of one account at or after `since_ms`, oldest first.
    ///
    /// Oldest first so a rolling window's recovery can walk the order that matters; the caller
    /// filters to the window it cares about.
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
        let rows = stmt.query_map(params![account_id, since_ms], |row| {
            let prompt: Option<i64> = row.get(0)?;
            let completion: Option<i64> = row.get(1)?;
            let cost: Option<i64> = row.get(2)?;
            let model: Option<String> = row.get(3)?;
            let occurred_at: i64 = row.get(4)?;
            Ok(crate::account_quota::SpendEvent {
                at_ms: u64::try_from(occurred_at).unwrap_or(0),
                input_tokens: prompt.and_then(|v| u64::try_from(v).ok()),
                output_tokens: completion.and_then(|v| u64::try_from(v).ok()),
                cost_cents: cost.and_then(|v| u64::try_from(v).ok()),
                model,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The spend events of every account of one provider at or after `since_ms`, grouped by account.
    ///
    /// One query for the quota page, which renders every account on a provider at once rather than
    /// one at a time.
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
            let account: String = row.get(0)?;
            let prompt: Option<i64> = row.get(1)?;
            let completion: Option<i64> = row.get(2)?;
            let cost: Option<i64> = row.get(3)?;
            let model: Option<String> = row.get(4)?;
            let occurred_at: i64 = row.get(5)?;
            Ok((
                AccountId::from_raw(account),
                crate::account_quota::SpendEvent {
                    at_ms: u64::try_from(occurred_at).unwrap_or(0),
                    input_tokens: prompt.and_then(|v| u64::try_from(v).ok()),
                    output_tokens: completion.and_then(|v| u64::try_from(v).ok()),
                    cost_cents: cost.and_then(|v| u64::try_from(v).ok()),
                    model,
                },
            ))
        })?;
        let mut out: std::collections::BTreeMap<AccountId, Vec<crate::account_quota::SpendEvent>> =
            std::collections::BTreeMap::new();
        for row in rows {
            let (account, event) = row?;
            out.entry(account).or_default().push(event);
        }
        Ok(out)
    }

    /// Delete ledger rows that happened before `before`, returning how many were removed.
    ///
    /// The ledger grows with traffic, so it needs a retention policy. Retention is by dial time,
    /// not by write time: a row settled late about an old request is still old.
    pub fn prune_account_spend(&self, before: Millis) -> Result<u64> {
        let guard = self.guard()?;
        let removed = guard.execute(
            "DELETE FROM account_spend WHERE occurred_at < ?1",
            params![before.as_millis()],
        )?;
        Ok(u64::try_from(removed).unwrap_or(0))
    }
}

// -------------------------------------------------------------------------------------------------
// OAuth credential metadata
// -------------------------------------------------------------------------------------------------

/// The stored *metadata* of one OAuth credential set — never the tokens themselves.
///
/// The access and refresh tokens are in the vault under `vault_ref` (`docs/21-security.md` §3:
/// a leaked database file must contain no credential material). This table is what the panel and
/// the refresh scheduler need to find, refresh and expire credentials without ever holding a key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthCredentialRecord {
    /// UUIDv7 credential id; stable across export and import so two instances merge it as one
    /// record instead of creating a duplicate.
    pub id: OAuthCredentialId,
    /// Which platform this belongs to: `codex`, `copilot`, `antigravity`, …
    pub platform: String,
    /// The vault id the token material is stored under — for example
    /// `provider/openadapter/account/<uuid>`. **Never a token.**
    pub vault_ref: String,
    /// Account label (email, login, `key-3`) shown by the panel.
    pub label: String,
    /// Granted scopes, as returned by the provider.
    pub scopes: Vec<String>,
    /// Access-token expiry, when the provider declared one.
    pub expires_at: Option<Millis>,
    /// Whether this credential may be spent exactly once (an authorization code already
    /// exchanged, a device-code result).
    pub single_use: bool,
    /// When the single-use marker was spent; `None` while it is still usable.
    pub consumed_at: Option<Millis>,
    /// When this row was first created.
    pub created_at: Millis,
    /// The caller's last-write timestamp (informational); the store stamps its own `now` on
    /// write — see [`Store::put_oauth_credential`].
    pub updated_at: Millis,
    /// Monotonic revision.
    pub revision: Revision,
    /// Tombstone instant.
    pub deleted_at: Option<Millis>,
}

impl OAuthCredentialRecord {
    /// A new record pointing at `vault_ref` on `platform`.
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

    /// Set the granted scopes.
    pub fn with_scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }

    /// Set the access-token expiry.
    pub fn with_expiry(mut self, expires_at: Millis) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    /// Mark the credential as single-use.
    pub fn single_use(mut self) -> Self {
        self.single_use = true;
        self
    }

    /// Set the display label.
    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }
}

/// One row of [`OAuthCredentialRecord`] before parsing.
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

/// The `oauth_credential` columns, in the order [`row_to_raw_oauth`] reads them.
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

/// Reject a value that looks like credential material before it can reach a row.
///
/// The store's security posture is "the database contains references, never secrets"
/// (`docs/21-security.md` §3). A field that is itself a token is the mistake a future caller
/// *will* make — "just stuff the refresh token in the ref column for now" — and this turns that
/// mistake into an error at the repository boundary instead of a live key in every database dump,
/// backup and support bundle.
fn reject_credential_material(what: &str, value: &str, id: &str) -> Result<()> {
    if looks_like_a_credential(value) {
        return Err(Error::Store(format!(
            "{what} of credential {id} looks like a token, not a reference; store the token in \
             the vault and keep only its id here (docs/21-security.md §3)"
        )));
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// Oplog
// -------------------------------------------------------------------------------------------------

/// Hex-encoded SHA-256 of a payload — the oplog's representation of *what* changed.
///
/// A hash rather than the value: the log may one day be shipped to a peer or printed in a debug
/// dump, and neither must carry credential material or account labels. Identity is enough for
/// reconciliation ("did both sides see the same write?"), which is all v1 and v2 use it for.
pub fn payload_hash(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Append one oplog entry inside the caller's transaction.
///
/// Called from every write path *before* `commit`, never after: if the log and the write were
/// separate transactions, a crash between them would leave a committed change no sync peer ever
/// learns about — a divergence that surfaces weeks later as a "missing" record nobody can
/// explain. `INSERT OR IGNORE` makes a duplicate append (same entity/id/revision) a no-op instead
/// of an error.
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
    // A revision beyond i64::MAX would mean nine quintillion writes; clamp rather than wrap into
    // a negative key that would collide with the log's earliest entries.
    let revision = i64::try_from(revision).unwrap_or(i64::MAX);
    conn.execute(
        "INSERT OR IGNORE INTO oplog (entity, id, revision, op, updated_at, payload_hash, \
         synced_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
        params![entity, id, revision, op, now.as_millis(), hash],
    )?;
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// The store
// -------------------------------------------------------------------------------------------------

/// The SQLite-backed runtime store.
///
/// Cheap to clone: clones share one connection behind one mutex. A pool was deliberately not
/// used — SQLite allows a single writer at a time regardless, WAL already lets readers run
/// alongside it, and one connection makes the `:memory:` store (where every connection would be a
/// *different* database) work with exactly the same code as a file.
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
    /// Open or create a store at a path.
    ///
    /// Creates missing parent directories with `0700` — the state directory sits next to the
    /// vault, and while the database holds no secrets, its usage history and account labels are
    /// the operator's (`docs/21-security.md` §3). Then configures WAL, a busy timeout and
    /// foreign keys, and runs migrations.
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

    /// Open an in-memory store, for tests and ephemeral state.
    ///
    /// WAL and `synchronous` are file-system concerns and are skipped: an in-memory database has
    /// no journal to put into write-ahead mode, and asking for one just returns `memory`.
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure(&mut conn, false)?;
        migrate(&mut conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: None,
        })
    }

    /// The schema version currently applied.
    pub fn schema_version(&self) -> Result<u32> {
        let guard = self.guard()?;
        let version: u32 = guard.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        Ok(version)
    }

    /// The file this store lives on, or `None` for an in-memory store.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    // -- usage -------------------------------------------------------------------------

    /// Record one usage row synchronously on this thread.
    ///
    /// This is for tests, for import/replay, and for a caller that has already committed to
    /// doing its own I/O.
    pub fn record_usage(&self, record: &UsageRecord) -> Result<()> {
        self.insert_usage_batch(std::slice::from_ref(record))
            .map(|_| ())
    }

    /// Aggregate usage over the half-open range `[from, to)`.
    ///
    /// Half-open on purpose: two adjacent ranges (`[0, x)` and `[x, y)`) then partition the data
    /// exactly, where an inclusive end would double-count the boundary instant under a steady
    /// stream of requests.
    pub fn usage_totals(&self, from: Millis, to: Millis) -> Result<UsageAggregate> {
        let guard = self.guard()?;
        let totals = guard.query_row(
            &format!("SELECT {AGGREGATE_COLUMNS} FROM usage WHERE {OCCURRED_RANGE}"),
            params![from.as_millis(), to.as_millis()],
            |row| aggregate_from(row, 0),
        )?;
        Ok(totals)
    }

    /// Aggregate usage grouped by account over `[from, to)`.
    pub fn usage_by_account(&self, from: Millis, to: Millis) -> Result<Vec<UsageGroup>> {
        self.usage_grouped("account_id", from, to)
    }

    /// Aggregate usage grouped by model over `[from, to)`.
    pub fn usage_by_model(&self, from: Millis, to: Millis) -> Result<Vec<UsageGroup>> {
        self.usage_grouped("model", from, to)
    }

    /// Append one self-hosted GPU billing row.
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

    /// Aggregate self-hosted GPU billing over `[from, to)`.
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

    /// Aggregate self-hosted GPU billing per (provider, model) over `[since_ms, now)`.
    ///
    /// The monthly spend-cap read: the relay asks "how much has this rental deployment's model
    /// already cost this calendar month?" before dialling it, and the conductor asks the same
    /// question for the rentals page. The accounting rules are the ledger's own — rows with a
    /// `NULL` cost contribute zero, and every row after `since_ms` counts once, exactly the
    /// way [`Self::gpu_usage_totals_by_account`] measures its window.
    ///
    /// The result is a flat list, one row per distinct (provider_id, model) pair that saw any
    /// usage in the window, with the summed cost. An empty window is an empty list — there is no
    /// "unknown" row, because a pair that never spent is indistinguishable from one with zero
    /// spend, and the caller's question is "how much has this pair spent", answered by zero.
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
    /// Aggregate self-hosted GPU billing per rental account over `[from, to)`.
    ///
    /// Rows with no recorded account — written before attribution existed, or by a caller that
    /// did not know — sum under the empty string, which callers render as "unattributed" rather
    /// than pretending every dollar belongs to a named account.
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

    /// The usage rows that occurred in `[from, to)`, newest first, up to `limit`.
    ///
    /// The read-back path for the panel's recent-requests table and for the hedge report: the
    /// aggregate queries answer "how much", this one answers "which requests", including which
    /// participant won and which lost.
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

    // -- account health ----------------------------------------------------------------

    /// Record a failed attempt: bump the streak, classify the failure and arm a cooldown.
    ///
    /// A [`FailureKind::Transient`] failure lands in `backoff` with `reset_at = now + cooldown`;
    /// a [`FailureKind::Permanent`] one lands in `auth-failed` with **no** `reset_at`, which is
    /// how a rejected credential stops being retried forever (see [`AccountHealth::retry_due`]).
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

    /// Record a successful attempt: the account is usable again and the streak is cleared.
    ///
    /// The failure fields are cleared rather than kept "for history": the oplog already retains
    /// every previous state, and a `ready` row that still says `permanent` would mislead the
    /// panel into showing an account as healthy-but-doomed.
    pub fn record_account_success(
        &self,
        account_id: &AccountId,
        now: Millis,
    ) -> Result<AccountHealth> {
        self.write_account_change(account_id, AccountChange::Success, now)
    }

    /// Set an account's state explicitly — operator disable/enable, a 429's `retry-after`, a
    /// quota reset — keeping the existing failure history untouched.
    pub fn set_account_state(
        &self,
        account_id: &AccountId,
        state: AccountState,
        reset_at: Option<Millis>,
        now: Millis,
    ) -> Result<AccountHealth> {
        self.write_account_change(account_id, AccountChange::SetState { state, reset_at }, now)
    }

    /// The live health row for an account; `None` if unknown or tombstoned.
    pub fn account_health(&self, account_id: &AccountId) -> Result<Option<AccountHealth>> {
        self.fetch_account(account_id, false)
    }

    /// The health row for an account **including tombstones** — how a sync peer (and the test
    /// for the tombstone invariant) still sees a removed account.
    pub fn account_health_including_deleted(
        &self,
        account_id: &AccountId,
    ) -> Result<Option<AccountHealth>> {
        self.fetch_account(account_id, true)
    }

    /// All health rows, optionally including tombstones, ordered by account id.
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

    /// Tombstone an account's health row (never a hard delete — see the module docs).
    ///
    /// Returns `false` when there was nothing live to remove, which makes the operation
    /// idempotent under a retried control-plane request.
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

    /// Accounts whose cooldown has elapsed as of `now`, i.e. the scheduler may probe them again.
    ///
    /// Rows without a `reset_at` — permanent failures — never appear here, no matter how much
    /// time passes. That exclusion is the whole point of the transient/permanent split.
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

    // -- oauth credentials -------------------------------------------------------------

    /// Insert or update an OAuth credential record (last-writer-wins per record, `plan.md` §18
    /// invariant 7 — the losing value survives in the oplog) and append its oplog entry.
    ///
    /// `now` stamps `updated_at`/`created_at`; the record's own `updated_at` is informational,
    /// carried through so a caller can echo back what it last read. Returns the row's revision
    /// after the write.
    pub fn put_oauth_credential(
        &self,
        record: &OAuthCredentialRecord,
        now: Millis,
    ) -> Result<Revision> {
        let id = record.id.as_str();
        // Boundary check, not a suggestion: see `reject_credential_material`.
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

    /// The live credential record; `None` if unknown or tombstoned.
    pub fn get_oauth_credential(
        &self,
        id: &OAuthCredentialId,
    ) -> Result<Option<OAuthCredentialRecord>> {
        self.fetch_oauth(id, false)
    }

    /// The credential record including tombstones, for sync and forensics.
    pub fn get_oauth_credential_including_deleted(
        &self,
        id: &OAuthCredentialId,
    ) -> Result<Option<OAuthCredentialRecord>> {
        self.fetch_oauth(id, true)
    }

    /// All credential records, optionally including tombstones, ordered by id.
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

    /// Spend a single-use credential exactly once.
    ///
    /// The guard lives in the `WHERE` clause (`single_use = 1 AND consumed_at IS NULL`), so two
    /// racing device-code polls cannot both win: SQLite serialises the two updates, the first
    /// sets `consumed_at`, the second matches zero rows. Returns `Ok(true)` when *this* call
    /// consumed it and `Ok(false)` when someone else already did — the race's losing caller must
    /// be able to tell "already spent" from "never existed".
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
            // A caller consuming a credential that was never marked single-use is a programming
            // error, not a race; saying so beats returning `false` and letting the caller treat
            // a bug as "somebody else won".
            Some((0, _, _)) => Err(Error::InvalidState(format!(
                "oauth credential {id} is not marked single-use"
            ))),
            // The race: someone already spent it. Benign.
            Some((_, None, None)) | Some((_, Some(_), None)) => Ok(false),
        }
    }

    /// Tombstone an OAuth credential (never a hard delete — see the module docs).
    ///
    /// Returns `false` when there was nothing live to remove.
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

    // -- oplog -------------------------------------------------------------------------

    /// How many oplog entries no sync pass has marked as sent yet — the panel's "pending
    /// changes" counter, and the **only** thing v1 ever reads from the log. v2 replays it; see
    /// [`MIGRATION_V1`] for why writing it now is cheaper than backfilling it later.
    ///
    /// In v1 nothing marks rows synced, so the counter equals total writes — correct for a v1
    /// panel ("this many changes would sync") and monotonic rather than jumping to zero the
    /// first time sync lands.
    pub fn pending_changes(&self) -> Result<u64> {
        let guard = self.guard()?;
        let count: i64 = guard.query_row(
            "SELECT COUNT(*) FROM oplog WHERE synced_at IS NULL",
            [],
            |row| row.get(0),
        )?;
        Ok(u64::try_from(count).unwrap_or(0))
    }

    // -- internals ---------------------------------------------------------------------

    fn guard(&self) -> Result<MutexGuard<'_, Connection>> {
        // A poisoned mutex means some thread panicked while holding the connection. SQLite is
        // still consistent (the transaction unwound), but the invariants this module maintains
        // (revision bumps, oplog pairing) were mid-flight; refusing to serve is safer than
        // guessing what half-applied state looked like.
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

    /// One write path for every account-health change: apply the change, bump the revision, read
    /// the row back, and append the oplog entry — all in one transaction, so a committed change
    /// can never be missing from the log.
    ///
    /// Any write also clears `deleted_at`: observed activity proves the account exists again,
    /// which is a legitimate last-writer-wins event, and the oplog records both the delete and
    /// the resurrection instead of one silently eating the other.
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
                    // Permanent failures get no reset instant on purpose: `due_for_reset` will
                    // never surface this row, no matter how much time passes. That is the "not
                    // retried forever" property, expressed as data instead of a retry counter
                    // someone will eventually forget to honour.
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

    /// Insert a batch of usage rows in one transaction.
    ///
    /// `ON CONFLICT DO NOTHING` on the id: the writer may retry a batch after an error, and a
    /// duplicate id that re-counted its tokens would corrupt every aggregate built on this table
    /// in a way no later query could detect.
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

    /// Aggregate grouped by one key column.
    ///
    /// `key_col` is a compile-time constant of this module (`account_id` or `model`), never
    /// caller input, so the `format!` here is not an injection point.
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

    // ---------------------------------------------------------------------------------------------
    // The per-key usage ledger
    // ---------------------------------------------------------------------------------------------

    /// Append one request's token spend to the per-key ledger.
    ///
    /// The row is written once and never updated: the ledger is the history that rolling windows
    /// are computed from, so a corrected row would change what a window meant after the fact.
    /// Re-recording the same id is a no-op (`ON CONFLICT DO NOTHING`), which makes a retry safe.
    ///
    /// The byte counts, when the record carries them, are written in the same transaction as the
    /// ledger row: a request must not end up with tokens but no size, or the other way round.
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
        // The cache split and the generation window ride the `usage_tokens` side table introduced
        // in v3, keyed by this row's id. They are written in the *same* transaction as the row
        // itself: a row whose breakdown landed later would, in the window between, claim a cache
        // miss it did not have and a rate it cannot support.
        //
        // Every field is written as reported, including `NULL` for "not reported" — a zero here
        // would be a claim that the provider said zero, which is a different fact from silence.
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

    /// The byte counts observed for one usage row, if any were recorded.
    ///
    /// `None` means "this request's size was never observed" — the ledger row still stands on its
    /// own, and the panel simply has nothing to estimate from.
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

    /// The most recent usage rows, newest first, with the byte counts beside them.
    ///
    /// This is what the panel reads: the token columns are exactly what the provider reported
    /// (`NULL` when it reported nothing) and the byte columns are what the relay measured. The
    /// estimate that turns one into the other is the panel's business, not the store's.
    ///
    /// `client_key_id` narrows the rows to one key. The filter is part of the query, not a filter
    /// applied afterwards: a caller that asked for fifty rows of one key must get fifty of *that
    /// key*, not the last fifty rows of the ledger with the mismatches dropped.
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

    /// The usage of one key since `since`, in milliseconds since the epoch.
    ///
    /// The window is half-open at the far end only: everything from `since` onwards counts, which
    /// is what "the last five hours" means at the moment it is asked.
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

    /// The usage of many keys since `since`, in one query.
    ///
    /// The map is **dense**: every requested key is present, with zeroes for the keys that have
    /// used nothing. A panel that reads five keys therefore does not need to know which of them
    /// had traffic, and it does not need one query per key.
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

    /// Delete ledger rows that happened before `before`, returning how many were removed.
    ///
    /// The ledger grows with traffic, so it needs a retention policy. Pruning is by occurrence
    /// time, not write time: a row written late about an old request is still old.
    ///
    /// The byte counts and the v3 token breakdown go with the row they belong to: a size or a
    /// cache split that outlived its ledger row would be a number about a request nobody can find
    /// any more — and, since `usage_tokens` has no foreign key to this table, it would accumulate
    /// forever while the ledger it describes shrank.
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

    // ---------------------------------------------------------------------------------------------
    // The provider quota cache
    // ---------------------------------------------------------------------------------------------

    /// Store the last known quota state of one provider account.
    ///
    /// A second fetch for the same `(provider, account)` updates the row in place and keeps the
    /// original `created_at`, so "first seen" and "last updated" stay distinct.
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

    /// The fetch time and cached quota payload for a single provider account.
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

    /// The cached quota state of every account of one provider.
    ///
    /// An empty vector means "nothing cached", which is different from "cached and empty" and is
    /// reported as such: the caller must not treat a missing cache as a zero quota.
    pub fn provider_quota_state(&self, provider_id: &str) -> Result<Vec<ProviderQuotaState>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT provider_id, account_id, fetched_at, source, payload, created_at, updated_at \
             FROM provider_quota_state WHERE provider_id = ?1 ORDER BY account_id",
        )?;
        let rows = stmt.query_map(params![provider_id], |row| {
            Ok(ProviderQuotaState {
                provider_id: row.get(0)?,
                account_id: AccountId::from(row.get::<_, String>(1)?),
                fetched_at: Millis::from_millis(row.get(2)?),
                source: row.get(3)?,
                payload: row.get(4)?,
                created_at: Millis::from_millis(row.get(5)?),
                updated_at: Millis::from_millis(row.get(6)?),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Every cached quota row, for every provider.
    pub fn all_provider_quota_state(&self) -> Result<Vec<ProviderQuotaState>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT provider_id, account_id, fetched_at, source, payload, created_at, updated_at \
             FROM provider_quota_state ORDER BY provider_id, account_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ProviderQuotaState {
                provider_id: row.get(0)?,
                account_id: AccountId::from(row.get::<_, String>(1)?),
                fetched_at: Millis::from_millis(row.get(2)?),
                source: row.get(3)?,
                payload: row.get(4)?,
                created_at: Millis::from_millis(row.get(5)?),
                updated_at: Millis::from_millis(row.get(6)?),
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Forget the cached quota of one provider account.
    ///
    /// Returns whether a row was actually removed, so a caller can tell "deleted" from "was never
    /// there".
    pub fn delete_provider_quota_state(&self, provider_id: &str, account_id: &str) -> Result<bool> {
        let guard = self.guard()?;
        let removed = guard.execute(
            "DELETE FROM provider_quota_state WHERE provider_id = ?1 AND account_id = ?2",
            params![provider_id, account_id],
        )?;
        Ok(removed > 0)
    }

    // ---------------------------------------------------------------------------------------------
    // Peer-to-peer sync base state & conflict queue
    // ---------------------------------------------------------------------------------------------

    /// Save the last-agreed base snapshot for one synced entity.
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

    /// Return all last-agreed base snapshots for synced entities.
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

    /// Record (or replace for the same entity) an unresolved peer sync conflict.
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

    /// List every unresolved peer sync conflict, oldest first.
    pub fn list_peer_conflicts(&self) -> Result<Vec<PeerConflict>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT id, entity_type, entity_id, base_payload, local_payload, remote_payload, source_peer, created_at \
             FROM peer_conflict ORDER BY created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |row| {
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
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Fetch one unresolved peer sync conflict by id.
    pub fn get_peer_conflict(&self, id: &str) -> Result<Option<PeerConflict>> {
        let guard = self.guard()?;
        let mut stmt = guard.prepare(
            "SELECT id, entity_type, entity_id, base_payload, local_payload, remote_payload, source_peer, created_at \
             FROM peer_conflict WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(PeerConflict {
                id: row.get(0)?,
                entity_type: row.get(1)?,
                entity_id: row.get(2)?,
                base_payload: row.get(3)?,
                local_payload: row.get(4)?,
                remote_payload: row.get(5)?,
                source_peer: row.get(6)?,
                created_at: row.get(7)?,
            }))
        } else {
            Ok(None)
        }
    }

    /// Delete one resolved peer sync conflict by id.
    pub fn delete_peer_conflict(&self, id: &str) -> Result<bool> {
        let guard = self.guard()?;
        let removed = guard.execute("DELETE FROM peer_conflict WHERE id = ?1", params![id])?;
        Ok(removed > 0)
    }

    // ---------------------------------------------------------------------------------------------
    // The per-usage token side table
    // ---------------------------------------------------------------------------------------------

    /// Attach the provider-reported token breakdown to a usage row.
    ///
    /// The breakdown is optional in every field: a provider that reports cached tokens but not a
    /// generation window leaves the other column `NULL` rather than inventing a zero. A `NULL`
    /// means "not reported"; a zero means "reported as zero".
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

    /// The token breakdown of one usage row, if the provider reported one.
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

// -------------------------------------------------------------------------------------------------
// Schema and connection configuration
// -------------------------------------------------------------------------------------------------

/// The aggregate columns and the range predicate, shared by every usage query so the totals and
/// the grouped views can never disagree about what "in range" means.
const AGGREGATE_COLUMNS: &str = "COUNT(*), COALESCE(SUM(prompt_tokens), 0), \
     COALESCE(SUM(completion_tokens), 0), COALESCE(SUM(duration_ms), 0), \
     COALESCE(MAX(duration_ms), 0)";

/// Half-open range predicate over `occurred_at`, matching [`Store::usage_totals`]'s contract.
const OCCURRED_RANGE: &str = "occurred_at >= ?1 AND occurred_at < ?2";

/// Read one aggregate row starting at column `offset` (five columns: counts, sums, max).
///
/// Every value is read as nullable and folded to zero: `COUNT(*)` and the `COALESCE`d sums are
/// never actually null, but reading one type for all five keeps the grouped and ungrouped paths
/// byte-identical in what they accept — a `NULL` from an unexpected query shape degrades to a
/// zero sum instead of a conversion error that takes the whole panel down.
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

/// Connection-level setup that must happen before any query: lock policy, durability, foreign
/// keys.
///
/// `file_backed` distinguishes a real database from `:memory:` — WAL is a property of a journal
/// file, and asking an in-memory database for `journal_mode = WAL` silently returns `memory`,
/// which would make the verification below fail for a reason that has nothing to do with
/// correctness.
fn configure(conn: &mut Connection, file_backed: bool) -> Result<()> {
    // First: every later statement can hit a lock held by another process, and without this
    // they would fail instantly with `SQLITE_BUSY` instead of waiting.
    conn.busy_timeout(BUSY_TIMEOUT)?;
    if file_backed {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // `NORMAL` synchronous with WAL: a power loss can lose the last commits but cannot
        // corrupt the file, while `FULL` would fsync every batch and put the disk back on the
        // latency path this store is designed to keep off. What is traded away is at most the
        // most recent usage counts and cooldowns — bounded, re-derivable, non-corrupting; the
        // alternative spends real milliseconds per batch to protect values that are worth
        // seconds.
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            // Fail loudly rather than run degraded: in rollback-journal mode a reader blocks the
            // writer (and vice versa), so the busy timeout alone cannot prevent the "random lock
            // errors under load" this configuration exists to avoid.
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

/// Bring a connection up to [`SCHEMA_VERSION`], or refuse to touch it.
///
/// The forward-safety rule in one sentence: **this build never applies a migration it does not
/// have.** A database written by a newer build may contain rows whose columns this build does
/// not know, rows this build's SQL would misinterpret, and triggerless data the older migration
/// set cannot reproduce — so opening it, "helpfully" running nothing and then writing v1-shaped
/// rows would corrupt state the newer build still needs (the config loader's counterpart to this
/// is `MAX_KNOWN_FORMAT_VERSION` in `config.rs`: load-but-never-save; here there is nothing to
/// downgrade, so we refuse outright).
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
    // Another process (the relay and the conductor share this file) may have migrated while this
    // one waited for the write lock; re-read under the lock so no migration runs twice.
    let current: u32 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if (current as usize) >= MIGRATIONS.len() {
        return Ok(());
    }
    // See `set_user_version`: zeroing first makes the subsequent bump unconditional on disk.
    set_user_version(&tx, 0)?;
    let mut applied = current;
    for (offset, migration) in MIGRATIONS[(current as usize)..].iter().enumerate() {
        // Each migration and its version bump share one transaction: a crash mid-migration rolls
        // everything back to the last consistent version, so the runner never restarts halfway
        // through a schema change with a version number that says otherwise.
        if (current as usize) + offset == 6 && table_has_column(&tx, "account_spend", "cost_cents")?
        {
            // `ALTER TABLE ADD COLUMN` has no idempotent spelling in SQLite. When the
            // migration has already run but the version bump did not survive, changing a
            // no-op into an error would brick an otherwise healthy database.
        } else if (current as usize) + offset == 7
            && table_has_column(&tx, "account_spend", "model")?
        {
            // Same reason as the v7 arm: a v8 column that already exists (a crash between the
            // ALTER and the version bump) is a completed migration, not a failure.
        } else if (current as usize) + offset == 8
            && table_has_column(&tx, "gpu_usage", "account_id")?
        {
            // Same reason again: the v9 ALTER either landed or it did not, and a landed column
            // means the migration is done regardless of what the version says.
        } else {
            tx.execute_batch(migration)?;
        }
        applied += 1;
        set_user_version(&tx, applied)?;
    }
    tx.commit()?;
    Ok(())
}

/// Whether `table` already has `column`, used by the one migration whose DDL is not naturally
/// idempotent (see [`migrate`]).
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

/// Set `PRAGMA user_version` so the value is guaranteed to reach disk with this transaction.
///
/// SQLite only persists a version bump when it detects a real change against the value it last
/// read on this connection; a bare re-write of the same value can be skipped as a no-op and never
/// dirty the header page — and then a crash after "tables created" re-runs the migration on the
/// next open. Writing `0` first makes every subsequent bump an unconditional, detectable change,
/// so the version always commits atomically with the migration it names.
fn set_user_version(conn: &Connection, version: u32) -> Result<()> {
    conn.pragma_update(None, "user_version", 0u32)?;
    conn.pragma_update(None, "user_version", version)?;
    Ok(())
}
