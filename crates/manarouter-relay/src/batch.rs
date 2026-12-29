use std::collections::{BTreeMap, HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Body as AxumBody;
use axum::extract::{FromRequest, Multipart, Path as RoutePath, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::Response;
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use crate::kv_budget::{AdmissionPool, GpuBilling, KvBudgetDenial, KvBudgetLease, KvBudgetLimits};
use crate::local_api::{
    json_bytes, lock, now_seconds, page as list_page, read_async, write_atomic, write_atomic_async,
    Authorized, Refusal,
};
use crate::server::AppState;

pub const MAX_FILE_BYTES: usize = 32 * 1024 * 1024;

pub const MAX_ITEMS: usize = 50_000;

const MAX_ITEM_BODY_BYTES: usize = 16 * 1024 * 1024;

const MAX_ATTEMPTS: u32 = 3;

pub const DEFAULT_WORKERS: usize = 4;

pub const WORKERS_ENV: &str = "MANAROUTER_BATCH_WORKERS";

pub fn workers_from_env() -> usize {
    match std::env::var(WORKERS_ENV) {
        Ok(raw) => parse_workers(&raw),
        Err(_) => DEFAULT_WORKERS,
    }
}

fn parse_workers(raw: &str) -> usize {
    match raw.trim().parse::<usize>() {
        Ok(0) => {
            tracing::warn!(
                value = %raw,
                "the batch worker count cannot be zero; keeping the default"
            );
            DEFAULT_WORKERS
        }
        Ok(workers) if workers > 64 => {
            tracing::warn!(
                value = %raw,
                "the batch worker count is above 64, which is more concurrent upstream calls than a batch should make; clamping"
            );
            64
        }
        Ok(workers) => workers,
        Err(_) => {
            tracing::warn!(
                variable = WORKERS_ENV,
                value = %raw,
                "the batch worker count is not a number; keeping the default"
            );
            DEFAULT_WORKERS
        }
    }
}

const ADMISSION_WAIT: Duration = Duration::from_secs(300);

const RETRY_BASE: Duration = Duration::from_millis(250);

const RETRY_CAP: Duration = Duration::from_secs(8);

const CHAT_COMPLETIONS_PATH: &str = "/v1/chat/completions";

const ASSEMBLE_ONLY: usize = usize::MAX;

struct BootProfile {
    card: &'static str,
    boot_seconds: f64,
    hourly_usd: f64,
}

const BOOT_DOMINANT_SHARE: f64 = 0.5;

const BOOT_PROFILES: [BootProfile; 2] = [
    BootProfile {
        card: "RTX PRO 6000",
        boot_seconds: 180.0,
        hourly_usd: 3.03,
    },
    BootProfile {
        card: "L40S",
        boot_seconds: 110.0,
        hourly_usd: 1.95,
    },
];

fn boot_profile(price_per_second: f64) -> Option<&'static BootProfile> {
    let hourly = price_per_second * 3600.0;
    BOOT_PROFILES
        .iter()
        .find(|profile| (hourly - profile.hourly_usd).abs() <= 0.02)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Validating,
    InProgress,
    Completed,
    Failed,
    Cancelled,
    Expired,
}

impl Status {
    fn as_str(self) -> &'static str {
        match self {
            Self::Validating => "validating",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Cancelled | Self::Expired
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileMeta {
    id: String,
    bytes: u64,
    created_at: u64,
    #[serde(default)]
    filename: Option<String>,
    purpose: String,
    #[serde(default)]
    deleted: bool,
}

impl FileMeta {
    fn view(&self) -> Value {
        json!({
            "id": self.id,
            "object": "file",
            "bytes": self.bytes,
            "created_at": self.created_at,
            "filename": self.filename,
            "purpose": self.purpose,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JobMeta {
    id: String,
    input_file_id: String,
    endpoint: String,
    completion_window: String,
    created_at: u64,
    #[serde(default)]
    in_progress_at: Option<u64>,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default)]
    finalizing_at: Option<u64>,
    #[serde(default)]
    completed_at: Option<u64>,
    #[serde(default)]
    failed_at: Option<u64>,
    #[serde(default)]
    cancelling_at: Option<u64>,
    #[serde(default)]
    cancelled_at: Option<u64>,
    status: Status,
    total: usize,
    #[serde(default)]
    completed: usize,
    #[serde(default)]
    failed: usize,
    #[serde(default)]
    metadata: Option<Value>,
    #[serde(default)]
    output_file_id: Option<String>,
    #[serde(default)]
    error_file_id: Option<String>,
    #[serde(default)]
    errors: Option<Value>,
    #[serde(default)]
    usage: Option<BatchUsage>,
    #[serde(default)]
    max_cost_usd: Option<f64>,
    #[serde(default)]
    budget_exceeded: bool,
    #[serde(default)]
    stopped_reason: Option<String>,
}

impl JobMeta {
    fn view(&self) -> Value {
        let mut object = json!({
            "id": self.id,
            "object": "batch",
            "endpoint": self.endpoint,
            "input_file_id": self.input_file_id,
            "completion_window": self.completion_window,
            "status": self.status.as_str(),
            "created_at": self.created_at,
            "request_counts": {
                "total": self.total,
                "completed": self.completed,
                "failed": self.failed,
            },
            "metadata": self.metadata,
            "output_file_id": self.output_file_id,
            "error_file_id": self.error_file_id,
            "errors": self.errors,
            "max_cost_usd": self.max_cost_usd,
            "budget_exceeded": self.budget_exceeded,
            "stopped_reason": self.stopped_reason,
        });
        let stamps = [
            ("in_progress_at", self.in_progress_at),
            ("expires_at", self.expires_at),
            ("finalizing_at", self.finalizing_at),
            ("completed_at", self.completed_at),
            ("failed_at", self.failed_at),
            ("cancelling_at", self.cancelling_at),
            ("cancelled_at", self.cancelled_at),
        ];
        for (name, value) in stamps {
            if let Some(value) = value {
                object[name] = json!(value);
            }
        }
        if let Some(usage) = &self.usage {
            object["usage"] = usage.view();
        }
        object
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub gpu_seconds: f64,
    pub cost_usd: Option<f64>,
    pub cold_starts: u64,
    pub boot_cost_usd: Option<f64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub card: Option<String>,
}

impl BatchUsage {
    fn view(&self) -> Value {
        let share = match (self.boot_cost_usd, self.cost_usd) {
            (Some(boot), Some(cost)) if cost > 0.0 => Some(boot / cost),
            _ => None,
        };
        let per_million = |dollars: Option<f64>| match (dollars, self.completion_tokens) {
            (Some(dollars), tokens) if tokens > 0 => Some(dollars / tokens as f64 * 1_000_000.0),
            _ => None,
        };
        let all_in_per_million = per_million(self.cost_usd);
        let serving_per_million = per_million(match (self.cost_usd, self.boot_cost_usd) {
            (Some(cost), Some(boot)) => Some((cost - boot).max(0.0)),
            _ => None,
        });
        let verdict = match share {
            Some(share) if share > BOOT_DOMINANT_SHARE => "boot_dominates",
            Some(_) => "work_dominates",
            None => "unknown",
        };
        json!({
            "prompt_tokens": self.prompt_tokens,
            "completion_tokens": self.completion_tokens,
            "total_tokens": self.total_tokens,
            "gpu_seconds": round_to(self.gpu_seconds, 1_000.0),
            "cost_usd": self.cost_usd.map(|cost| round_to(cost, 1_000_000.0)),
            "cold_starts": self.cold_starts,
            "boot_cost_usd": self.boot_cost_usd.map(|cost| round_to(cost, 1_000_000.0)),
            "boot_share_pct": share.map(|share| round_to(share * 100.0, 100.0)),
            "usd_per_million_output_tokens": all_in_per_million
                .map(|value| round_to(value, 1_000_000.0)),
            "serving_usd_per_million_output_tokens": serving_per_million
                .map(|value| round_to(value, 1_000_000.0)),
            "cold_start_verdict": verdict,
            "provider": self.provider,
            "model": self.model,
            "card": self.card,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ItemResult {
    item_id: String,
    custom_id: String,
    ok: bool,
    status: u16,
    attempts: u32,
    request_id: Option<String>,
    gpu_seconds: f64,
    cold_starts: u32,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    provider_id: Option<String>,
    model: Option<String>,
    price_per_second: Option<f64>,
    response: Option<Value>,
    error: Option<ItemError>,
}

impl ItemResult {
    fn start(item: &BatchItem, facts: &PlanFacts, request_id: &str, attempts: u32) -> Self {
        Self {
            item_id: format!("batch_req_{}", mr_core::ids::new_id()),
            custom_id: item.custom_id.clone(),
            ok: false,
            status: 0,
            attempts,
            request_id: Some(request_id.to_owned()),
            gpu_seconds: 0.0,
            cold_starts: 0,
            prompt_tokens: None,
            completion_tokens: None,
            provider_id: facts.provider_id.clone(),
            model: facts.model.clone(),
            price_per_second: facts.price_per_second,
            response: None,
            error: None,
        }
    }

    fn line(&self) -> Value {
        let response = self.response.as_ref().map(|body| {
            json!({
                "status_code": self.status,
                "request_id": self.request_id,
                "body": body,
            })
        });
        json!({
            "id": self.item_id,
            "custom_id": self.custom_id,
            "response": response,
            "error": self.error,
        })
    }
}

#[derive(Debug, Clone)]
pub struct ItemPlan {
    pub provider_id: String,
    pub model: String,
    pub tokens: u64,
    pub limits: KvBudgetLimits,
    pub price_per_second: Option<f64>,
}

#[derive(Debug)]
pub struct ItemRequest {
    pub uri: Uri,
    pub body: Bytes,
    pub pre_admitted: Option<String>,
}

#[derive(Debug)]
pub struct ItemReply {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub cold_starts: u32,
}

pub trait ItemExecutor: Send + Sync + 'static {
    fn plan(&self, body: &[u8]) -> Option<ItemPlan>;

    fn store(&self) -> Option<Arc<mr_core::store::Store>>;

    fn execute<'a>(&'a self, request: ItemRequest) -> ItemFuture<'a>;
}

pub type ItemFuture<'a> = Pin<Box<dyn Future<Output = ItemReply> + Send + 'a>>;

struct Job {
    id: String,
    dir: PathBuf,
    items: Vec<BatchItem>,
    meta: Mutex<JobMeta>,
    cancelled: AtomicBool,
    cancelled_notify: Notify,
    outstanding: AtomicUsize,
    spent: Mutex<f64>,
    budget_stopped: AtomicBool,
}

impl Job {
    fn record(&self, result: &ItemResult) {
        let mut meta = lock(&self.meta);
        if result.ok {
            meta.completed += 1;
        } else {
            meta.failed += 1;
        }
        let spent = item_cost(result);
        drop(meta);
        if spent > 0.0 {
            *lock(&self.spent) += spent;
        }
    }

    fn over_budget(&self) -> bool {
        self.over_budget_at(self.spent_at())
    }

    fn spent_at(&self) -> f64 {
        *lock(&self.spent)
    }

    fn over_budget_at(&self, spent: f64) -> bool {
        match lock(&self.meta).max_cost_usd {
            Some(cap) => spent >= cap,
            None => false,
        }
    }
}

struct Task {
    job: Arc<Job>,
    index: usize,
}

struct Queue {
    pending: Mutex<VecDeque<Task>>,
    notify: Notify,
    stopped: AtomicBool,
}

impl Queue {
    fn new() -> Self {
        Self {
            pending: Mutex::new(VecDeque::new()),
            notify: Notify::new(),
            stopped: AtomicBool::new(false),
        }
    }

    fn push(&self, job: Arc<Job>, index: usize) {
        lock(&self.pending).push_back(Task { job, index });
        self.notify.notify_one();
    }

    async fn pop(&self) -> Option<Task> {
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            let next = lock(&self.pending).pop_front();
            if let Some(task) = next {
                return Some(task);
            }
            self.notify.notified().await;
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }
}

pub struct BatchLane {
    root: PathBuf,
    pool: Arc<AdmissionPool>,
    executor: Arc<dyn ItemExecutor>,
    files: Mutex<HashMap<String, FileMeta>>,
    jobs: Mutex<HashMap<String, Arc<Job>>>,
    queue: Arc<Queue>,
    workers_started: AtomicBool,
}

impl BatchLane {
    pub fn open(
        root: PathBuf,
        pool: Arc<AdmissionPool>,
        executor: Arc<dyn ItemExecutor>,
        workers: usize,
    ) -> Arc<Self> {
        let lane = Arc::new(Self {
            root,
            pool,
            executor,
            files: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            queue: Arc::new(Queue::new()),
            workers_started: AtomicBool::new(false),
        });
        lane.recover();
        lane.start_workers(workers);
        lane
    }

    pub fn inert() -> Arc<Self> {
        Arc::new(Self {
            root: std::env::temp_dir()
                .join(format!("manarouter-batch-inert-{}", mr_core::ids::new_id())),
            pool: Arc::new(AdmissionPool::new()),
            executor: Arc::new(InertExecutor),
            files: Mutex::new(HashMap::new()),
            jobs: Mutex::new(HashMap::new()),
            queue: Arc::new(Queue::new()),
            workers_started: AtomicBool::new(false),
        })
    }

    pub fn start_workers(self: &Arc<Self>, workers: usize) {
        if workers == 0 || self.workers_started.swap(true, Ordering::SeqCst) {
            return;
        }
        if tokio::runtime::Handle::try_current().is_err() {
            self.workers_started.store(false, Ordering::SeqCst);
            tracing::warn!(
                "the batch lane was asked to start workers outside a Tokio runtime; items will queue until one is available"
            );
            return;
        }
        for worker in 0..workers {
            let lane = Arc::clone(self);
            tokio::spawn(async move {
                tracing::debug!(worker, "batch worker started");
                while let Some(task) = lane.queue.pop().await {
                    lane.run_task(task).await;
                }
                tracing::debug!(worker, "batch worker stopped");
            });
        }
        tracing::info!(workers, "the batch lane started its workers");
    }

    pub fn shutdown(&self) {
        self.queue.stop();
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn queued(&self) -> usize {
        lock(&self.queue.pending).len()
    }

    fn recover(&self) {
        self.recover_files();
        let jobs_dir = self.root.join("jobs");
        let entries = match std::fs::read_dir(&jobs_dir) {
            Ok(entries) => entries,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    tracing::warn!(
                        dir = %jobs_dir.display(),
                        error = %error,
                        "the batch directory could not be listed; no batches were recovered"
                    );
                }
                return;
            }
        };
        let mut recovered = 0usize;
        for entry in entries.flatten() {
            if self.recover_job(&entry.path()) {
                recovered += 1;
            }
        }
        if recovered > 0 {
            tracing::info!(batches = recovered, "recovered unfinished batches");
        }
    }

    fn recover_files(&self) {
        let files_dir = self.root.join("files");
        let Ok(entries) = std::fs::read_dir(&files_dir) else {
            return;
        };
        let mut files = lock(&self.files);
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            match std::fs::read(&path)
                .ok()
                .and_then(|raw| serde_json::from_slice::<FileMeta>(&raw).ok())
            {
                Some(meta) => {
                    files.insert(meta.id.clone(), meta);
                }
                None => {
                    tracing::warn!(path = %path.display(), "a file record could not be read and was skipped")
                }
            }
        }
    }

    fn register_terminal(&self, dir: &Path, meta: JobMeta) {
        let job = Arc::new(Job {
            id: meta.id.clone(),
            dir: dir.to_path_buf(),
            items: Vec::new(),
            meta: Mutex::new(meta),
            cancelled: AtomicBool::new(true),
            cancelled_notify: Notify::new(),
            outstanding: AtomicUsize::new(0),
            spent: Mutex::new(0.0),
            budget_stopped: AtomicBool::new(false),
        });
        lock(&self.jobs).insert(job.id.clone(), job);
    }

    fn recover_job(&self, dir: &Path) -> bool {
        let meta_path = dir.join("job.json");
        let Some(raw) = std::fs::read(&meta_path).ok() else {
            return false;
        };
        let Ok(mut meta) = serde_json::from_slice::<JobMeta>(&raw) else {
            tracing::warn!(path = %meta_path.display(), "a batch record could not be parsed and was not recovered");
            return false;
        };
        let id = meta.id.clone();
        if meta.status.is_terminal() {
            self.register_terminal(dir, meta);
            return true;
        }

        let items = match std::fs::read(self.file_body_path(&meta.input_file_id)) {
            Ok(bytes) => match parse_input(&bytes) {
                Ok(items) => items,
                Err(refusal) => {
                    meta.status = Status::Failed;
                    meta.failed_at = Some(now_seconds());
                    meta.errors = Some(json!([{
                        "code": refusal.code,
                        "message": refusal.message,
                    }]));
                    let _ = write_atomic(&meta_path, &json_bytes(&meta));
                    tracing::error!(
                        batch = %id,
                        "a recovered batch's input file no longer holds valid items; the batch was marked failed"
                    );
                    self.register_terminal(dir, meta);
                    return true;
                }
            },
            Err(error) => {
                meta.status = Status::Failed;
                meta.failed_at = Some(now_seconds());
                meta.errors = Some(json!([{
                    "code": "input_file_missing",
                    "message": format!("the input file could not be read after a restart: {error}"),
                }]));
                let _ = write_atomic(&meta_path, &json_bytes(&meta));
                tracing::error!(
                    batch = %id,
                    error = %error,
                    "a recovered batch's input file could not be read; the batch was marked failed"
                );
                self.register_terminal(dir, meta);
                return true;
            }
        };

        let settled = load_settled_sync(&dir.join("items"));
        meta.total = items.len();
        let spent_before: f64 = settled.values().map(item_cost).sum();
        let was_cancelled = meta.cancelling_at.is_some();
        let job = Arc::new(Job {
            id,
            dir: dir.to_path_buf(),
            items,
            meta: Mutex::new(meta),
            cancelled: AtomicBool::new(was_cancelled),
            cancelled_notify: Notify::new(),
            outstanding: AtomicUsize::new(0),
            spent: Mutex::new(spent_before),
            budget_stopped: AtomicBool::new(false),
        });

        let mut remaining = 0usize;
        for index in 0..job.items.len() {
            if settled.contains_key(&index) {
                continue;
            }
            job.outstanding.fetch_add(1, Ordering::SeqCst);
            remaining += 1;
            self.queue.push(Arc::clone(&job), index);
        }
        if remaining == 0 {
            job.outstanding.fetch_add(1, Ordering::SeqCst);
            self.queue.push(Arc::clone(&job), ASSEMBLE_ONLY);
        }
        tracing::info!(
            batch = %job.id,
            settled = settled.len(),
            remaining,
            "resumed a batch"
        );
        lock(&self.jobs).insert(job.id.clone(), job);
        true
    }

    fn file_meta_path(&self, id: &str) -> PathBuf {
        self.root.join("files").join(format!("{id}.json"))
    }

    fn file_body_path(&self, id: &str) -> PathBuf {
        self.root.join("files").join(format!("{id}.jsonl"))
    }

    async fn publish_file(
        &self,
        bytes: Vec<u8>,
        filename: Option<String>,
        purpose: &str,
    ) -> Result<FileMeta, String> {
        let meta = FileMeta {
            id: format!("file_{}", mr_core::ids::new_id()),
            bytes: bytes.len() as u64,
            created_at: now_seconds(),
            filename,
            purpose: purpose.to_owned(),
            deleted: false,
        };
        write_atomic_async(self.file_body_path(&meta.id), bytes).await?;
        write_atomic_async(self.file_meta_path(&meta.id), json_bytes(&meta)).await?;
        lock(&self.files).insert(meta.id.clone(), meta.clone());
        Ok(meta)
    }

    pub(crate) async fn put_file(
        &self,
        bytes: Vec<u8>,
        filename: Option<String>,
        purpose: Option<String>,
    ) -> Result<Value, Refusal> {
        let purpose = purpose.unwrap_or_else(|| "batch".to_owned());
        match self.publish_file(bytes, filename, &purpose).await {
            Ok(meta) => Ok(meta.view()),
            Err(error) => Err(Refusal::internal(format!(
                "the file could not be stored: {error}"
            ))),
        }
    }

    fn file(&self, id: &str) -> Option<FileMeta> {
        let files = lock(&self.files);
        files.get(id).filter(|meta| !meta.deleted).cloned()
    }

    fn file_view(&self, id: &str) -> Option<Value> {
        self.file(id).map(|meta| meta.view())
    }

    pub(crate) fn file_name(&self, id: &str) -> Option<String> {
        self.file(id).and_then(|meta| meta.filename)
    }

    pub(crate) async fn file_bytes(&self, id: &str) -> Option<Vec<u8>> {
        self.file(id)?;
        read_async(self.file_body_path(id)).await.ok()
    }

    fn files_view(&self, limit: usize) -> Value {
        let mut all: Vec<FileMeta> = lock(&self.files)
            .values()
            .filter(|meta| !meta.deleted)
            .cloned()
            .collect();
        all.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let page = list_page(&all, 0, limit);
        json!({
            "object": "list",
            "data": page.items.iter().map(|meta| meta.view()).collect::<Vec<_>>(),
            "first_id": page.items.first().map(|meta| meta.id.clone()),
            "last_id": page.items.last().map(|meta| meta.id.clone()),
            "has_more": page.has_more,
        })
    }

    async fn delete_file(&self, id: &str) -> Option<Result<Value, Refusal>> {
        let mut meta = self.file(id)?;
        meta.deleted = true;
        if let Err(error) = write_atomic_async(self.file_meta_path(id), json_bytes(&meta)).await {
            return Some(Err(Refusal::internal(format!(
                "the file could not be deleted: {error}"
            ))));
        }
        lock(&self.files).insert(meta.id.clone(), meta);
        Some(Ok(json!({ "id": id, "object": "file", "deleted": true })))
    }

    async fn submit(
        &self,
        spec: BatchSpec,
        auth: &crate::state::AuthOutcome,
    ) -> Result<Value, Refusal> {
        if spec.endpoint != CHAT_COMPLETIONS_PATH {
            return Err(Refusal::bad_request(
                "unsupported_endpoint",
                format!(
                    "endpoint \"{}\" is not supported; this lane runs \"{CHAT_COMPLETIONS_PATH}\" only",
                    spec.endpoint
                ),
            ));
        }
        if spec.completion_window != "24h" {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "completion_window \"{}\" is not supported; the only accepted value is \"24h\"",
                    spec.completion_window
                ),
            ));
        }
        let Some(file) = self.file(&spec.input_file_id) else {
            return Err(Refusal::not_found("file", &spec.input_file_id));
        };
        if file.purpose != "batch" {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "file \"{}\" was uploaded with purpose \"{}\"; a batch input file must have purpose \"batch\"",
                    file.id, file.purpose
                ),
            ));
        }
        let bytes = read_async(self.file_body_path(&file.id))
            .await
            .map_err(|error| {
                Refusal::internal(format!("the input file could not be read: {error}"))
            })?;
        let items = parse_input(&bytes)?;

        if let crate::state::AuthOutcome::Ok(key) = auth {
            if !key.allow_combos.is_empty() {
                return Err(Refusal::with_status(
                    StatusCode::FORBIDDEN,
                    "key_scope_refused",
                    format!(
                        "this client key is scoped to the combos: {}",
                        key.allow_combos.join(", ")
                    ),
                ));
            }
            for (number, item) in items.iter().enumerate() {
                let model = crate::model_scan::scan_request_head(item.body.as_ref())
                    .model_str_decoded(item.body.as_ref())
                    .map(|model| model.into_owned())
                    .unwrap_or_default();
                if !key.permits(&model, mr_core::dialect::RouteKind::ChatCompletions) {
                    return Err(Refusal::with_status(
                        StatusCode::FORBIDDEN,
                        "key_scope_refused",
                        format!(
                            "line {} asks for model \"{model}\", which this client key is not \
                             permitted to call",
                            number + 1
                        ),
                    ));
                }
            }
        }

        let now = now_seconds();
        let id = format!("batch_{}", mr_core::ids::new_id());
        let dir = self.root.join("jobs").join(&id);
        let meta = JobMeta {
            id: id.clone(),
            input_file_id: file.id.clone(),
            endpoint: spec.endpoint,
            completion_window: spec.completion_window,
            created_at: now,
            in_progress_at: None,
            expires_at: Some(now + 24 * 60 * 60),
            finalizing_at: None,
            completed_at: None,
            failed_at: None,
            cancelling_at: None,
            cancelled_at: None,
            status: Status::Validating,
            total: items.len(),
            completed: 0,
            failed: 0,
            metadata: spec.metadata,
            output_file_id: None,
            error_file_id: None,
            errors: None,
            usage: None,
            max_cost_usd: spec.max_cost_usd,
            budget_exceeded: false,
            stopped_reason: None,
        };
        let job = Arc::new(Job {
            id: id.clone(),
            dir: dir.clone(),
            items,
            meta: Mutex::new(meta.clone()),
            cancelled: AtomicBool::new(false),
            cancelled_notify: Notify::new(),
            outstanding: AtomicUsize::new(0),
            spent: Mutex::new(0.0),
            budget_stopped: AtomicBool::new(false),
        });
        write_atomic_async(dir.join("job.json"), json_bytes(&meta))
            .await
            .map_err(|error| {
                Refusal::internal(format!("the batch could not be stored: {error}"))
            })?;
        lock(&self.jobs).insert(id, Arc::clone(&job));
        for index in 0..job.items.len() {
            job.outstanding.fetch_add(1, Ordering::SeqCst);
            self.queue.push(Arc::clone(&job), index);
        }
        tracing::info!(
            batch = %job.id,
            items = job.items.len(),
            queued = self.queued(),
            "accepted a batch"
        );
        Ok(meta.view())
    }

    fn batch_view(&self, id: &str) -> Option<Value> {
        let job = lock(&self.jobs).get(id).cloned()?;
        let meta = lock(&job.meta).clone();
        Some(meta.view())
    }

    fn batches_view(&self, limit: usize, after: Option<&str>) -> Value {
        let mut all: Vec<JobMeta> = lock(&self.jobs)
            .values()
            .map(|job| lock(&job.meta).clone())
            .collect();
        all.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        let start = after
            .and_then(|after| all.iter().position(|meta| meta.id == after))
            .map(|position| position + 1)
            .unwrap_or(0);
        let page = list_page(&all, start, limit);
        json!({
            "object": "list",
            "data": page.items.iter().map(|meta| meta.view()).collect::<Vec<_>>(),
            "first_id": page.items.first().map(|meta| meta.id.clone()),
            "last_id": page.items.last().map(|meta| meta.id.clone()),
            "has_more": page.has_more,
        })
    }

    async fn cancel(&self, id: &str) -> Option<Result<Value, Refusal>> {
        let job = lock(&self.jobs).get(id).cloned()?;
        if lock(&job.meta).status.is_terminal() {
            let status = lock(&job.meta).status.as_str().to_owned();
            return Some(Err(Refusal::bad_request(
                "invalid_request_error",
                format!("batch \"{id}\" is already {status} and cannot be cancelled"),
            )));
        }
        job.cancelled.store(true, Ordering::SeqCst);
        job.cancelled_notify.notify_waiters();
        let snapshot = {
            let mut meta = lock(&job.meta);
            if meta.cancelling_at.is_none() {
                meta.cancelling_at = Some(now_seconds());
            }
            meta.clone()
        };
        if let Err(error) = self.save_job(&job, &snapshot).await {
            tracing::warn!(batch = %job.id, error = %error, "the cancellation could not be written to disk");
        }
        tracing::info!(batch = %job.id, "batch cancelled; items already dispatched will finish");
        Some(Ok(snapshot.view()))
    }

    async fn run_task(&self, task: Task) {
        let Task { job, index } = task;
        if job.cancelled.load(Ordering::SeqCst) {
            self.retire(&job).await;
            return;
        }
        if job.over_budget() {
            job.budget_stopped.store(true, Ordering::SeqCst);
            self.retire(&job).await;
            return;
        }
        self.mark_in_progress(&job).await;
        let Some(item) = job.items.get(index).cloned() else {
            self.retire(&job).await;
            return;
        };
        if let Some(result) = self.run_item(&job, index, &item).await {
            if let Err(error) = self.persist_item(&job, index, &result).await {
                tracing::error!(
                    batch = %job.id,
                    index,
                    error = %error,
                    "a batch item result could not be written; the item will be re-run if the relay restarts"
                );
                self.retire(&job).await;
                return;
            }
            job.record(&result);
        }
        self.retire(&job).await;
    }

    async fn retire(&self, job: &Arc<Job>) {
        if job.outstanding.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.finish(job).await;
        }
    }

    async fn mark_in_progress(&self, job: &Arc<Job>) {
        let snapshot = {
            let mut meta = lock(&job.meta);
            if meta.status != Status::Validating {
                return;
            }
            meta.status = Status::InProgress;
            meta.in_progress_at = Some(now_seconds());
            meta.clone()
        };
        if let Err(error) = self.save_job(job, &snapshot).await {
            tracing::warn!(batch = %job.id, error = %error, "the batch state could not be written");
        }
    }

    async fn persist_item(
        &self,
        job: &Arc<Job>,
        index: usize,
        result: &ItemResult,
    ) -> Result<(), String> {
        let path = job.dir.join("items").join(format!("{index}.json"));
        write_atomic_async(path, json_bytes(result)).await
    }

    async fn run_item(&self, job: &Arc<Job>, index: usize, item: &BatchItem) -> Option<ItemResult> {
        let mut attempts: u32 = 0;
        let mut gpu_seconds = 0.0f64;
        let mut cold_starts = 0u32;
        let mut admission_waited = Duration::ZERO;

        loop {
            if job.cancelled.load(Ordering::SeqCst) {
                return None;
            }
            attempts += 1;
            let request_id = format!("batch:{}:{}:{}", job.id, index, attempts);
            let planned = self.executor.plan(&item.body);
            let facts = PlanFacts::of(planned.as_ref());

            let mut lease: Option<KvBudgetLease> = match planned.as_ref() {
                Some(plan) => match self
                    .admit(job, plan, &request_id, &mut admission_waited)
                    .await
                {
                    Admitted::Leased(lease) => Some(lease),
                    Admitted::Refused(error) => {
                        let mut result = ItemResult::start(item, &facts, &request_id, attempts);
                        result.gpu_seconds = gpu_seconds;
                        result.cold_starts = cold_starts;
                        result.error = Some(error);
                        return Some(result);
                    }
                    Admitted::Cancelled => return None,
                },
                None => None,
            };

            let sent = Instant::now();
            let reply = self
                .executor
                .execute(ItemRequest {
                    uri: chat_uri(),
                    body: item.body.clone(),
                    pre_admitted: facts.provider_id.clone(),
                })
                .await;
            let elapsed = sent.elapsed().as_secs_f64();
            gpu_seconds += elapsed;
            cold_starts += reply.cold_starts;

            if reply.status.is_success() {
                if let Some(lease) = lease.as_mut() {
                    lease.mark_success();
                }
            }
            drop(lease.take());

            let body = response_body(&reply.body);
            let (prompt_tokens, completion_tokens) = usage_tokens(&body);
            if reply.status.is_success() {
                let mut result = ItemResult::start(item, &facts, &request_id, attempts);
                result.ok = true;
                result.status = reply.status.as_u16();
                result.gpu_seconds = gpu_seconds;
                result.cold_starts = cold_starts;
                result.prompt_tokens = prompt_tokens;
                result.completion_tokens = completion_tokens;
                result.response = Some(body);
                return Some(result);
            }

            let error = item_error(&reply, &body);
            if attempts >= MAX_ATTEMPTS || !retryable(&reply, &error) {
                let mut result = ItemResult::start(item, &facts, &request_id, attempts);
                result.status = reply.status.as_u16();
                result.gpu_seconds = gpu_seconds;
                result.cold_starts = cold_starts;
                result.response = Some(body);
                result.error = Some(error);
                return Some(result);
            }
            let delay = retry_delay(attempts, &reply.headers);
            tracing::warn!(
                batch = %job.id,
                index,
                status = reply.status.as_u16(),
                attempt = attempts,
                wait_ms = delay.as_millis() as u64,
                "a batch item attempt failed transiently; retrying"
            );
            wait_or_cancel(job, delay).await;
        }
    }

    async fn admit(
        &self,
        job: &Arc<Job>,
        plan: &ItemPlan,
        request_id: &str,
        waited: &mut Duration,
    ) -> Admitted {
        loop {
            let billing = self.executor.store().map(|store| GpuBilling {
                store,
                provider_id: plan.provider_id.clone(),
                model: plan.model.clone(),
                price_per_second: plan.price_per_second,
                account_id: None,
                started: Instant::now(),
            });
            let denial = match self.pool.reserve(
                plan.provider_id.clone(),
                request_id.to_owned(),
                plan.tokens,
                plan.limits,
                billing,
            ) {
                Ok(lease) => return Admitted::Leased(lease),
                Err(denial) => denial,
            };

            if matches!(denial, KvBudgetDenial::ContextExceeded) {
                return Admitted::Refused(ItemError {
                    code: "kv_budget_exceeded".to_owned(),
                    message: format!(
                        "the item is larger than the model context configured for endpoint \"{}\" ({} tokens estimated)",
                        plan.provider_id, plan.tokens
                    ),
                });
            }
            if matches!(denial, KvBudgetDenial::PoolTooSmall) {
                return Admitted::Refused(ItemError {
                    code: "kv_budget_exceeded".to_owned(),
                    message: format!(
                        "the KV-token budget configured for endpoint \"{}\" is smaller than this item ({} tokens estimated)",
                        plan.provider_id, plan.tokens
                    ),
                });
            }

            let reason = if matches!(denial, KvBudgetDenial::PoolFull) {
                "pool-full"
            } else {
                "concurrency-full"
            };
            let delay = backoff(*waited + RETRY_BASE);
            if *waited + delay > ADMISSION_WAIT {
                return Admitted::Refused(ItemError {
                    code: "kv_budget_exceeded".to_owned(),
                    message: format!(
                        "endpoint \"{}\" stayed at its KV-token limit for {} seconds, so the item was never dispatched",
                        plan.provider_id,
                        ADMISSION_WAIT.as_secs()
                    ),
                });
            }
            tracing::debug!(
                batch = %job.id,
                provider = %plan.provider_id,
                reason,
                wait_ms = delay.as_millis() as u64,
                "waiting for KV-token admission"
            );
            wait_or_cancel(job, delay).await;
            if job.cancelled.load(Ordering::SeqCst) {
                return Admitted::Cancelled;
            }
            *waited += delay;
        }
    }

    async fn finish(&self, job: &Arc<Job>) {
        let settled = self.load_settled(job).await;
        let results: Vec<ItemResult> = settled.values().cloned().collect();

        let mut output: Vec<u8> = Vec::new();
        let mut errors: Vec<u8> = Vec::new();
        let mut completed = 0usize;
        let mut failed = 0usize;
        for index in 0..job.items.len() {
            let Some(result) = settled.get(&index) else {
                continue;
            };
            if result.ok {
                completed += 1;
            } else {
                failed += 1;
                tracing::debug!(
                    batch = %job.id,
                    index,
                    attempts = result.attempts,
                    code = result.error.as_ref().map(|error| error.code.as_str()).unwrap_or("unknown"),
                    "a batch item ended in an error"
                );
            }
            let mut line = match serde_json::to_vec(&result.line()) {
                Ok(line) => line,
                Err(error) => {
                    tracing::warn!(batch = %job.id, index, error = %error, "an item result could not be encoded");
                    continue;
                }
            };
            line.push(b'\n');
            if result.ok {
                output.extend_from_slice(&line);
            } else {
                errors.extend_from_slice(&line);
            }
        }

        let output_file_id = if completed + failed > 0 {
            match self
                .publish_file(
                    output,
                    Some(format!("{}-output.jsonl", job.id)),
                    "batch_output",
                )
                .await
            {
                Ok(meta) => Some(meta.id),
                Err(error) => {
                    tracing::error!(batch = %job.id, error = %error, "the batch output file could not be written");
                    None
                }
            }
        } else {
            None
        };
        let error_file_id = if failed > 0 {
            match self
                .publish_file(
                    errors,
                    Some(format!("{}-errors.jsonl", job.id)),
                    "batch_output",
                )
                .await
            {
                Ok(meta) => Some(meta.id),
                Err(error) => {
                    tracing::error!(batch = %job.id, error = %error, "the batch error file could not be written");
                    None
                }
            }
        } else {
            None
        };

        let usage = summarize(&results);
        let cancelled = job.cancelled.load(Ordering::SeqCst);
        let budget_exceeded = job.budget_stopped.load(Ordering::SeqCst) || job.over_budget();
        let now = now_seconds();
        let snapshot = {
            let mut meta = lock(&job.meta);
            meta.completed = completed;
            meta.failed = failed;
            meta.output_file_id = output_file_id;
            meta.error_file_id = error_file_id;
            meta.usage = usage;
            meta.finalizing_at = Some(now);
            if cancelled || budget_exceeded {
                meta.status = Status::Cancelled;
                meta.cancelled_at = Some(now);
                meta.budget_exceeded = budget_exceeded;
                meta.stopped_reason = Some(if budget_exceeded {
                    "max_cost_usd_exceeded".to_owned()
                } else {
                    "cancelled".to_owned()
                });
            } else {
                meta.status = Status::Completed;
                meta.completed_at = Some(now);
            }
            meta.clone()
        };
        if let Err(error) = self.save_job(job, &snapshot).await {
            tracing::error!(batch = %job.id, error = %error, "the finished batch could not be written to disk");
        }
        tracing::info!(
            batch = %job.id,
            status = snapshot.status.as_str(),
            completed,
            failed,
            gpu_seconds = snapshot.usage.as_ref().map(|usage| usage.gpu_seconds).unwrap_or(0.0),
            "a batch finished"
        );
    }

    async fn load_settled(&self, job: &Arc<Job>) -> BTreeMap<usize, ItemResult> {
        let dir = job.dir.join("items");
        match tokio::task::spawn_blocking(move || load_settled_sync(&dir)).await {
            Ok(settled) => settled,
            Err(error) => {
                tracing::error!(batch = %job.id, error = %error, "the item results could not be read back");
                BTreeMap::new()
            }
        }
    }

    async fn save_job(&self, job: &Arc<Job>, meta: &JobMeta) -> Result<(), String> {
        write_atomic_async(job.dir.join("job.json"), json_bytes(meta)).await
    }
}

