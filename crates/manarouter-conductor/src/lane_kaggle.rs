use std::collections::{BTreeMap, HashMap};
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{header, Request};
use mr_core::lane::kaggle::{
    accelerator_quota_request, cancel_session_request, classify_tool_result,
    create_session_request, first_text_content, map_session_status, mcp_tool_call,
    parse_mcp_response, save_notebook_request_with_timeout, session_status_request, FineTuneJob,
    McpReply, NotebookState, ToolOutcome, MCP_ENDPOINT, TOOL_ACCELERATOR_QUOTA,
    TOOL_CANCEL_SESSION, TOOL_CREATE_SESSION, TOOL_DOWNLOAD_OUTPUT, TOOL_LIST_OUTPUT,
    TOOL_SAVE_NOTEBOOK, TOOL_SESSION_STATUS, TOOL_USER_PROFILE, UNAUTHENTICATED_TEXT,
};
use mr_core::rental::RentalPlatform;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

use crate::api::{error_body, relay_control_url, sync_client, ApiError, TypedJson};
use crate::gpu_api::rental_credential_id;
use crate::state::AppState;

const MAX_DEADLINE_SECS: u64 = 43_200;
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";
const MCP_ACCEPT: &str = "application/json, text/event-stream";
const MCP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_MCP_RESPONSE_BYTES: usize = 8 << 20;
const KAGGLE_CLI_DELETE_ARGS: [&str; 2] = ["kernels", "delete"];
const KAGGLE_LOG_STREAM_BASE: &str = "https://www.kaggle.com/api/v1/kernels/logs/stream";
const LOG_STREAM_TIMEOUT: Duration = Duration::from_secs(75);
const LOG_STREAM_IDLE: Duration = Duration::from_secs(8);
const WAKE_DEDUPE_WINDOW: Duration = Duration::from_secs(15 * 60);
const LOG_WAIT_SECS: u64 = 45;
const MAX_LOG_BYTES: usize = 4 << 20;
const SERVE_SUPERVISOR_INTERVAL: Duration = Duration::from_secs(15);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStateEnum {
    Submitted,
    Running,
    Complete,
    Failed,
    Expired,
}

impl RunStateEnum {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Running => "running",
            Self::Complete => "complete",
            Self::Failed => "failed",
            Self::Expired => "expired",
        }
    }
}

#[derive(Debug, Clone)]
struct RunState {
    run_id: String,
    account: String,
    model: String,
    dataset_sources: Vec<String>,
    accelerator: String,
    deadline_secs: u64,
    submitted_at: u64,
    submitted_instant: Instant,
    slug: String,
    kernel_session_id: Option<i64>,
    state: RunStateEnum,
}

#[derive(Debug, Default, Clone)]
struct RunRegistry {
    runs: Arc<Mutex<Vec<RunState>>>,
}

impl RunRegistry {
    async fn insert(&self, run: RunState) {
        self.runs.lock().await.push(run);
    }

    async fn get(&self, run_id: &str) -> Option<RunState> {
        self.runs
            .lock()
            .await
            .iter()
            .find(|r| r.run_id == run_id)
            .cloned()
    }

