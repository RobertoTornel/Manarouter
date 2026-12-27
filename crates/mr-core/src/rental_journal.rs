//! Where a rented session is written down so a restart does not lose it.
//!
//! ## The problem this solves
//!
//! A rental session is not a process this router owns. It is a container somebody else is running
//! and billing for, and all this router holds locally is an id and an endpoint. That state lived in
//! an `Arc<Mutex<Vec<_>>>` inside the conductor, so restarting the conductor - a config edit, a
//! rebuild, a crash - erased every active session from the router's point of view while the
//! containers kept running and kept costing money. The endpoints stayed reachable and the providers
//! stayed configured, but the record of *what is running and what it costs* was gone, and the
//! router could no longer stop or report it.
//!
//! ## Why a journal and not a table
//!
//! The usage database (`store.rs`) is written by the relay on the request path and is read-only
//! from the conductor. A session's lifecycle is a conductor concern, it changes rarely, and it must
//! survive a schema that the relay owns and migrates. So this is a small append-then-compact JSONL
//! file next to the state directory: one line per state change, the last line for a given id
//! winning. That keeps the write cheap enough to do on every transition, keeps the file readable
//! when something goes wrong at three in the morning, and needs no migration when a field is added
//! because a missing field simply deserialises to its default.
//!
//! ## What is deliberately not stored
//!
//! No credential ever. A record names the *account* whose credential should be looked up in the
//! vault, exactly as the configuration does, so a leaked state directory is not a leaked token.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;

/// Which platform a session runs on.
///
/// A string rather than an enum on purpose: a journal written by a newer build that knows a
/// platform this one does not must still load, and the platform is only ever used to route the
/// record back to the lane that owns it.
pub type PlatformId = String;

/// One rented session, as the router needs to remember it.
///
/// Every field is something the router would otherwise have to ask the platform for, or would lose
/// entirely. `endpoint` is present only for a session that serves traffic; a batch job has none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RentalSession {
    /// The router's own id for the session, stable across restarts.
    pub session_id: String,
    /// Which lane owns this record.
    pub platform: PlatformId,
    /// The rental account whose credential reaches the platform.
    pub account: String,
    /// The router's name for the workload, for display.
    pub label: String,
    /// The model or job this session runs.
    pub model: String,
    /// The OpenAI-compatible base URL, when the session serves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// The serve job that produced this session, kept so a restart can rebuild the same kernel
    /// (including a llama.cpp source build) without asking the operator to resubmit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve_job: Option<crate::lane::serve::ServeJob>,
    /// The platform's own identifier for the session, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// The numeric handle used to stop a Kaggle notebook session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_session_id: Option<i64>,
    /// The original routing deadline relative to submission, in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
    /// Epoch seconds when the session was submitted.
    pub created_at: u64,
    /// The lifecycle state, as a string so an unknown future state still round-trips.
    pub state: String,
    /// When the record last changed, epoch seconds.
    #[serde(default)]
    pub updated_at: u64,
}

impl RentalSession {
    /// True when this session can answer a request right now.
    pub fn is_serving(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.base_url.is_some()
            && self.state == STATE_RUNNING
            && self
                .deadline_secs
                .is_none_or(|deadline| now.saturating_sub(self.created_at) < deadline)
    }

    /// True when the router believes the session is still costing money.
    ///
    /// "Unknown" counts as live: forgetting a session that is still running is the expensive
    /// mistake, and the platform is the authority on whether it ended.
    pub fn is_live(&self) -> bool {
        !matches!(self.state.as_str(), STATE_STOPPED | STATE_FAILED)
    }
}

/// The session is submitted but the platform has not started it.
pub const STATE_QUEUED: &str = "queued";
/// The session is up.
pub const STATE_RUNNING: &str = "running";
/// The session ended cleanly and is not billing.
pub const STATE_STOPPED: &str = "stopped";
/// The session ended in failure and is not billing.
pub const STATE_FAILED: &str = "failed";

/// The on-disk journal of rental sessions.
///
/// Reads the whole file once at open and keeps the newest record per session id in memory; every
/// mutation appends a line and rewrites the compaction. The file is small by construction - one
/// line per state change of a handful of sessions - so this is not a hot path and does not need an
/// index.
#[derive(Debug)]
pub struct RentalJournal {
    path: PathBuf,
    sessions: BTreeMap<String, RentalSession>,
}