enum Admitted {
    Leased(KvBudgetLease),
    Refused(ItemError),
    Cancelled,
}

#[derive(Debug, Default, Clone)]
struct PlanFacts {
    provider_id: Option<String>,
    model: Option<String>,
    price_per_second: Option<f64>,
}

impl PlanFacts {
    fn of(plan: Option<&ItemPlan>) -> Self {
        match plan {
            Some(plan) => Self {
                provider_id: Some(plan.provider_id.clone()),
                model: Some(plan.model.clone()),
                price_per_second: plan.price_per_second,
            },
            None => Self::default(),
        }
    }
}

fn chat_uri() -> Uri {
    Uri::from_static(CHAT_COMPLETIONS_PATH)
}

fn response_body(bytes: &[u8]) -> Value {
    match serde_json::from_slice(bytes) {
        Ok(body) => body,
        Err(_) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
    }
}

fn usage_tokens(body: &Value) -> (Option<u64>, Option<u64>) {
    let usage = body.get("usage");
    let get = |name: &str| -> Option<u64> {
        usage
            .and_then(|usage| usage.get(name))
            .and_then(Value::as_u64)
    };
    (get("prompt_tokens"), get("completion_tokens"))
}

fn item_error(reply: &ItemReply, body: &Value) -> ItemError {
    let error = body.get("error");
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            error
                .and_then(|error| error.get("type"))
                .and_then(Value::as_str)
                .map(|kind| format!("the provider reported \"{kind}\""))
        })
        .unwrap_or_else(|| {
            let text = String::from_utf8_lossy(&reply.body).trim().to_owned();
            if text.is_empty() {
                format!("the provider returned {} with no body", reply.status)
            } else {
                text.chars().take(200).collect()
            }
        });
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("upstream_error_{}", reply.status.as_u16()));
    ItemError { code, message }
}