    async fn update(&self, run_id: &str, updated: RunState) {
        let mut runs = self.runs.lock().await;
        if let Some(pos) = runs.iter().position(|r| r.run_id == run_id) {
            runs[pos] = updated;
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct KaggleState {
    registry: RunRegistry,
    serves: ServeRegistry,
    serve_transitions: Arc<Mutex<()>>,
    journal: Arc<Mutex<Option<mr_core::rental_journal::RentalJournal>>>,
    wake_lock: Arc<Mutex<()>>,
}

impl KaggleState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_journal() -> Self {
        let journal = match mr_core::rental_journal::RentalJournal::open_default() {
            Ok(journal) => {
                let recovered = journal.live().len();
                if recovered > 0 {
                    tracing::info!(
                        sessions = recovered,
                        path = %journal.path().display(),
                        "found live serve sessions in the rental journal"
                    );
                }
                Some(journal)
            }
            Err(error) => {
                tracing::warn!(%error, "the rental journal could not be opened; sessions will not                     survive a restart of this conductor");
                None
            }
        };
        Self {
            journal: Arc::new(Mutex::new(journal)),
            ..Self::default()
        }
    }

    pub async fn recover_serves(&self) {
        let recovered = {
            let guard = self.journal.lock().await;
            let Some(journal) = guard.as_ref() else {
                return;
            };
            journal.live()
        };
        let mut reinstated = 0usize;
        for record in recovered {
            let Some(run) = ServeRunState::recover(record, epoch_seconds()) else {
                continue;
            };
            self.serves.insert(run).await;
            reinstated += 1;
        }
        if reinstated > 0 {
            tracing::info!(
                sessions = reinstated,
                "reinstated serve sessions recovered from disk"
            );
        }
    }

    async fn remember_serve(&self, session: mr_core::rental_journal::RentalSession) {
        let mut guard = self.journal.lock().await;
        let Some(journal) = guard.as_mut() else {
            return;
        };
        if let Err(error) = journal.upsert(session) {
            tracing::warn!(%error, "a serve session could not be written to the rental journal");
        }
    }

    async fn forget_serve(&self, run_id: &str, state: &str) {
        let mut guard = self.journal.lock().await;
        let Some(journal) = guard.as_mut() else {
            return;
        };
        if let Err(error) = journal.mark_ended(run_id, state, epoch_seconds()) {
            tracing::warn!(%error, "a serve session could not be marked ended in the rental journal");
        }
    }
}

#[derive(Debug)]
enum KaggleError {
    Api(ApiError),
    DeadlineExceeded,
    NotFound(String),
    Unauthenticated,
    CancelWithoutSession,
    KaggleApi(String),
    Internal(String),
}

impl From<ApiError> for KaggleError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<KaggleError> for (StatusCode, Json<Value>) {
    fn from(error: KaggleError) -> Self {
        let (status, code, message) = match &error {
            KaggleError::Api(_) => unreachable!("the Api variant renders through ApiError"),
            KaggleError::DeadlineExceeded => (
                StatusCode::GATEWAY_TIMEOUT,
                "kaggle_deadline_exceeded",
                "the run passed its deadline",
            ),
            KaggleError::NotFound(msg) => (StatusCode::NOT_FOUND, "run_not_found", msg.as_str()),
            KaggleError::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                "kaggle_unauthenticated",
                "Kaggle rejected the credential as Unauthenticated; set the account KGAT token in                  the vault",
            ),
            KaggleError::CancelWithoutSession => (
                StatusCode::CONFLICT,
                "session_id_unknown",
                "this run has no cancellation handle",
            ),
            KaggleError::KaggleApi(msg) => {
                (StatusCode::BAD_GATEWAY, "kaggle_api_error", msg.as_str())
            }
            KaggleError::Internal(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                msg.as_str(),
            ),
        };
        (status, Json(error_body(code, message, Vec::new())))
    }
}

impl IntoResponse for KaggleError {
    fn into_response(self) -> axum::response::Response {
        match self {
            KaggleError::Api(error) => error.into_response(),
            other => {
                let (status, body): (StatusCode, Json<Value>) = other.into();
                (status, body).into_response()
            }
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct KaggleJobSpec {
    pub account: String,
    pub username: String,
    pub model: String,
    pub script: String,
    #[serde(default)]
    pub dataset_sources: Vec<String>,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_true")]
    pub enable_internet: bool,
    #[serde(default)]
    pub accelerator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slug: Option<String>,
    #[serde(default)]
    pub deadline_secs: Option<u64>,
}

fn default_language() -> String {
    "python".to_owned()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub struct ListRunsResponse {
    pub runs: Vec<RunListItem>,
}

#[derive(Debug, Serialize)]
pub struct RunListItem {
    pub run_id: String,
    pub state: String,
    pub model: String,
    pub slug: String,
    pub submitted_at: String,
}

#[derive(Debug, Deserialize)]
pub struct DeleteKernelSpec {
    pub account: String,
    pub r#ref: String,
}

fn configured_kaggle_accounts(config: &mr_core::config::Config) -> Vec<String> {
    config
        .rental_accounts
        .iter()
        .filter(|a| a.platform == RentalPlatform::Kaggle)
        .map(|a| a.id.clone())
        .collect()
}

async fn kaggle_credential(state: &AppState, account_name: &str) -> Result<String, KaggleError> {
    let config = state.current_config().await;
    let Some(account) = config.rental_accounts.iter().find(|a| a.id == account_name) else {
        return Err(KaggleError::Api(ApiError::bad(
            "unknown_account",
            format!(
                "there is no rental account with id {account_name}; configured Kaggle accounts: {:?}",
                configured_kaggle_accounts(&config)
            ),
        )));
    };
    if account.platform != RentalPlatform::Kaggle {
        return Err(KaggleError::Api(ApiError::bad(
            "unsupported_platform",
            format!(
                "rental account {account_name} is a {} account, not a kaggle one",
                account.platform.as_str()
            ),
        )));
    }
    let secret_ref = account
        .secret_ref
        .clone()
        .unwrap_or_else(|| rental_credential_id(account_name));
    let vault = state.vault.lock().await;
    vault
        .get(&secret_ref)
        .map_err(|e| {
            KaggleError::Internal(format!(
                "the Kaggle credential at {secret_ref} could not be read from the vault: {e}"
            ))
        })?
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| {
            KaggleError::Api(ApiError::bad(
                "missing_credential",
                format!(
                    "rental account {account_name} has no KGAT token at {secret_ref} in the vault"
                ),
            ))
        })
}

fn search_path_for(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

fn resolve_kaggle_cli() -> Option<PathBuf> {
    if let Some(found) = search_path_for("kaggle") {
        return Some(found);
    }
    let home = std::env::var_os("HOME")?;
    let candidate = PathBuf::from(home).join(".local/bin/kaggle");
    candidate.is_file().then_some(candidate).filter(|path| {
        std::process::Command::new(path)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    })
}

fn kaggle_cli_env(
    token: &str,
    scratch_home: &FsPath,
    config_dir: &FsPath,
) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("KAGGLE_API_TOKEN".to_owned(), token.to_owned()),
        ("HOME".to_owned(), scratch_home.display().to_string()),
        (
            "KAGGLE_CONFIG_DIR".to_owned(),
            config_dir.display().to_string(),
        ),
    ])
}

fn validated_deadline(deadline_secs: Option<u64>) -> Result<u64, KaggleError> {
    let deadline_secs = deadline_secs.unwrap_or(MAX_DEADLINE_SECS);
    if deadline_secs > MAX_DEADLINE_SECS {
        return Err(KaggleError::Api(ApiError::bad(
            "deadline_exceeds_cap",
            format!(
                "deadline_secs ({deadline_secs}) exceeds Kaggle's 12 h session cap (43200 s); we refuse to submit rather than silently clamp"
            ),
        )));
    }
    Ok(deadline_secs)
}

fn validated_kernel_ref(slug: &str) -> Result<String, KaggleError> {
    let trimmed = slug.trim();
    let valid_part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && !part.starts_with('-')
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    let parts: Vec<&str> = trimmed.split('/').collect();
    if parts.len() != 2 || !valid_part(parts[0]) || !valid_part(parts[1]) {
        return Err(KaggleError::Api(ApiError::bad(
            "invalid_kernel_ref",
            format!(
                "'{slug}' is not a full Kaggle notebook ref; it must be the owner/kernel-slug form \
                 (for example 'maitwo/my-kernel'), because a bare slug names no account to delete \
                 from"
            ),
        )));
    }
    Ok(trimmed.to_owned())
}

fn cli_output_tail(bytes: &[u8]) -> String {
    const LIMIT: usize = 1_500;
    let text = String::from_utf8_lossy(bytes);
    let text = text.trim();
    let count = text.chars().count();
    if count <= LIMIT {
        return text.to_owned();
    }
    let tail: String = text.chars().skip(count - LIMIT).collect();
    format!("…{tail}")
}

async fn save_and_start_session(
    token: &str,
    save_request: Value,
    slug: &str,
    enable_internet: bool,
    machine_shape: &str,
) -> Result<(Value, Option<i64>), KaggleError> {
    let saved = mcp_call(token, TOOL_SAVE_NOTEBOOK, save_request).await?;
    if save_notebook_refusal(&saved).is_some() {
        return Ok((saved, None));
    }
    let request = create_session_request(
        slug,
        "python",
        "script",
        Some(machine_shape.trim()),
        enable_internet,
    );
    match mcp_call(token, TOOL_CREATE_SESSION, request).await {
        Ok(started) => Ok((saved, session_id_of(&started))),
        Err(error) => {
            tracing::warn!(?error, %slug, "the notebook was saved but its session could not be started");
            Ok((saved, None))
        }
    }
}

fn session_id_of(started: &Value) -> Option<i64> {
    let payload = session_payload(started);
    payload
        .get("metadata")
        .and_then(|m| m.get("kernelSessionId"))
        .and_then(Value::as_i64)
        .or_else(|| payload.get("kernelSessionId").and_then(Value::as_i64))
}

async fn mcp_call(token: &str, tool: &str, request: Value) -> Result<Value, KaggleError> {
    let payload = serde_json::to_vec(&mcp_tool_call(tool, request))
        .map_err(|e| KaggleError::Internal(format!("could not encode the MCP request: {e}")))?;
    let http_request = Request::builder()
        .method(hyper::Method::POST)
        .uri(MCP_ENDPOINT)
        .header(header::USER_AGENT, BROWSER_USER_AGENT)
        .header(header::ACCEPT, MCP_ACCEPT)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Full::new(Bytes::from(payload)))
        .map_err(|e| KaggleError::Internal(format!("could not build the MCP request: {e}")))?;

    let response = match tokio::time::timeout(MCP_TIMEOUT, sync_client().request(http_request)).await
    {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            return Err(KaggleError::KaggleApi(format!(
                "could not reach {MCP_ENDPOINT}: {e}"
            )));
        }
        Err(_) => {
            return Err(KaggleError::KaggleApi(format!(
                "{MCP_ENDPOINT} did not answer within {}s",
                MCP_TIMEOUT.as_secs()
            )));
        }
    };

    let status = response.status();
    let collected = tokio::time::timeout(
        MCP_TIMEOUT,
        Limited::new(response.into_body(), MAX_MCP_RESPONSE_BYTES).collect(),
    )
    .await
    .map_err(|_| {
        KaggleError::KaggleApi(format!(
            "{MCP_ENDPOINT} did not finish answering within {}s",
            MCP_TIMEOUT.as_secs()
        ))
    })?
    .map_err(|e| KaggleError::KaggleApi(format!("the MCP response body could not be read: {e}")))?
    .to_bytes();

    if !status.is_success() {
        return Err(KaggleError::KaggleApi(format!(
            "{MCP_ENDPOINT} answered {status}: {}",
            body_snippet(&collected)
        )));
    }

    let text = String::from_utf8_lossy(&collected);
    let reply = parse_mcp_response(&text)
        .map_err(|e| KaggleError::KaggleApi(format!("{MCP_ENDPOINT} answered unparseably: {e}")))?;
    match reply {
        McpReply::Error { code, message } => Err(KaggleError::KaggleApi(format!(
            "MCP error {code}: {message}"
        ))),
        McpReply::Result { result, .. } => match classify_tool_result(&result) {
            ToolOutcome::Unauthenticated => {
                tracing::warn!(
                    tool,
                    "Kaggle rejected the credential ({UNAUTHENTICATED_TEXT})"
                );
                Err(KaggleError::Unauthenticated)
            }
            ToolOutcome::Failed(message) => Err(KaggleError::KaggleApi(message)),
            ToolOutcome::Ok(_) => Ok(result),
        },
    }
}

