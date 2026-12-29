use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body as AxumBody;
use axum::response::Response;
use bytes::Bytes;
use http_body::Frame;
use pin_project_lite::pin_project;

pub const CAPACITY: usize = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    Failed,
}

impl Outcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    id: u64,
    pub combo: String,
    pub requested: String,
    pub step: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub outcome: Option<Outcome>,
}

impl Entry {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "combo": self.combo,
            "requested": self.requested,
            "step": self.step,
            "started_at": self.started_at,
            "finished_at": self.finished_at,
            "outcome": self.outcome.map(Outcome::as_str),
        })
    }
}

#[derive(Debug, Default)]
pub struct ActivityLog {
    entries: Mutex<VecDeque<Entry>>,
    next_id: AtomicU64,
}

impl ActivityLog {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn begin(
        self: &Arc<Self>,
        combo: &str,
        requested: &str,
        step: &str,
        started_at: u64,
    ) -> ActivityGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.push(Entry {
            id,
            combo: combo.to_owned(),
            requested: requested.to_owned(),
            step: step.to_owned(),
            started_at,
            finished_at: None,
            outcome: None,
        });
        ActivityGuard {
            log: Arc::clone(self),
            id,
        }
    }

    pub fn failed(&self, combo: &str, requested: &str, step: &str, started_at: u64) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.push(Entry {
            id,
            combo: combo.to_owned(),
            requested: requested.to_owned(),
            step: step.to_owned(),
            started_at,
            finished_at: Some(epoch_millis()),
            outcome: Some(Outcome::Failed),
        });
    }

    fn finish(&self, id: u64, outcome: Outcome) {
        let now = epoch_millis();
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = entries.iter_mut().find(|entry| entry.id == id) {
            if entry.finished_at.is_none() {
                entry.finished_at = Some(now);
                entry.outcome = Some(outcome);
            }
        }
    }

    pub fn snapshot(&self) -> Vec<Entry> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn push(&self, entry: Entry) {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        entries.push_front(entry);
        while entries.len() > CAPACITY {
            entries.pop_back();
        }
    }
}

#[derive(Debug)]
pub struct ActivityGuard {
    log: Arc<ActivityLog>,
    id: u64,
}

impl ActivityGuard {
    pub(crate) fn finish_failed(self) {
        self.log.finish(self.id, Outcome::Failed);
    }
}

impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.log.finish(self.id, Outcome::Ok);
    }
}

pin_project! {
    pub struct WatchedBody {
        #[pin]
        inner: AxumBody,
        _guard: ActivityGuard,
    }
}

impl http_body::Body for WatchedBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.project().inner.poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

pub fn watch(response: Response, guard: ActivityGuard) -> Response {
    let (parts, body) = response.into_parts();
    Response::from_parts(
        parts,
        AxumBody::new(WatchedBody {
            inner: body,
            _guard: guard,
        }),
    )
}

fn epoch_millis() -> u64 {
    mr_core::ids::now_millis().max(0) as u64
}