fn retryable(reply: &ItemReply, error: &ItemError) -> bool {
    if reply.status.is_server_error() || reply.status == StatusCode::REQUEST_TIMEOUT {
        return true;
    }
    if reply.status == StatusCode::TOO_MANY_REQUESTS {
        return error.code == "no_usable_accounts";
    }
    error.code == "kv_budget_exceeded" && reply.status == StatusCode::SERVICE_UNAVAILABLE
}

fn retry_delay(attempt: u32, headers: &HeaderMap) -> Duration {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| Duration::from_secs(seconds).min(RETRY_CAP))
        .unwrap_or_else(|| backoff(RETRY_BASE * attempt.max(1)))
}

fn backoff(waited: Duration) -> Duration {
    waited.saturating_mul(2).min(RETRY_CAP)
}

async fn wait_or_cancel(job: &Job, delay: Duration) {
    tokio::select! {
        () = tokio::time::sleep(delay) => {}
        () = job.cancelled_notify.notified() => {}
    }
}

fn load_settled_sync(dir: &Path) -> BTreeMap<usize, ItemResult> {
    let mut settled = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return settled;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(index) = name
            .strip_suffix(".json")
            .and_then(|index| index.parse::<usize>().ok())
        else {
            continue;
        };
        match std::fs::read(entry.path())
            .ok()
            .and_then(|raw| serde_json::from_slice::<ItemResult>(&raw).ok())
        {
            Some(result) => {
                settled.insert(index, result);
            }
            None => tracing::warn!(
                path = %entry.path().display(),
                "an item result could not be read; the item will be re-run"
            ),
        }
    }
    settled
}