fn body_snippet(body: &[u8]) -> String {
    const LIMIT: usize = 512;
    let text = String::from_utf8_lossy(body);
    let text = text.trim();
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let head: String = text.chars().take(LIMIT).collect();
    format!("{head}...")
}

fn kernel_slug_from_model(model: &str) -> String {
    let base = model.rsplit('/').next().unwrap_or(model);
    let mut slug: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    while slug.contains("--") {
        slug = slug.replace("--", "-");
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "run" } else { slug };
    let prefixed = format!("ft-{slug}");
    let truncated: String = prefixed.chars().take(63).collect();
    let trimmed = truncated.trim_end_matches('-');
    if trimmed.is_empty() {
        "ft-run".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn resolve_slug(
    explicit: Option<&str>,
    username: &str,
    default_kernel: impl FnOnce() -> String,
) -> Result<String, KaggleError> {
    let slug = match explicit {
        Some(slug) if slug.contains('/') && !slug.split('/').any(str::is_empty) => slug.to_owned(),
        Some(slug) => {
            return Err(KaggleError::Api(ApiError::bad(
                "slug_without_owner",
                format!("{slug} is not a full Kaggle notebook slug; it needs username/kernel-slug"),
            )));
        }
        None => format!("{username}/{}", default_kernel()),
    };
    validated_kernel_ref(&slug)
}

fn fine_tune_request(
    job: &KaggleJobSpec,
    slug: &str,
    deadline_secs: u64,
) -> Result<Value, KaggleError> {
    let fine_tune = FineTuneJob {
        model: job.model.clone(),
        dataset_sources: job.dataset_sources.clone(),
        script: job.script.clone(),
        language: job.language.clone(),
        enable_internet: job.enable_internet,
        accelerator: (!job.accelerator.is_empty()).then(|| job.accelerator.clone()),
    };
    save_notebook_request_with_timeout(&fine_tune, slug, deadline_secs)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))
}

fn split_slug(slug: &str) -> (String, String) {
    match slug.split_once('/') {
        Some((owner, kernel)) => (owner.to_owned(), kernel.to_owned()),
        None => (String::new(), slug.to_owned()),
    }
}

fn save_notebook_refusal(result: &Value) -> Option<String> {
    let payload = session_payload(result);
    let message = payload.get("error").and_then(Value::as_str)?.trim();
    (!message.is_empty()).then(|| message.to_owned())
}

fn session_payload(result: &Value) -> Value {
    if let Some(text) = first_text_content(result) {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if parsed.is_object() {
                return parsed;
            }
        }
    }
    result.clone()
}

fn session_id_from(payload: &Value) -> Option<i64> {
    payload
        .get("kernelSessionId")
        .or_else(|| payload.get("sessionId"))
        .and_then(Value::as_i64)
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/gpu/lanes/kaggle/status", get(get_status))
        .route("/api/gpu/lanes/kaggle/run", post(run_kaggle))
        .route("/api/gpu/lanes/kaggle/run/{run_id}", get(get_run_status))
        .route(
            "/api/gpu/lanes/kaggle/run/{run_id}/cancel",
            post(cancel_run),
        )
        .route("/api/gpu/lanes/kaggle/runs", get(list_runs))
        .route("/api/gpu/lanes/kaggle/quota", get(get_quota))
        .route("/api/gpu/lanes/kaggle/serve", post(serve_kaggle))
        .route(
            "/api/gpu/lanes/kaggle/serve/{run_id}",
            get(get_serve_status),
        )
        .route(
            "/api/gpu/lanes/kaggle/serve/{run_id}/cancel",
            post(cancel_serve),
        )
        .route("/api/gpu/lanes/kaggle/serve/wake", post(wake_serve))
        .route("/api/gpu/lanes/kaggle/serves", get(list_serves))
        .route("/api/gpu/lanes/kaggle/kernels/delete", post(delete_kernel))
}

async fn get_status(State(app_state): State<AppState>) -> Json<Value> {
    let config = app_state.current_config().await;
    let accounts = configured_kaggle_accounts(&config);
    let credential_configured = {
        let vault = app_state.vault.lock().await;
        config.rental_accounts.iter().any(|a| {
            a.platform == RentalPlatform::Kaggle
                && vault.contains(
                    a.secret_ref
                        .as_deref()
                        .unwrap_or(&rental_credential_id(&a.id)),
                )
        })
    };
    Json(json!({
        "lane": "kaggle",
        "kind": "fine-tune",
        "ready": credential_configured && !accounts.is_empty(),
        "credential_configured": credential_configured,
        "accounts": accounts,
        "transport": MCP_ENDPOINT,
        "job_contract": {
            "username": "required: the Kaggle username that owns the notebook",
            "script": "required: the training script",
            "dataset_sources": "required: at least one owner/dataset slug",
            "model": "required: the model being fine-tuned",
        },
        "tools": [
            TOOL_SAVE_NOTEBOOK,
            TOOL_SESSION_STATUS,
            TOOL_CANCEL_SESSION,
            TOOL_ACCELERATOR_QUOTA,
            TOOL_LIST_OUTPUT,
            TOOL_DOWNLOAD_OUTPUT,
            TOOL_USER_PROFILE,
        ],
        "sources": {
            "session_cap": mr_core::lane::kaggle::NOTEBOOK_DOCS,
            "gpu_quota": mr_core::lane::kaggle::GPU_QUOTA_DOCS,
            "terms": mr_core::lane::kaggle::TERMS,
        },
        "notes": mr_core::lane::kaggle::FACTS.headline,
    }))
}

async fn run_kaggle(
    State(app_state): State<AppState>,
    TypedJson(job_spec): TypedJson<KaggleJobSpec>,
) -> Result<Json<Value>, KaggleError> {
    let deadline_secs = validated_deadline(job_spec.deadline_secs)?;
    let token = kaggle_credential(&app_state, &job_spec.account).await?;
    let slug = resolve_slug(job_spec.slug.as_deref(), &job_spec.username, || {
        kernel_slug_from_model(&job_spec.model)
    })?;
    let request = fine_tune_request(&job_spec, &slug, deadline_secs)?;

    let (result, session_id) = save_and_start_session(
        &token,
        request,
        &slug,
        job_spec.enable_internet,
        &job_spec.accelerator,
    )
    .await?;
    if let Some(refusal) = save_notebook_refusal(&result) {
        return Err(KaggleError::Api(ApiError::bad(
            "kaggle_refused_submission",
            format!("Kaggle did not start the kernel: {refusal}"),
        )));
    }
    let saved_payload = session_payload(&result);
    let slug = saved_payload
        .get("slug")
        .and_then(Value::as_str)
        .filter(|s| s.contains('/'))
        .map(str::to_owned)
        .unwrap_or(slug);

    let run_id = Uuid::new_v4().to_string();
    app_state
        .kaggle
        .registry
        .insert(RunState {
            run_id: run_id.clone(),
            account: job_spec.account,
            model: job_spec.model,
            dataset_sources: job_spec.dataset_sources,
            accelerator: job_spec.accelerator,
            deadline_secs,
            submitted_at: epoch_seconds(),
            submitted_instant: Instant::now(),
            slug: slug.clone(),
            kernel_session_id: session_id,
            state: RunStateEnum::Submitted,
        })
        .await;

    Ok(Json(json!({
        "run_id": run_id,
        "state": "submitted",
        "slug": slug,
    })))
}