impl RentalJournal {
    /// Open the journal beside the state directory, creating it when absent.
    ///
    /// A journal that cannot be parsed is not treated as fatal: a truncated final line is what a
    /// crash mid-append looks like, and refusing to start over it would turn a lost record into a
    /// router that will not boot. Unreadable lines are skipped and counted.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut journal = Self {
            path,
            sessions: BTreeMap::new(),
        };
        journal.load()?;
        Ok(journal)
    }

    /// The default location: `<state dir>/rentals.jsonl`.
    pub fn default_path() -> PathBuf {
        crate::config::state_dir().join("rentals.jsonl")
    }

    /// Open the journal at its default location.
    pub fn open_default() -> Result<Self> {
        Self::open(Self::default_path())
    }

    fn load(&mut self) -> Result<()> {
        self.sessions.clear();
        // Lossy on purpose: invalid UTF-8 from a torn write must cost one line, not the journal.
        let text = match std::fs::read(&self.path).map(|b| String::from_utf8_lossy(&b).into_owned())
        {
            Ok(text) => text,
            // Absent is the normal first run, not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            // A line that will not parse is a torn write or a record from a future build. Skip it
            // rather than losing the sessions that *do* parse.
            if let Ok(session) = serde_json::from_str::<RentalSession>(line) {
                self.sessions.insert(session.session_id.clone(), session);
            }
        }
        Ok(())
    }

    /// Every session the journal knows about, newest first.
    pub fn all(&self) -> Vec<RentalSession> {
        let mut out: Vec<_> = self.sessions.values().cloned().collect();
        // Newest first. Reverse of the key, because sort_by_key is ascending only.
        out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        out
    }

    /// Sessions that are still believed to be live and serving.
    pub fn serving(&self) -> Vec<RentalSession> {
        self.all()
            .into_iter()
            .filter(RentalSession::is_serving)
            .collect()
    }

    /// Sessions the router still believes are costing money.
    pub fn live(&self) -> Vec<RentalSession> {
        self.all()
            .into_iter()
            .filter(RentalSession::is_live)
            .collect()
    }

    /// One session by id.
    pub fn get(&self, session_id: &str) -> Option<RentalSession> {
        self.sessions.get(session_id).cloned()
    }

    /// Record a session, appending the change and compacting the file.
    pub fn upsert(&mut self, session: RentalSession) -> Result<()> {
        self.sessions.insert(session.session_id.clone(), session);
        self.flush()
    }

    /// Mark a session ended, keeping the record for history.
    pub fn mark_ended(&mut self, session_id: &str, state: &str, now: u64) -> Result<bool> {
        let Some(existing) = self.sessions.get_mut(session_id) else {
            return Ok(false);
        };
        existing.state = state.to_owned();
        existing.updated_at = now;
        // The endpoint is dropped with the session: leaving it behind would let a dead record
        // answer a routing lookup and send traffic at a tunnel that no longer exists.
        existing.base_url = None;
        self.flush()?;
        Ok(true)
    }

    /// Drop a record entirely.
    pub fn remove(&mut self, session_id: &str) -> Result<bool> {
        let removed = self.sessions.remove(session_id).is_some();
        if removed {
            self.flush()?;
        }
        Ok(removed)
    }

    /// Rewrite the file as one line per current session.
    ///
    /// Written to a sibling temp file and renamed, so a reader never observes a half-written
    /// journal and a crash leaves either the old file or the new one. The temp file is created in
    /// the same directory because rename is only atomic within a filesystem.
    fn flush(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut body = String::new();
        for session in self.sessions.values() {
            body.push_str(&serde_json::to_string(session)?);
            body.push('\n');
        }
        let tmp = self.path.with_extension("jsonl.tmp");
        let written = (|| -> Result<()> {
            use std::io::Write;
            let mut file = std::fs::File::create(&tmp)?;
            file.write_all(body.as_bytes())?;
            // Without the fsync a power loss can publish the rename but not the data, and an
            // empty journal forgets sessions that are still billing.
            file.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    /// Where this journal lives.
    pub fn path(&self) -> &Path {
        &self.path
    }
}