fn item_cost(result: &ItemResult) -> f64 {
    let Some(price) = result.price_per_second else {
        return 0.0;
    };
    let boot = boot_profile(price)
        .map(|profile| f64::from(result.cold_starts) * profile.boot_seconds * price)
        .unwrap_or(0.0);
    result.gpu_seconds * price + boot
}

fn summarize(results: &[ItemResult]) -> Option<BatchUsage> {
    if results.is_empty() {
        return None;
    }
    let mut usage = BatchUsage::default();
    let mut cost = 0.0f64;
    let mut priced = true;
    let mut boot_cost = 0.0f64;
    let mut boots_known = true;
    let mut card: Option<String> = None;
    let mut card_mixed = false;
    let mut provider: Option<String> = None;
    let mut provider_mixed = false;
    let mut model: Option<String> = None;
    let mut model_mixed = false;

    for result in results {
        usage.gpu_seconds += result.gpu_seconds;
        usage.cold_starts += u64::from(result.cold_starts);
        usage.prompt_tokens = usage
            .prompt_tokens
            .saturating_add(result.prompt_tokens.unwrap_or(0));
        usage.completion_tokens = usage
            .completion_tokens
            .saturating_add(result.completion_tokens.unwrap_or(0));

        match result.price_per_second {
            Some(price) => {
                cost += result.gpu_seconds * price;
                match boot_profile(price) {
                    Some(profile) => {
                        boot_cost += f64::from(result.cold_starts) * profile.boot_seconds * price;
                        match &card {
                            None => card = Some(profile.card.to_owned()),
                            Some(current) if current != profile.card => card_mixed = true,
                            _ => {}
                        }
                    }
                    None => boots_known = false,
                }
            }
            None => {
                priced = false;
                boots_known = false;
            }
        }

        match (&provider, &result.provider_id) {
            (_, None) => provider_mixed = true,
            (None, Some(value)) => provider = Some(value.clone()),
            (Some(current), Some(value)) if current != value => provider_mixed = true,
            _ => {}
        }
        match (&model, &result.model) {
            (_, None) => model_mixed = true,
            (None, Some(value)) => model = Some(value.clone()),
            (Some(current), Some(value)) if current != value => model_mixed = true,
            _ => {}
        }
    }

    usage.total_tokens = usage.prompt_tokens.saturating_add(usage.completion_tokens);
    usage.cost_usd = if priced { Some(cost) } else { None };
    usage.boot_cost_usd = if usage.cold_starts == 0 {
        Some(0.0)
    } else if priced && boots_known {
        Some(boot_cost)
    } else {
        None
    };
    usage.card = if card_mixed { None } else { card };
    usage.provider = if provider_mixed { None } else { provider };
    usage.model = if model_mixed { None } else { model };
    Some(usage)
}