async fn get_run_status(
    State(app_state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, KaggleError> {
    let run = app_state
        .kaggle
        .registry
        .get(&run_id)
        .await
        .ok_or_else(|| KaggleError::NotFound(format!("run {run_id} not found")))?;

    if Instant::now().duration_since(run.submitted_instant) > Duration::from_secs(run.deadline_secs)
    {
        let expired = RunState {
            state: RunStateEnum::Expired,
            ..run.clone()
        };
        app_state.kaggle.registry.update(&run.run_id, expired).await;
        return Err(KaggleError::DeadlineExceeded);
    }

    let token = kaggle_credential(&app_state, &run.account).await?;
    let (owner, kernel) = split_slug(&run.slug);
    let result = mcp_call(
        &token,
        TOOL_SESSION_STATUS,
        session_status_request(&owner, &kernel, None),
    )
    .await?;

    let payload = session_payload(&result);
    let kernel_session_id = session_id_from(&payload).or(run.kernel_session_id);
    let failure = payload
        .get("failureMessage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let new_state = match map_session_status(&payload) {
        NotebookState::Complete => RunStateEnum::Complete,
        NotebookState::Running => RunStateEnum::Running,
        NotebookState::Failed | NotebookState::Cancelled => RunStateEnum::Failed,
    };

    let updated = RunState {
        state: new_state.clone(),
        kernel_session_id,
        ..run.clone()
    };
    app_state.kaggle.registry.update(&run.run_id, updated).await;

    Ok(Json(json!({
        "run_id": run.run_id,
        "state": new_state.as_str(),
        "account": run.account,
        "accelerator": run.accelerator,
        "datasets": run.dataset_sources.len(),
        "deadline_secs": run.deadline_secs,
        "submitted_at": run.submitted_at,
        "slug": run.slug,
        "kernel_session_id": kernel_session_id,
        "results": payload,
        "detail": (!failure.is_empty()).then_some(failure),
    })))
}

async fn cancel_run(
    State(app_state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, KaggleError> {
    let run = app_state
        .kaggle
        .registry
        .get(&run_id)
        .await
        .ok_or_else(|| KaggleError::NotFound(format!("run {run_id} not found")))?;
    let Some(session_id) = run.kernel_session_id else {
        return Err(KaggleError::CancelWithoutSession);
    };
    let token = kaggle_credential(&app_state, &run.account).await?;
    mcp_call(
        &token,
        TOOL_CANCEL_SESSION,
        cancel_session_request(session_id),
    )
    .await?;

    let updated = RunState {
        state: RunStateEnum::Failed,
        ..run.clone()
    };
    app_state.kaggle.registry.update(&run.run_id, updated).await;

    Ok(Json(json!({
        "run_id": run.run_id,
        "state": "failed",
        "cancelled": true,
        "kernel_session_id": session_id,
    })))
}

async fn list_runs(State(app_state): State<AppState>) -> Json<Value> {
    let runs = app_state.kaggle.registry.runs.lock().await;
    let items: Vec<RunListItem> = runs
        .iter()
        .map(|r| RunListItem {
            run_id: r.run_id.clone(),
            state: r.state.as_str().to_owned(),
            model: r.model.clone(),
            slug: r.slug.clone(),
            submitted_at: r.submitted_at.to_string(),
        })
        .collect();
    let count = items.len();
    Json(json!({ "runs": items, "count": count }))
}

async fn get_quota(
    State(app_state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, KaggleError> {
    let config = app_state.current_config().await;
    let configured = configured_kaggle_accounts(&config);
    let account_name = match params.get("account") {
        Some(name) => name.clone(),
        None if configured.len() == 1 => configured[0].clone(),
        None => {
            return Err(KaggleError::Api(ApiError::bad(
                "account_required",
                format!("pass ?account=id; configured Kaggle accounts: {configured:?}"),
            )));
        }
    };
    let token = kaggle_credential(&app_state, &account_name).await?;
    let result = mcp_call(&token, TOOL_ACCELERATOR_QUOTA, accelerator_quota_request()).await?;
    Ok(Json(json!({
        "lane": "kaggle",
        "kind": "fine-tune",
        "account": account_name,
        "quota": session_payload(&result),
        "sources": {
            "gpu_quota": mr_core::lane::kaggle::GPU_QUOTA_DOCS,
            "tpu": mr_core::lane::kaggle::TPU_DOCS,
        },
    })))
}

fn kaggle_delete_command(cli: &FsPath, kernel_ref: &str) -> std::process::Command {
    let mut command = std::process::Command::new(cli);
    command
        .args(KAGGLE_CLI_DELETE_ARGS)
        .arg(kernel_ref)
        .arg("-y")
        .stdin(std::process::Stdio::null());
    command
}

async fn delete_kernel(
    State(app_state): State<AppState>,
    TypedJson(body): TypedJson<DeleteKernelSpec>,
) -> Result<Json<Value>, KaggleError> {
    delete_kernel_with(&app_state, body, resolve_kaggle_cli()).await
}

async fn delete_kernel_with(
    app_state: &AppState,
    body: DeleteKernelSpec,
    cli: Option<PathBuf>,
) -> Result<Json<Value>, KaggleError> {
    let kernel_ref = validated_kernel_ref(&body.r#ref)?;
    let token = kaggle_credential(app_state, &body.account).await?;

    let config_dir = app_state
        .config_path
        .parent()
        .map(FsPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let cli = cli.ok_or_else(|| {
        KaggleError::Api(ApiError::bad(
            "kaggle_cli_unavailable",
            "the `kaggle` CLI is not installed on the control plane host, and it is the only \
             client that can delete a kernel — without it a queued accelerator session holds its \
             slot until Kaggle reaps it. Looked on PATH and at $HOME/.local/bin/kaggle; install \
             it (the project's kaggle-venv, or `pip install kaggle`) and retry",
        ))
    })?;

    let scratch_home = config_dir.join("kaggle-cli-home");
    std::fs::create_dir_all(&scratch_home).map_err(|e| {
        KaggleError::Internal(format!(
            "could not create the kaggle CLI scratch HOME at {}: {e}",
            scratch_home.display()
        ))
    })?;
    let env = kaggle_cli_env(&token, &scratch_home, &config_dir);

    let started = Instant::now();
    let cli_for_task = cli.clone();
    let ref_for_task = kernel_ref.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        kaggle_delete_command(&cli_for_task, &ref_for_task)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
    })
    .await
    .map_err(|e| KaggleError::Internal(format!("the `kaggle kernels delete` task failed: {e}")))?;

    let duration_ms = started.elapsed().as_millis();
    let mut row = match outcome {
        Ok(output) => json!({
            "ref": kernel_ref,
            "ok": output.status.success(),
            "exit": output.status.code(),
            "duration_ms": duration_ms,
            "output_tail": cli_output_tail(&output.stdout),
            "error_tail": cli_output_tail(&output.stderr),
        }),
        Err(e) => json!({
            "ref": kernel_ref,
            "ok": false,
            "exit": Value::Null,
            "duration_ms": duration_ms,
            "output_tail": "",
            "error_tail": format!("could not run `kaggle kernels delete`: {e}"),
        }),
    };
    crate::gpu_api::scrub_secret(&mut row, Some(&token));
    let ok = row.get("ok") == Some(&Value::Bool(true));

    Ok(Json(json!({
        "action": "delete-kernel",
        "account": body.account,
        "kernels": [row],
        "ok": usize::from(ok),
        "failed": usize::from(!ok),
    })))
}

#[derive(Debug, Deserialize)]
pub struct ServeSpec {
    pub account: String,
    pub username: String,
    pub job: mr_core::lane::serve::ServeJob,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub deadline_secs: Option<u64>,
}

#[derive(Debug, Clone)]
struct ServeRunState {
    run_id: String,
    account: String,
    slug: String,
    model: String,
    submitted_at: u64,
    submitted_instant: Instant,
    deadline_secs: u64,
    routing_deadline: Instant,
    kernel_session_id: Option<i64>,
    endpoint: Option<mr_core::lane::serve::ServeEndpoint>,
    job: Option<mr_core::lane::serve::ServeJob>,
    state: RunStateEnum,
    detail: Option<String>,
}

fn epoch_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl ServeRunState {
    fn recover(record: mr_core::rental_journal::RentalSession, now: u64) -> Option<Self> {
        if record.platform != "kaggle" {
            return None;
        }
        let slug = record.external_id?;
        let instant = Instant::now();
        let age = now.saturating_sub(record.created_at);
        let deadline_secs = record.deadline_secs.unwrap_or(MAX_DEADLINE_SECS);
        let endpoint = record
            .base_url
            .map(|base_url| mr_core::lane::serve::ServeEndpoint {
                endpoint: base_url.trim_end_matches("/v1").to_owned(),
                health: String::new(),
                model: record.model.clone(),
                spec: String::new(),
                ctx: 0,
                base_url,
            });
        let state = if endpoint.is_some() {
            RunStateEnum::Running
        } else {
            RunStateEnum::Submitted
        };
        Some(Self {
            run_id: record.session_id,
            account: record.account,
            slug,
            model: record.model,
            submitted_at: record.created_at,
            submitted_instant: instant
                .checked_sub(Duration::from_secs(age))
                .unwrap_or(instant),
            deadline_secs,
            routing_deadline: instant
                + Duration::from_secs(deadline_secs.min(MAX_DEADLINE_SECS).saturating_sub(age)),
            kernel_session_id: record.kernel_session_id,
            endpoint,
            job: record.serve_job,
            state,
            detail: Some("recovered from the rental journal after a restart".to_owned()),
        })
    }

    fn journal_record(&self) -> mr_core::rental_journal::RentalSession {
        use mr_core::rental_journal::{RentalSession, STATE_QUEUED, STATE_RUNNING};
        RentalSession {
            session_id: self.run_id.clone(),
            platform: "kaggle".to_owned(),
            account: self.account.clone(),
            label: self.slug.clone(),
            model: self.model.clone(),
            base_url: self
                .endpoint
                .as_ref()
                .map(|endpoint| endpoint.base_url.clone()),
            serve_job: self.job.clone(),
            external_id: Some(self.slug.clone()),
            kernel_session_id: self.kernel_session_id,
            deadline_secs: Some(self.deadline_secs),
            created_at: self.submitted_at,
            state: if self.state == RunStateEnum::Running {
                STATE_RUNNING
            } else {
                STATE_QUEUED
            }
            .to_owned(),
            updated_at: epoch_seconds(),
        }
    }

    fn active(&self) -> bool {
        matches!(self.state, RunStateEnum::Submitted | RunStateEnum::Running)
    }

    fn routing_expired(&self) -> bool {
        Instant::now() >= self.routing_deadline
    }
}

#[derive(Debug, Default, Clone)]
struct ServeRegistry {
    runs: Arc<Mutex<Vec<ServeRunState>>>,
}

impl ServeRegistry {
    async fn insert(&self, run: ServeRunState) {
        self.runs.lock().await.push(run);
    }

    async fn get(&self, run_id: &str) -> Option<ServeRunState> {
        self.runs
            .lock()
            .await
            .iter()
            .find(|r| r.run_id == run_id)
            .cloned()
    }

    async fn update(&self, run_id: &str, updated: ServeRunState) {
        let mut runs = self.runs.lock().await;
        if let Some(pos) = runs.iter().position(|r| r.run_id == run_id) {
            runs[pos] = updated;
        }
    }

    async fn all(&self) -> Vec<ServeRunState> {
        self.runs.lock().await.clone()
    }

    async fn live_for(&self, account: &str, model: &str) -> Option<ServeRunState> {
        self.runs
            .lock()
            .await
            .iter()
            .find(|r| {
                r.account == account && r.model == model && r.active() && !r.routing_expired()
            })
            .cloned()
    }
}

struct LogRead {
    text: String,
    finished: bool,
    not_ready: bool,
}

fn serve_step(
    read: &LogRead,
    previous: Option<mr_core::lane::serve::ServeEndpoint>,
) -> (Option<mr_core::lane::serve::ServeEndpoint>, RunStateEnum) {
    let endpoint = mr_core::lane::serve::harvest_endpoint(&read.text).or(previous);
    let state = if endpoint.is_some() {
        RunStateEnum::Running
    } else if read.finished {
        RunStateEnum::Failed
    } else {
        RunStateEnum::Submitted
    };
    (endpoint, state)
}

async fn read_kernel_log(token: &str, owner: &str, kernel: &str) -> Result<LogRead, KaggleError> {
    let url =
        format!("{KAGGLE_LOG_STREAM_BASE}/{owner}/{kernel}?waitForLogsUrlSeconds={LOG_WAIT_SECS}");
    let request = Request::builder()
        .method(hyper::Method::GET)
        .uri(&url)
        .header(header::USER_AGENT, BROWSER_USER_AGENT)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::ACCEPT, "text/event-stream, */*")
        .body(Full::new(Bytes::new()))
        .map_err(|e| KaggleError::Internal(format!("could not build the log request: {e}")))?;

    let response = match tokio::time::timeout(LOG_STREAM_TIMEOUT, sync_client().request(request)).await
    {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            return Err(KaggleError::KaggleApi(format!(
                "could not read the kernel log stream: {e}"
            )))
        }
        Err(_) => {
            return Err(KaggleError::KaggleApi(format!(
                "the kernel log stream did not answer within {}s",
                LOG_STREAM_TIMEOUT.as_secs()
            )))
        }
    };

    let status = response.status();
    let is_event_stream = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    let collected = collect_log_body(response.into_body(), is_event_stream).await?;

    if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
        return Ok(LogRead {
            text: format!(
                "Kaggle answered {status} for {owner}/{kernel}: deleted, or not visible to this account, or not started yet"
            ),
            finished: false,
            not_ready: true,
        });
    }
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        return Ok(LogRead {
            text: String::new(),
            finished: false,
            not_ready: true,
        });
    }
    if !status.is_success() {
        return Err(KaggleError::KaggleApi(format!(
            "Kaggle answered {status} for the log of {owner}/{kernel}: {}",
            body_snippet(&collected)
        )));
    }

    let body = String::from_utf8_lossy(&collected).into_owned();
    if is_event_stream {
        Ok(LogRead {
            text: sse_data_lines(&body),
            finished: false,
            not_ready: false,
        })
    } else {
        Ok(LogRead {
            text: persisted_log_text(&body),
            finished: true,
            not_ready: false,
        })
    }
}

async fn collect_log_body(
    body: hyper::body::Incoming,
    is_event_stream: bool,
) -> Result<Bytes, KaggleError> {
    let mut body = Limited::new(body, MAX_LOG_BYTES);
    let mut collected: Vec<u8> = Vec::new();
    loop {
        let window = if is_event_stream {
            LOG_STREAM_IDLE
        } else {
            LOG_STREAM_TIMEOUT
        };
        let Ok(next) = tokio::time::timeout(window, body.frame()).await else {
            if is_event_stream {
                break;
            }
            return Err(KaggleError::KaggleApi(
                "the kernel log body did not finish".into(),
            ));
        };
        let Some(frame) = next else { break };
        let frame = frame.map_err(|e| {
            KaggleError::KaggleApi(format!("the kernel log body could not be read: {e}"))
        })?;
        if let Some(data) = frame.data_ref() {
            collected.extend_from_slice(data);
        }
        const SENTINEL: &[u8] = b"END_OF_LOG";
        if is_event_stream && collected.windows(SENTINEL.len()).any(|w| w == SENTINEL) {
            break;
        }
        if collected.len() >= MAX_LOG_BYTES {
            break;
        }
    }
    Ok(Bytes::from(collected))
}

fn sse_data_lines(body: &str) -> String {
    let mut out = String::new();
    for line in body.lines() {
        let Some(rest) = line.strip_prefix("data:") else {
            continue;
        };
        let rest = rest.trim();
        if rest.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(rest) {
            Ok(value) => {
                if let Some(text) = value.get("data").and_then(Value::as_str) {
                    out.push_str(text);
                    if !text.ends_with('\n') {
                        out.push('\n');
                    }
                }
            }
            Err(_) => {
                out.push_str(rest);
                out.push('\n');
            }
        }
    }
    out
}

fn persisted_log_text(body: &str) -> String {
    let Ok(events) = serde_json::from_str::<Value>(body) else {
        return body.to_owned();
    };
    let Some(items) = events.as_array() else {
        return body.to_owned();
    };
    let mut out = String::new();
    for item in items {
        if let Some(text) = item.get("data").and_then(Value::as_str) {
            out.push_str(text);
        }
    }
    out
}

async fn serve_kaggle(
    State(app_state): State<AppState>,
    TypedJson(spec): TypedJson<ServeSpec>,
) -> Result<Json<Value>, KaggleError> {
    let deadline_secs = validated_deadline(spec.deadline_secs)?;
    let slug = resolve_slug(spec.slug.as_deref(), &spec.username, || {
        mr_core::lane::serve::serve_kernel_slug(&spec.job.model_file)
    })?;

    let script = mr_core::lane::serve::render_serve_script(&spec.job)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))?;
    let request = mr_core::lane::serve::serve_notebook_request(&spec.job, &slug, &script, deadline_secs)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))?;
    let token = kaggle_credential(&app_state, &spec.account).await?;
    let (result, session_id) =
        save_and_start_session(&token, request, &slug, true, "NVIDIA_TESLA_T4").await?;
    if let Some(refusal) = save_notebook_refusal(&result) {
        return Err(KaggleError::Api(ApiError::bad(
            "kaggle_refused_submission",
            format!("Kaggle did not start the kernel: {refusal}"),
        )));
    }

    let saved = session_payload(&result);
    let slug = saved
        .get("slug")
        .and_then(Value::as_str)
        .filter(|s| s.contains('/'))
        .map(str::to_owned)
        .unwrap_or(slug);

    let run_id = Uuid::new_v4().to_string();
    let submitted_instant = Instant::now();
    let run = ServeRunState {
        run_id: run_id.clone(),
        account: spec.account,
        slug: slug.clone(),
        model: spec.job.model_file.clone(),
        submitted_at: epoch_seconds(),
        submitted_instant,
        deadline_secs,
        routing_deadline: submitted_instant + Duration::from_secs(deadline_secs),
        kernel_session_id: session_id,
        endpoint: None,
        job: Some(spec.job.clone()),
        state: RunStateEnum::Submitted,
        detail: None,
    };
    app_state.kaggle.remember_serve(run.journal_record()).await;
    app_state.kaggle.serves.insert(run).await;

    Ok(Json(json!({
        "run_id": run_id,
        "state": "submitted",
        "slug": slug,
        "spec": spec.job.spec_type,
        "gpu_index": spec.job.gpu_index,
    })))
}

