use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::Result;

pub type PlatformId = String;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RentalSession {
    pub session_id: String,
    pub platform: PlatformId,
    pub account: String,
    pub label: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serve_job: Option<crate::lane::serve::ServeJob>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kernel_session_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_secs: Option<u64>,
    pub created_at: u64,
    pub state: String,
    #[serde(default)]
    pub updated_at: u64,
}

impl RentalSession {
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

    pub fn is_live(&self) -> bool {
        !matches!(self.state.as_str(), STATE_STOPPED | STATE_FAILED)
    }
}

pub const STATE_QUEUED: &str = "queued";
pub const STATE_RUNNING: &str = "running";
pub const STATE_STOPPED: &str = "stopped";
pub const STATE_FAILED: &str = "failed";

#[derive(Debug)]
pub struct RentalJournal {
    path: PathBuf,
    sessions: BTreeMap<String, RentalSession>,
}

impl RentalJournal {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut journal = Self {
            path,
            sessions: BTreeMap::new(),
        };
        journal.load()?;
        Ok(journal)
    }

    pub fn default_path() -> PathBuf {
        crate::config::state_dir().join("rentals.jsonl")
    }

    pub fn open_default() -> Result<Self> {
        Self::open(Self::default_path())
    }

    fn load(&mut self) -> Result<()> {
        self.sessions.clear();
        let text = match std::fs::read(&self.path).map(|b| String::from_utf8_lossy(&b).into_owned())
        {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Ok(session) = serde_json::from_str::<RentalSession>(line) {
                self.sessions.insert(session.session_id.clone(), session);
            }
        }
        Ok(())
    }

    pub fn all(&self) -> Vec<RentalSession> {
        let mut out: Vec<_> = self.sessions.values().cloned().collect();
        out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        out
    }

    pub fn serving(&self) -> Vec<RentalSession> {
        self.all()
            .into_iter()
            .filter(RentalSession::is_serving)
            .collect()
    }

    pub fn live(&self) -> Vec<RentalSession> {
        self.all()
            .into_iter()
            .filter(RentalSession::is_live)
            .collect()
    }

    pub fn get(&self, session_id: &str) -> Option<RentalSession> {
        self.sessions.get(session_id).cloned()
    }

    pub fn upsert(&mut self, session: RentalSession) -> Result<()> {
        self.sessions.insert(session.session_id.clone(), session);
        self.flush()
    }

    pub fn mark_ended(&mut self, session_id: &str, state: &str, now: u64) -> Result<bool> {
        let Some(existing) = self.sessions.get_mut(session_id) else {
            return Ok(false);
        };
        existing.state = state.to_owned();
        existing.updated_at = now;
        existing.base_url = None;
        self.flush()?;
        Ok(true)
    }

    pub fn remove(&mut self, session_id: &str) -> Result<bool> {
        let removed = self.sessions.remove(session_id).is_some();
        if removed {
            self.flush()?;
        }
        Ok(removed)
    }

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
            file.sync_all()?;
            std::fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        written
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}