fn parse_input(bytes: &[u8]) -> Result<Vec<BatchItem>, Refusal> {
    let mut items: Vec<BatchItem> = Vec::new();
    let mut seen: HashMap<String, usize> = HashMap::new();
    for (number, line) in bytes.split(|byte| *byte == b'\n').enumerate() {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.iter().all(|byte| byte.is_ascii_whitespace()) {
            continue;
        }
        let value: Value = serde_json::from_slice(line).map_err(|error| {
            Refusal::bad_request(
                "invalid_request_error",
                format!("line {} is not valid JSON: {error}", number + 1),
            )
        })?;
        let custom_id = value
            .get("custom_id")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                Refusal::bad_request(
                    "invalid_request_error",
                    format!("line {} has no string \"custom_id\"", number + 1),
                )
            })?;
        if let Some(first) = seen.insert(custom_id.to_owned(), number + 1) {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} repeats custom_id \"{custom_id}\", which line {first} already used; results are joined on custom_id and it must be unique",
                    number + 1
                ),
            ));
        }
        let body = value
            .get("body")
            .filter(|body| body.is_object())
            .ok_or_else(|| {
                Refusal::bad_request(
                    "invalid_request_error",
                    format!("line {} has no object \"body\"", number + 1),
                )
            })?;
        if body.get("model").and_then(Value::as_str).is_none() {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!("line {} has no string \"body.model\"", number + 1),
            ));
        }
        if body.get("stream").and_then(Value::as_bool) == Some(true) {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} asks for \"stream\": true; a batch item must be a non-streaming request",
                    number + 1
                ),
            ));
        }
        let body = serde_json::to_vec(body).map_err(|error| {
            Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} has a body that cannot be encoded: {error}",
                    number + 1
                ),
            )
        })?;
        if body.len() > MAX_ITEM_BODY_BYTES {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!(
                    "line {} has a request body of {} bytes, over the {MAX_ITEM_BODY_BYTES}-byte cap for one batch item",
                    number + 1,
                    body.len()
                ),
            ));
        }
        items.push(BatchItem {
            custom_id: custom_id.to_owned(),
            body: Bytes::from(body),
        });
        if items.len() > MAX_ITEMS {
            return Err(Refusal::bad_request(
                "invalid_request_error",
                format!("the input file holds more than {MAX_ITEMS} items"),
            ));
        }
    }
    if items.is_empty() {
        return Err(Refusal::bad_request(
            "invalid_request_error",
            "the input file holds no items",
        ));
    }
    Ok(items)
}