async fn repoint_serve_provider(
    state: &AppState,
    run: &ServeRunState,
    endpoint: &mr_core::lane::serve::ServeEndpoint,
) -> Result<bool, ApiError> {
    let platform = RentalPlatform::Kaggle.as_str().to_owned();
    let provider_id = crate::gpu_api::serve_provider_id(&platform, &run.model);
    let base_url = endpoint.base_url.trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        return Ok(false);
    }
    let model_id = run.model.clone();

    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if let Some(provider) = next
        .providers
        .iter_mut()
        .find(|p| p.id.as_ref() == provider_id)
    {
        let Some(serve) = provider
            .extra
            .get_mut("serve")
            .and_then(Value::as_object_mut)
        else {
            return Err(ApiError::conflict(format!(
                "provider {provider_id} is not a serve deployment"
            )));
        };
        if provider.base_url == base_url
            && serve.get("run_id").and_then(Value::as_str) == Some(run.run_id.as_str())
            && !serve.contains_key("routing_suspended")
        {
            return Ok(false);
        }
        provider.base_url = base_url.clone();
        if serve.remove("routing_suspended") == Some(Value::Bool(true)) {
            provider.enabled = true;
        }
        serve.insert("base_url".to_owned(), json!(base_url));
        serve.insert("run_id".to_owned(), json!(run.run_id));
        state.commit_locked(next).await?;
        return Ok(true);
    }

    let mut provider =
        mr_core::Provider::new(provider_id.clone(), mr_core::Dialect::OpenAi, &base_url);
    provider.label = Some(format!("{model_id} ({platform} tunnel)"));
    provider.auth = mr_core::AuthKind::Bearer;
    provider.idle_timeout_ms = 0;
    provider.total_timeout_ms = 0;
    provider.note = Some(
        "a Kaggle notebook serving llama.cpp through an ephemeral quick tunnel; the URL dies with the session"
            .to_owned(),
    );
    provider.models = vec![serde_json::from_value::<mr_core::ModelEntry>(json!({
        "id": model_id,
        "context_length": endpoint.ctx,
    }))
    .map_err(|e| ApiError::internal(format!("the model entry could not be built: {e}")))?];
    let mut account_row = mr_core::Account::new(format!("{model_id} tunnel"));
    account_row.secret_ref = None;
    account_row.max_concurrent = 1;
    provider.accounts = vec![account_row];
    let mut serve_record = json!({
        "platform": platform,
        "account": run.account,
        "username": run.slug.split('/').next().unwrap_or_default(),
        "model": model_id,
        "base_url": base_url,
        "ephemeral": true,
        "run_id": run.run_id,
        "ctx": endpoint.ctx,
    });
    if let Some(job) = run.job.as_ref() {
        if let Some(map) = serve_record.as_object_mut() {
            map.insert("model_repo".to_owned(), json!(job.model_repo));
            map.insert("model_file".to_owned(), json!(job.model_file));
            map.insert("draft_repo".to_owned(), json!(job.draft_repo));
            map.insert("draft_file".to_owned(), json!(job.draft_file));
            map.insert("spec_type".to_owned(), json!(job.spec_type));
            map.insert("spec_draft_n_max".to_owned(), json!(job.spec_draft_n_max));
            map.insert("ctx".to_owned(), json!(job.ctx));
            map.insert("idle_secs".to_owned(), json!(job.idle_secs));
            map.insert("parallel".to_owned(), json!(job.parallel));
            map.insert("kv_type".to_owned(), json!(job.kv_type));
            map.insert("extra_args".to_owned(), json!(job.extra_args));
            map.insert("gpu_index".to_owned(), json!(job.gpu_index));
            map.insert("llama_repo".to_owned(), json!(job.llama_repo));
            map.insert("llama_ref".to_owned(), json!(job.llama_ref));
        }
    }
    provider.extra.insert("serve".to_owned(), serve_record);

    let alias_from = provider_id.clone();
    let alias_to = format!("{provider_id}/{model_id}");
    next.providers.push(provider);
    let alias = mr_core::Alias {
        from: alias_from,
        to: alias_to,
        generated: true,
    };
    if let Some(position) = next.aliases.iter().position(|a| a.from == alias.from) {
        next.aliases[position] = alias;
    } else {
        next.aliases.push(alias);
    }

    state.commit_locked(next).await?;
    Ok(true)
}