pub async fn create_file(
    State(app): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<FileParams>,
    _: Authorized,
    request: Request,
) -> Response {
    let is_form = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim_start().starts_with("multipart/form-data"))
        .unwrap_or(false);
    let (bytes, filename, purpose) = if is_form {
        let form = match Multipart::from_request(request, &()).await {
            Ok(form) => form,
            Err(error) => {
                return Refusal::bad_request(
                    "invalid_request_error",
                    format!("the upload form could not be read: {error}"),
                )
                .into_response()
            }
        };
        match read_upload_form(form).await {
            Ok(parts) => parts,
            Err(refusal) => return refusal.into_response(),
        }
    } else {
        let bytes = match crate::server::read_body(request.into_body(), MAX_FILE_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => return error.into_response(),
        };
        (bytes.to_vec(), params.filename, params.purpose)
    };
    if let Err(refusal) = require_supported_purpose(purpose.as_deref()) {
        return refusal.into_response();
    }
    crate::local_api::json_result(app.batch.put_file(bytes, filename, purpose).await)
}

fn require_supported_purpose(purpose: Option<&str>) -> Result<(), Refusal> {
    match purpose {
        None | Some("batch") | Some("fine-tune") => Ok(()),
        Some(purpose) => Err(Refusal::bad_request(
            "invalid_request_error",
            format!(
                "purpose \"{purpose}\" is not supported here; a file must be uploaded with purpose \"batch\" or \"fine-tune\""
            ),
        )),
    }
}

async fn read_upload_form(
    mut form: Multipart,
) -> Result<(Vec<u8>, Option<String>, Option<String>), Refusal> {
    let mut bytes: Option<Vec<u8>> = None;
    let mut filename: Option<String> = None;
    let mut purpose: Option<String> = None;
    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(error) => {
                return Err(Refusal::bad_request(
                    "invalid_request_error",
                    format!("the upload form could not be read: {error}"),
                ))
            }
        };
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "file" => {
                if bytes.is_some() {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        "the upload form must contain exactly one \"file\" part",
                    ));
                }
                filename = field.file_name().map(str::to_owned);
                match field.bytes().await {
                    Ok(part) => bytes = Some(part.to_vec()),
                    Err(error) => {
                        return Err(Refusal::bad_request(
                            "invalid_request_error",
                            format!("the \"file\" part could not be read: {error}"),
                        ))
                    }
                }
            }
            "purpose" => match field.text().await {
                Ok(text) => purpose = Some(text),
                Err(error) => {
                    return Err(Refusal::bad_request(
                        "invalid_request_error",
                        format!("the \"purpose\" field could not be read: {error}"),
                    ))
                }
            },
            _ => {}
        }
    }
    match bytes {
        Some(bytes) => Ok((bytes, filename, purpose)),
        None => Err(Refusal::bad_request(
            "invalid_request_error",
            "the upload form has no \"file\" part",
        )),
    }
}