fn withdraw_serve_tunnel(config: &mut mr_core::config::Config, run: &ServeRunState) -> bool {
    let mut changed = false;
    for provider in &mut config.providers {
        let Some(serve) = provider
            .extra
            .get_mut("serve")
            .and_then(Value::as_object_mut)
        else {
            continue;
        };
        if serve.get("platform").and_then(Value::as_str) != Some("kaggle") {
            continue;
        }
        let owns_tunnel = match serve.get("run_id").and_then(Value::as_str) {
            Some(id) => id == run.run_id,
            None => run.endpoint.as_ref().is_some_and(|endpoint| {
                endpoint.base_url.trim_end_matches('/') == provider.base_url.trim_end_matches('/')
                    && serve.get("account").and_then(Value::as_str) == Some(run.account.as_str())
                    && serve.get("model").and_then(Value::as_str) == Some(run.model.as_str())
            }),
        };
        if owns_tunnel && provider.enabled {
            provider.enabled = false;
            serve.insert("routing_suspended".to_owned(), Value::Bool(true));
            changed = true;
        }
    }
    changed
}

async fn withdraw_serve_route(state: &AppState, run: &ServeRunState) -> Result<(), ApiError> {
    let _mutation = state.mutation_lock.lock().await;
    let mut next = state.current_config().await;
    if withdraw_serve_tunnel(&mut next, run) {
        state.commit_locked(next).await?;
    }
    Ok(())
}

async fn get_serve_status(
    State(app_state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, KaggleError> {
    let run = app_state
        .kaggle
        .serves
        .get(&run_id)
        .await
        .ok_or_else(|| KaggleError::NotFound(format!("serve run {run_id} not found")))?;

    let polled = advance_serve(&app_state, &run).await?;

    Ok(Json(json!({
        "run_id": run.run_id,
        "state": polled.state.as_str(),
        "account": run.account,
        "slug": run.slug,
        "model": run.model,
        "submitted_at": run.submitted_at,
        "deadline_secs": run.deadline_secs,
        "endpoint": polled.endpoint,
        "log_ready": polled.log_ready,
        "finished": polled.finished,
        "detail": polled.detail,
    })))
}

async fn report_rental_death(state: &AppState, run: &ServeRunState, detail: Option<&str>) {
    let body = json!({
        "platform": RentalPlatform::Kaggle.as_str(),
        "detail": detail.map(|d| format!("serve run {} ({}) on {}: {}", run.run_id, run.slug, run.account, d)),
    });
    let control_token = match mr_core::control_auth::load_token() {
        Ok(token) => token,
        Err(error) => {
            tracing::warn!(%error, "could not load the relay control token for rental death");
            return;
        }
    };
    let url = relay_control_url(state, "/control/rental-death");
    let request = match Request::builder()
        .method(hyper::Method::POST)
        .uri(&url)
        .header(header::CONTENT_TYPE, "application/json")
        .header(mr_core::control_auth::HEADER, control_token.as_str())
        .body(Full::new(Bytes::from(body.to_string())))
    {
        Ok(request) => request,
        Err(error) => {
            tracing::warn!(%error, "could not build the rental-death request");
            return;
        }
    };
    if let Err(error) = sync_client().request(request).await {
        tracing::warn!(%error, "could not report a rental death to the relay");
    }
}

struct ServePoll {
    endpoint: Option<mr_core::lane::serve::ServeEndpoint>,
    state: RunStateEnum,
    detail: Option<String>,
    log_ready: bool,
    finished: bool,
}

async fn advance_serve(
    app_state: &AppState,
    run: &ServeRunState,
) -> Result<ServePoll, KaggleError> {
    if let Some(poll) = check_serve_state(app_state, run).await? {
        return Ok(poll);
    }
    let token = kaggle_credential(app_state, &run.account).await?;
    let (owner, kernel) = split_slug(&run.slug);
    let read = read_kernel_log(&token, &owner, &kernel).await?;

    let transition = app_state.kaggle.serve_transitions.lock().await;
    if let Some(poll) = current_serve_poll(app_state, run).await? {
        return Ok(poll);
    }
    let (endpoint, state) = serve_step(&read, run.endpoint.clone());
    let detail = if read.finished && endpoint.is_none() {
        Some(last_log_lines(&read.text, 20))
    } else {
        run.detail.clone()
    };
    let updated = ServeRunState {
        endpoint: endpoint.clone(),
        state: state.clone(),
        detail: detail.clone(),
        ..run.clone()
    };

    match state {
        RunStateEnum::Running => {
            app_state
                .kaggle
                .remember_serve(updated.journal_record())
                .await;
            if let Some(live) = endpoint.as_ref() {
                if let Err(error) = repoint_serve_provider(app_state, run, live).await {
                    tracing::warn!(run_id = %run.run_id, %error, "could not publish the serve tunnel");
                }
            }
        }
        RunStateEnum::Failed => {
            withdraw_serve_route(app_state, run).await?;
            app_state
                .kaggle
                .forget_serve(&run.run_id, mr_core::rental_journal::STATE_FAILED)
                .await;
        }
        _ => {}
    }
    app_state.kaggle.serves.update(&run.run_id, updated).await;
    drop(transition);
    if state == RunStateEnum::Failed {
        report_rental_death(app_state, run, detail.as_deref()).await;
    }

    Ok(ServePoll {
        endpoint,
        state,
        detail,
        log_ready: !read.not_ready,
        finished: read.finished,
    })
}

async fn check_serve_state(
    app_state: &AppState,
    run: &ServeRunState,
) -> Result<Option<ServePoll>, KaggleError> {
    let _transition = app_state.kaggle.serve_transitions.lock().await;
    current_serve_poll(app_state, run).await
}

async fn current_serve_poll(
    app_state: &AppState,
    run: &ServeRunState,
) -> Result<Option<ServePoll>, KaggleError> {
    let current = app_state
        .kaggle
        .serves
        .get(&run.run_id)
        .await
        .ok_or_else(|| KaggleError::NotFound(format!("serve run {} not found", run.run_id)))?;
    if current.active() && current.routing_expired() {
        withdraw_serve_route(app_state, &current).await?;
        return Err(KaggleError::DeadlineExceeded);
    }
    if !current.active() || current.state != run.state {
        return Ok(Some(ServePoll {
            finished: !current.active(),
            endpoint: current.endpoint,
            state: current.state,
            detail: current.detail,
            log_ready: true,
        }));
    }
    Ok(None)
}

pub fn spawn_serve_supervisor(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SERVE_SUPERVISOR_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let runs = state.kaggle.serves.all().await;
            for run in runs {
                if !run.active() {
                    continue;
                }
                if run.routing_expired() {
                    if let Err(error) = check_serve_state(&state, &run).await {
                        if !matches!(error, KaggleError::DeadlineExceeded) {
                            tracing::warn!(run_id = %run.run_id, ?error, "could not withdraw the expired serve tunnel");
                        }
                    }
                    continue;
                }
                if run.endpoint.is_some() {
                    continue;
                }
                match advance_serve(&state, &run).await {
                    Ok(poll) => {
                        if poll.endpoint.is_some() {
                            tracing::info!(
                                run_id = %run.run_id,
                                slug = %run.slug,
                                model = %run.model,
                                "serve run published a tunnel; provider re-bound without waiting for a status read"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::info!(run_id = %run.run_id, slug = %run.slug, ?error, "serve supervisor poll did not advance");
                    }
                }
            }
        }
    });
}

fn last_log_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

async fn wake_serve(
    State(app_state): State<AppState>,
    TypedJson(body): TypedJson<WakeServeSpec>,
) -> Result<Json<Value>, KaggleError> {
    let _wake = Arc::clone(&app_state.kaggle.wake_lock).lock_owned().await;
    let config = app_state.current_config().await;
    let provider = config
        .providers
        .iter()
        .find(|p| p.id.as_str() == body.provider_id.as_str())
        .ok_or_else(|| {
            KaggleError::NotFound(format!(
                "there is no provider with id `{}`",
                body.provider_id
            ))
        })?;
    let serve = provider.extra.get("serve").ok_or_else(|| {
        KaggleError::Api(ApiError::bad(
            "not_a_serve",
            format!(
                "provider `{}` carries no serve record, so there is no kernel to start",
                body.provider_id
            ),
        ))
    })?;
    let platform = serve.get("platform").and_then(Value::as_str).unwrap_or("");
    if platform != "kaggle" {
        return Err(KaggleError::Api(ApiError::bad(
            "not_a_kaggle_serve",
            format!(
                "provider `{}` serves on `{platform}`, not kaggle",
                body.provider_id
            ),
        )));
    }

    let account = serve
        .get("account")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            KaggleError::Api(ApiError::bad(
                "serve_record_incomplete",
                "the serve record names no account, so the kernel cannot be billed",
            ))
        })?;
    let username = serve
        .get("username")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            KaggleError::Api(ApiError::bad(
                "serve_record_incomplete",
                "the serve record names no username, so no notebook can be addressed",
            ))
        })?;
    let model_file = serve.get("model").and_then(Value::as_str).ok_or_else(|| {
        KaggleError::Api(ApiError::bad(
            "serve_record_incomplete",
            "the serve record names no model, so no kernel can be rendered",
        ))
    })?;
    if let Some(existing) = app_state
        .kaggle
        .serves
        .live_for(account, model_file)
        .await
        .filter(|run| run.submitted_instant.elapsed() < WAKE_DEDUPE_WINDOW)
    {
        return Ok(Json(json!({
            "run_id": existing.run_id,
            "state": existing.state.as_str(),
            "slug": existing.slug,
            "woken": false,
            "detail": "a serve run for this provider is already live",
        })));
    }

    let job_value = json!({
        "model_repo": serve.get("model_repo").cloned().unwrap_or(Value::Null),
        "model_file": model_file,
        "draft_repo": serve.get("draft_repo").cloned().unwrap_or(Value::Null),
        "draft_file": serve.get("draft_file").cloned().unwrap_or(Value::Null),
        "ctx": serve.get("ctx").cloned().unwrap_or(Value::Null),
        "idle_secs": serve.get("idle_secs").cloned().unwrap_or(Value::Null),
        "spec_type": serve.get("spec_type").cloned().unwrap_or(Value::Null),
        "spec_draft_n_max": serve.get("spec_draft_n_max").cloned().unwrap_or(Value::Null),
        "parallel": serve.get("parallel").cloned().unwrap_or(Value::Null),
        "kv_type": serve.get("kv_type").cloned().unwrap_or(Value::Null),
        "extra_args": serve.get("extra_args").cloned().unwrap_or_else(|| json!([])),
        "gpu_index": serve.get("gpu_index").cloned().unwrap_or(Value::Null),
        "llama_repo": serve.get("llama_repo").cloned().unwrap_or(Value::Null),
        "llama_ref": serve.get("llama_ref").cloned().unwrap_or(Value::Null),
    });
    let job: mr_core::lane::serve::ServeJob = serde_json::from_value(job_value).map_err(|e| {
        KaggleError::Api(ApiError::bad(
            "serve_record_incomplete",
            format!(
                "the serve record cannot be rendered into a job, so no kernel can be started: {e}"
            ),
        ))
    })?;
    job.validate().map_err(|e| {
        KaggleError::Api(ApiError::bad(
            "serve_record_incomplete",
            format!("the recorded job does not describe a runnable serve: {e}"),
        ))
    })?;

    let spec = ServeSpec {
        account: account.to_owned(),
        username: username.to_owned(),
        job,
        slug: None,
        deadline_secs: body.deadline_secs,
    };
    let started = serve_kaggle(State(app_state), TypedJson(spec)).await?;
    let mut reply = started.0;
    if let Some(map) = reply.as_object_mut() {
        map.insert("woken".to_owned(), Value::Bool(true));
    }
    Ok(Json(reply))
}