pub async fn list_files(
    State(app): State<AppState>,
    Query(params): Query<ListParams>,
    _: Authorized,
) -> Response {
    crate::server::json_response(StatusCode::OK, app.batch.files_view(limit(&params)))
}

pub async fn retrieve_file(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
) -> Response {
    match app.batch.file_view(&id) {
        Some(view) => crate::server::json_response(StatusCode::OK, view),
        None => Refusal::not_found("file", &id).into_response(),
    }
}

pub async fn file_content(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
) -> Response {
    match app.batch.file_bytes(&id).await {
        Some(bytes) => {
            let mut response = Response::new(AxumBody::from(bytes));
            *response.status_mut() = StatusCode::OK;
            response.headers_mut().insert(
                "content-type",
                axum::http::HeaderValue::from_static("application/jsonl"),
            );
            response
        }
        None => Refusal::not_found("file", &id).into_response(),
    }
}

pub async fn delete_file(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
) -> Response {
    match app.batch.delete_file(&id).await {
        Some(Ok(view)) => crate::server::json_response(StatusCode::OK, view),
        Some(Err(refusal)) => refusal.into_response(),
        None => Refusal::not_found("file", &id).into_response(),
    }
}

pub async fn create_batch(
    State(app): State<AppState>,
    Authorized(auth): Authorized,
    body: AxumBody,
) -> Response {
    let bytes = match crate::server::read_body(body, MAX_FILE_BYTES).await {
        Ok(bytes) => bytes,
        Err(error) => return error.into_response(),
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(error) => {
            return Refusal::bad_request(
                "invalid_request_error",
                format!("the request body is not valid JSON: {error}"),
            )
            .into_response()
        }
    };
    let Some(input_file_id) = value.get("input_file_id").and_then(Value::as_str) else {
        return Refusal::bad_request(
            "invalid_request_error",
            "the request body has no string \"input_file_id\"",
        )
        .into_response();
    };
    let spec = BatchSpec {
        input_file_id: input_file_id.to_owned(),
        endpoint: value
            .get("endpoint")
            .and_then(Value::as_str)
            .unwrap_or(CHAT_COMPLETIONS_PATH)
            .to_owned(),
        completion_window: value
            .get("completion_window")
            .and_then(Value::as_str)
            .unwrap_or("24h")
            .to_owned(),
        metadata: value.get("metadata").cloned(),
        max_cost_usd: match parse_max_cost_usd(value.get("max_cost_usd")) {
            Ok(cap) => cap,
            Err(refusal) => return refusal.into_response(),
        },
    };
    crate::local_api::json_result(app.batch.submit(spec, &auth).await)
}

pub async fn list_batches(
    State(app): State<AppState>,
    Query(params): Query<ListParams>,
    _: Authorized,
) -> Response {
    crate::server::json_response(
        StatusCode::OK,
        app.batch
            .batches_view(limit(&params), params.after.as_deref()),
    )
}

pub async fn retrieve_batch(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
) -> Response {
    match app.batch.batch_view(&id) {
        Some(view) => crate::server::json_response(StatusCode::OK, view),
        None => Refusal::not_found("batch", &id).into_response(),
    }
}

pub async fn cancel_batch(
    State(app): State<AppState>,
    RoutePath(id): RoutePath<String>,
    _: Authorized,
) -> Response {
    match app.batch.cancel(&id).await {
        Some(Ok(view)) => crate::server::json_response(StatusCode::OK, view),
        Some(Err(refusal)) => refusal.into_response(),
        None => Refusal::not_found("batch", &id).into_response(),
    }
}

struct BatchSpec {
    input_file_id: String,
    endpoint: String,
    completion_window: String,
    metadata: Option<Value>,
    max_cost_usd: Option<f64>,
}

const MAX_COST_CEILING: f64 = 1000.0;

fn parse_max_cost_usd(value: Option<&Value>) -> Result<Option<f64>, Refusal> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let Some(cap) = value.as_f64() else {
        return Err(Refusal::bad_request(
            "invalid_request_error",
            format!("\"max_cost_usd\" must be a number of dollars, not {value}"),
        ));
    };
    if !cap.is_finite() || cap <= 0.0 || cap > MAX_COST_CEILING {
        return Err(Refusal::bad_request(
            "invalid_request_error",
            format!(
                "\"max_cost_usd\" must be greater than zero and at most {MAX_COST_CEILING}, not {cap}"
            ),
        ));
    }
    Ok(Some(cap))
}

#[derive(Debug, Deserialize)]
pub struct FileParams {
    filename: Option<String>,
    purpose: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ListParams {
    limit: Option<usize>,
    after: Option<String>,
}

fn limit(params: &ListParams) -> usize {
    params.limit.unwrap_or(20).clamp(1, 100)
}

#[derive(Debug, Clone)]
struct BatchItem {
    custom_id: String,
    body: Bytes,
}

fn round_to(value: f64, scale: f64) -> f64 {
    (value * scale).round() / scale
}

struct InertExecutor;

impl ItemExecutor for InertExecutor {
    fn plan(&self, _body: &[u8]) -> Option<ItemPlan> {
        None
    }

    fn store(&self) -> Option<Arc<mr_core::store::Store>> {
        None
    }

    fn execute<'a>(&'a self, _request: ItemRequest) -> ItemFuture<'a> {
        Box::pin(async {
            ItemReply {
                status: StatusCode::INTERNAL_SERVER_ERROR,
                headers: HeaderMap::new(),
                body: Bytes::from_static(
                    br#"{"error":{"message":"the batch lane is not wired to a relay","type":"internal_error","code":"internal_error"}}"#,
                ),
                cold_starts: 0,
            }
        })
    }
}