#[derive(Debug, Deserialize)]
pub struct WakeServeSpec {
    pub provider_id: String,
    #[serde(default)]
    pub deadline_secs: Option<u64>,
}

async fn cancel_serve(
    State(app_state): State<AppState>,
    Path(run_id): Path<String>,
) -> Result<Json<Value>, KaggleError> {
    let run = app_state
        .kaggle
        .serves
        .get(&run_id)
        .await
        .ok_or_else(|| KaggleError::NotFound(format!("serve run {run_id} not found")))?;
    let Some(session_id) = run.kernel_session_id else {
        return Err(KaggleError::CancelWithoutSession);
    };
    let token = kaggle_credential(&app_state, &run.account).await?;
    mcp_call(
        &token,
        TOOL_CANCEL_SESSION,
        cancel_session_request(session_id),
    )
    .await?;

    let _transition = app_state.kaggle.serve_transitions.lock().await;
    let current = app_state
        .kaggle
        .serves
        .get(&run.run_id)
        .await
        .unwrap_or(run);
    withdraw_serve_route(&app_state, &current).await?;
    let updated = ServeRunState {
        state: RunStateEnum::Failed,
        endpoint: None,
        detail: Some("cancelled by an operator".to_owned()),
        ..current.clone()
    };
    app_state
        .kaggle
        .serves
        .update(&current.run_id, updated)
        .await;
    app_state
        .kaggle
        .forget_serve(&current.run_id, mr_core::rental_journal::STATE_STOPPED)
        .await;

    Ok(Json(json!({
        "run_id": current.run_id,
        "state": "failed",
        "cancelled": true,
        "kernel_session_id": session_id,
    })))
}

async fn list_serves(State(app_state): State<AppState>) -> Json<Value> {
    let runs = app_state.kaggle.serves.all().await;
    let items: Vec<Value> = runs
        .iter()
        .map(|r| {
            json!({
                "run_id": r.run_id,
                "state": r.state.as_str(),
                "slug": r.slug,
                "model": r.model,
                "submitted_at": r.submitted_at,
                "routing_expired": r.active() && r.routing_expired(),
                "base_url": r.endpoint.as_ref().filter(|_| r.active() && !r.routing_expired()).map(|e| e.base_url.clone()),
            })
        })
        .collect();
    Json(json!({ "serves": items, "count": items.len() }))
}

#[cfg(test)]
mod serve_tests {
    use super::*;
    use mr_core::rental_journal::{RentalJournal, RentalSession};

    fn recorded_session() -> RentalSession {
        serde_json::from_value(json!({
            "session_id": "serve-1",
            "platform": "kaggle",
            "account": "fixture",
            "label": "owner/model",
            "model": "model.gguf",
            "base_url": "https://tunnel.invalid/v1",
            "external_id": "owner/model",
            "created_at": 100,
            "state": "running"
        }))
        .unwrap()
    }

    #[test]
    fn expired_route_withdrawal_preserves_live_session_and_newer_route() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rentals.jsonl");
        let mut journal = RentalJournal::open(&path).unwrap();
        let mut record = recorded_session();
        record.deadline_secs = Some(60);
        record.kernel_session_id = Some(42);
        journal.upsert(record).unwrap();

        let journal = RentalJournal::open(&path).unwrap();
        assert!(journal.serving().is_empty());
        let run = ServeRunState::recover(journal.live().pop().unwrap(), 161).unwrap();
        assert!(run.routing_expired());
        assert!(run.active());
        assert_eq!(run.kernel_session_id, Some(42));
        assert_eq!(run.journal_record().deadline_secs, Some(60));

        let mut config = mr_core::config::Config::default();
        for (provider_id, run_id) in [("expired", "serve-1"), ("replacement", "serve-2")] {
            let mut provider = mr_core::Provider::new(
                provider_id,
                mr_core::Dialect::OpenAi,
                "https://tunnel.invalid/v1",
            );
            provider.extra.insert(
                "serve".to_owned(),
                json!({
                    "platform": "kaggle", "run_id": run_id, "model_repo": "owner/model"
                }),
            );
            config.providers.push(provider);
        }
        assert!(withdraw_serve_tunnel(&mut config, &run));
        assert!(!withdraw_serve_tunnel(&mut config, &run));
        assert!(!config.providers[0].enabled);
        assert!(config.providers[1].enabled);
        assert_eq!(
            config.providers[0].extra["serve"]["model_repo"],
            "owner/model"
        );
        assert_eq!(config.providers[1].base_url, "https://tunnel.invalid/v1");
        assert_eq!(journal.live().len(), 1);
    }

    #[test]
    fn legacy_session_keeps_age_and_remains_recoverable_without_a_stop_handle() {
        let run = ServeRunState::recover(recorded_session(), 100 + MAX_DEADLINE_SECS).unwrap();
        assert!(run.routing_expired());
        assert!(run.active());
        assert_eq!(run.slug, "owner/model");
        assert_eq!(run.kernel_session_id, None);
    }
}
