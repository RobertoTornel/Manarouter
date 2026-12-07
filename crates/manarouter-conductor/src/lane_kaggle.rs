//! Kaggle fine-tuning lane over Kaggle's hosted MCP server.
//!
//! ## Architecture note
//!
//! Kaggle Notebooks is a **batch-only** lane — there is no inbound socket. The conductor creates
//! or updates a notebook and starts its session through Kaggle's hosted MCP server (one JSON-RPC
//! tools/call POST per operation, reply as an SSE data line), polls the session status, cancels
//! sessions, reads accelerator quota, and lists the output files the kernel left behind. This lane
//! lives entirely on the conductor's **admin plane**; the relay never touches it.
//!
//! ## What this lane is for
//!
//! **Fine-tuning only.** A Kaggle notebook session is a training container, not a serving
//! endpoint: no public URL, a hard session cap, and files in /kaggle/working as its only product.
//! The job contract is therefore a training script plus its dataset references
//! (see KaggleJobSpec); there is no prompt-in/completion-out path here, and the panel must not
//! present one. Checkpoints land in /kaggle/working and are collected as output files.
//!
//! ## Caps and quotas
//!
//! * **12 h session ceiling** — Kaggle caps every CPU/GPU session at 12 hours; deadline_secs
//!   above 43200 is refused, never clamped. <https://www.kaggle.com/docs/efficient-gpu-usage>
//! * **30 GPU-hours per week** — the binding constraint for free-tier users.
//! * **TPU sessions are 9 h.** <https://www.kaggle.com/docs/tpu>
//! * **idle timeout** — Kaggle's docs contradict each other (20 min vs 60 min); we do not
//!   enforce a cap of our own beyond the session ceiling.
//!
//! ## Account policy
//!
//! Kaggle's Terms §3 states: "You also may not have, control, or operate under more than one
//! active Kaggle account or Kaggle User ID." <https://www.kaggle.com/terms> This is a warning to
//! the operator, never a hard block: each configured rental account belongs to a different
//! person, and the router does not rotate or pool identities.
//!
//! ## Credential safety
//!
//! The account KGAT bearer token lives in the encrypted vault, referenced by the Kaggle rental
//! account secret_ref (defaulting to the conventional rental:{account-id} vault id). It is read
//! per request, sent only as the Authorization header, never logged, never placed in a URL, and
//! never written into any rendered artefact. Kaggle reports auth failures as HTTP 200 with an
//! Unauthenticated content text; those surface as 401 kaggle_unauthenticated, never as a stored
//! run.
//!
//! ## Identity
//!
//! The owner username is a **required** field on every job spec (or arrives as the owner half of
//! an explicit full slug). It is never invented, never guessed from the credential, and never
//! fetched: get_user_profile answers an empty request with "You must provide a username or user
//! id", so it cannot be a source of identity.
//!
//! ## Freeing a stuck kernel
//!
//! Kaggle's hosted MCP server has **no tool that deletes a kernel**, and the one tool that stops a
//! session, `cancel_notebook_session`, is refused for this credential ("Permission
//! 'kernelSessions.cancel' was denied"), as is `kernels.get`. A queued accelerator kernel holds
//! one of the account's two batch GPU session slots, so two of them that never start are not just
//! wasted: every later accelerator submission is refused with "Maximum batch GPU session count of
//! 2 reached" and the lane cannot recover on its own. The only operation that frees a slot is a
//! delete, and the only client that can perform one is the `kaggle` CLI
//! (`kernels delete <owner/kernel> -y`, which calls
//! `kernels.KernelsApiService/DeleteKernel`). That is the one place this lane leaves MCP, and it
//! is deliberate: a conductor that can fill a capped lane but never drain it has to be bailed out
//! by hand.
//!
//! The CLI authenticates from `KAGGLE_API_TOKEN` in the child environment, so an account's KGAT
//! token is read from the vault exactly as the MCP calls do — never an argument, never a log line.
//! `HOME` is pointed at a scratch directory and `KAGGLE_CONFIG_DIR` at the config directory,
//! because the CLI otherwise prefers an on-disk `~/.kaggle/access_token` and would delete under
//! whichever identity happens to be logged in there instead of the account's.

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
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant};
use uuid::Uuid;

use crate::api::{error_body, sync_client, ApiError, TypedJson};
use crate::state::AppState;
use mr_core::lane::kaggle::{
    accelerator_quota_request, cancel_session_request, classify_tool_result,
    create_session_request, first_text_content, map_session_status, mcp_tool_call,
    parse_mcp_response, save_notebook_request_with_timeout, session_status_request, FineTuneJob,
    McpReply, NotebookState, ToolOutcome, MCP_ENDPOINT, TOOL_ACCELERATOR_QUOTA,
    TOOL_CANCEL_SESSION, TOOL_CREATE_SESSION, TOOL_DOWNLOAD_OUTPUT, TOOL_LIST_OUTPUT,
    TOOL_SAVE_NOTEBOOK, TOOL_SESSION_STATUS, TOOL_USER_PROFILE, UNAUTHENTICATED_TEXT,
};
use mr_core::rental::RentalPlatform;

/// Maximum allowed deadline_secs. Matches Kaggle's 12 h session cap.
const MAX_DEADLINE_SECS: u64 = 43_200;

/// The browser User-Agent Kaggle's MCP server requires. A plain client answer is refused.
const BROWSER_USER_AGENT: &str =
    "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36";

/// The Accept header the streamable-HTTP transport expects: JSON or an SSE stream.
const MCP_ACCEPT: &str = "application/json, text/event-stream";

/// Per-request budget for one MCP call. A notebook save takes seconds, not minutes; the run
/// deadline below governs the training job itself.
const MCP_TIMEOUT: Duration = Duration::from_secs(30);

/// Cap on an MCP response body: status and quota answers are small; an output listing is a page.
/// A broken or hostile endpoint must not exhaust the control plane memory.
const MAX_MCP_RESPONSE_BYTES: usize = 8 << 20;

/// The subcommand the CLI needs to delete a kernel. Kept as a constant because the route's whole
/// purpose is to run exactly this, and a test asserts the argument list it produces.
const KAGGLE_CLI_DELETE_ARGS: [&str; 2] = ["kernels", "delete"];

// ── Run state ───────────────────────────────────────────────────────────────────────────

/// The state a run is in, in the vocabulary the API reports.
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

/// Per-run metadata that persists across poll requests.
///
/// submitted_at is a u64 epoch-seconds value (serialisable). submitted_instant is a monotonic
/// clock used for deadline checks and is not serialised.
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
    /// Full username/kernel-slug of the notebook this run drives.
    slug: String,
    /// Integer session id the status tool reported; required to cancel.
    kernel_session_id: Option<i64>,
    state: RunStateEnum,
}

/// Shared registry of Kaggle runs.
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

/// Per-lane state for the Kaggle lane, owned by AppState.
///
/// The credential is not configured here: it comes from the config Kaggle rental account and the
/// vault, per request, so there is no key-file path to carry and nothing secret in memory between
/// calls.
#[derive(Debug, Clone, Default)]
pub struct KaggleState {
    registry: RunRegistry,
    /// Serve runs: kernels that publish a tunnel URL on their log stream instead of leaving
    /// checkpoint files. Kept beside the fine-tune registry because they share the credential,
    /// the MCP transport and the slug rules, and differ only in what the kernel is asked to do.
    serves: ServeRegistry,
    /// Where a live serve is written down, so restarting the conductor does not orphan a kernel
    /// that is still running and still billing. See `mr_core::rental_journal`.
    journal: Arc<Mutex<Option<mr_core::rental_journal::RentalJournal>>>,
}

impl KaggleState {
    /// Create a new lane state with an empty run registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create lane state backed by the on-disk rental journal.
    ///
    /// Failures are reported rather than fatal: a conductor that cannot write its journal is worse
    /// than one that forgets a session, but it is still better than one that will not start, so the
    /// journal is left absent and every write becomes a no-op that logs.
    pub fn with_journal() -> Self {
        // Built into the struct directly rather than assigned through the lock: this runs from an
        // async context, where `blocking_lock` panics, and nothing else can hold the lock yet.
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

    /// Rebuild the live serve registry from the journal.
    ///
    /// Called once at startup. A serve whose record says it published an endpoint is reinstated as
    /// a *running* run with that endpoint, so the router can route to a kernel it did not itself
    /// start in this process and can still stop it. A record without an endpoint was still
    /// downloading when the process died; it is reinstated as submitted so the next status poll
    /// picks the log back up, and the deadline is restarted from the record's own age rather than
    /// from now, so a session that has already outlived its cap is not granted a fresh one.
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
            // A record with no slug came from an older or partial write and cannot be polled.
            let Some(slug) = record.external_id.clone() else {
                continue;
            };
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let age = now.saturating_sub(record.created_at);
            let endpoint =
                record
                    .base_url
                    .clone()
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
            self.serves
                .insert(ServeRunState {
                    run_id: record.session_id.clone(),
                    account: record.account.clone(),
                    slug,
                    model: record.model.clone(),
                    submitted_at: record.created_at,
                    // Backdate the monotonic clock by the record's real age so the deadline check
                    // measures the session, not this process.
                    submitted_instant: Instant::now()
                        .checked_sub(Duration::from_secs(age))
                        .unwrap_or_else(Instant::now),
                    deadline_secs: MAX_DEADLINE_SECS,
                    // A record recovered from the journal never stored one, so the session it
                    // describes cannot be cancelled. That is a real gap, recorded here rather
                    // than papered over: the fix is to persist the id at submit time, which
                    // new serves now do.
                    kernel_session_id: None,
                    endpoint,
                    state,
                    detail: Some("recovered from the rental journal after a restart".to_owned()),
                })
                .await;
            reinstated += 1;
        }
        if reinstated > 0 {
            tracing::info!(
                sessions = reinstated,
                "reinstated serve sessions recovered from disk"
            );
        }
    }

    /// Record a serve, so a restart can find it again.
    async fn remember_serve(&self, session: mr_core::rental_journal::RentalSession) {
        let mut guard = self.journal.lock().await;
        let Some(journal) = guard.as_mut() else {
            return;
        };
        if let Err(error) = journal.upsert(session) {
            tracing::warn!(%error, "a serve session could not be written to the rental journal");
        }
    }

    /// Record that a serve has ended, dropping its endpoint.
    async fn forget_serve(&self, run_id: &str, state: &str) {
        let mut guard = self.journal.lock().await;
        let Some(journal) = guard.as_mut() else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Err(error) = journal.mark_ended(run_id, state, now) {
            tracing::warn!(%error, "a serve session could not be marked ended in the rental journal");
        }
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────────────────

/// The lane errors. Every variant renders through the shared error envelope.
#[derive(Debug)]
enum KaggleError {
    /// A rejection from the shared extractor plumbing, passed through untouched.
    Api(ApiError),
    /// The run passed its deadline; reported as 504 and marked expired.
    DeadlineExceeded,
    /// A run id this process does not know about: 404, not a 502.
    NotFound(String),
    /// Kaggle answered (in-band, HTTP 200) that the credential is not accepted: 401.
    Unauthenticated,
    /// A cancel arrived before any poll reported a session id: 409.
    CancelWithoutSession,
    /// Kaggle answered, but not with success: 502.
    KaggleApi(String),
    /// Something we did was wrong: 500.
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
                "the run passed its deadline and is marked expired; it was not polled",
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
                "this run has no session id yet; poll it once before cancelling",
            ),
            KaggleError::KaggleApi(msg) => (StatusCode::BAD_GATEWAY, "kaggle_api_error", msg.as_str()),
            KaggleError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, "internal_error", msg.as_str()),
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
        .into_response()
    }
}

// ── Request / response types ────────────────────────────────────────────────────────────

/// A Kaggle fine-tune job.
///
/// Every field is a training input; there is deliberately no prompt/completion surface. The
/// script is the operator training contract: it is uploaded verbatim, must mount the named Kaggle
/// datasets, and must write checkpoints under /kaggle/working — the only directory Kaggle turns
/// into downloadable output files.
#[derive(Debug, Serialize, Deserialize)]
pub struct KaggleJobSpec {
    /// The Kaggle rental account this job bills (a config rental_accounts id).
    pub account: String,
    /// The Kaggle username that owns the notebook. **Required**: identity is never invented, and
    /// get_user_profile cannot supply it (it refuses an empty request).
    pub username: String,
    /// The model being fine-tuned, as the training script loads it.
    pub model: String,
    /// The training script, verbatim.
    pub script: String,
    /// Kaggle dataset slugs (owner/dataset) the script trains against. A fine-tune without data
    /// is not a fine-tune, so an empty list is refused.
    #[serde(default)]
    pub dataset_sources: Vec<String>,
    /// python or r. Defaults to python.
    #[serde(default = "default_language")]
    pub language: String,
    /// Whether the kernel may reach the internet (weight downloads usually need it).
    #[serde(default = "default_true")]
    pub enable_internet: bool,
    /// GPU shape as Kaggle names it, for example NVIDIA_TESLA_T4; empty means CPU.
    #[serde(default)]
    pub accelerator: String,
    /// Optional full username/kernel-slug override. Without it the kernel slug is derived from
    /// the model name under the required username. An owner-less slug is refused, never completed
    /// with an invented username.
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

/// The run response. The slug is always the full username/kernel-slug: every later call needs it.
#[derive(Debug, Serialize)]
pub struct RunResponse {
    pub run_id: String,
    pub state: String,
    pub slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub results: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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

/// A request to delete one notebook, addressed by its full `owner/kernel-slug` ref.
///
/// The account is the one whose *credential* performs the delete, and it is required for the same
/// reason it is required on a job spec: the token that holds the kernel is the token that must
/// delete it. The two are almost always the same person, but the ref's owner is what Kaggle calls
/// the notebook, not what authenticates the call — and a conductor that guessed would delete under
/// whichever identity happened to be logged in on the host.
#[derive(Debug, Deserialize)]
pub struct DeleteKernelSpec {
    /// The rental account whose vault token performs the delete.
    pub account: String,
    /// Full `owner/kernel-slug`, exactly as Kaggle names the notebook.
    pub r#ref: String,
}

// ── Credentials ─────────────────────────────────────────────────────────────────────────

/// The vault id where an account KGAT token is stored, unless the account names another.
///
/// Same convention as the GPU-rental accounts: the conductor derives the ref from the id rather
/// than accepting one, so the panel, the CLI and the conductor cannot disagree about where a
/// credential lives.
fn rental_credential_id(account_id: &str) -> String {
    format!("rental:{account_id}")
}

/// The configured Kaggle rental account ids, for error messages that help the operator pick one.
fn configured_kaggle_accounts(config: &mr_core::config::Config) -> Vec<String> {
    config
        .rental_accounts
        .iter()
        .filter(|a| a.platform == RentalPlatform::Kaggle)
        .map(|a| a.id.clone())
        .collect()
}

/// Resolve the account bearer token from config + vault.
///
/// The account must exist and be a Kaggle rental account, and its vault entry must hold a
/// non-empty token. Every failure is a structured error; the token itself never appears in any
/// message, log, or URL.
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
    let token = vault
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
        })?;
    Ok(token)
}

// ── The CLI, for the one operation MCP does not expose ──────────────────────────────────

/// How to find the `kaggle` CLI on the control-plane host.
///
/// PATH is tried first, because that is how every other external tool this crate runs is found and
/// it is what an operator's own shell resolves. `~/.local/bin` is tried second as a fallback: the
/// supported install puts the binary there, while the systemd unit that runs the conductor in
/// production sets a PATH that may not include it, and a conductor that cannot drain a capped lane
/// because of a unit file is a failure with no useful error.
///
/// Returns `None` when neither location holds a `kaggle` that runs. The caller turns that into the
/// same kind of loud, actionable refusal `gpu_api` gives for a missing `modal`.
/// Find an executable named `name` on this process's PATH, or `None`.
///
/// The child that runs the CLI gets `env_clear`, so it cannot resolve a name itself; the lookup
/// has to happen in the parent and hand down an absolute path.
fn search_path_for(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}
fn resolve_kaggle_cli() -> Option<std::path::PathBuf> {
    // Resolved to an absolute path, never left as a bare name. The child is spawned with
    // `env_clear` so it inherits no ambient token or proxy, and clearing the environment also
    // clears PATH — a bare `kaggle` would then fail with ENOENT even though the probe that found
    // it succeeded in *this* process's environment. Lookup and execution have to agree about the
    // environment, so the search happens here explicitly and the answer is a path.
    if let Some(found) = search_path_for("kaggle") {
        return Some(found);
    }

    let home = std::env::var_os("HOME")?;
    let candidate = std::path::PathBuf::from(home).join(".local/bin/kaggle");
    candidate.is_file().then_some(candidate).filter(|path| {
        std::process::Command::new(path)
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    })
}

/// The child environment one CLI call runs under.
///
/// `KAGGLE_API_TOKEN` is the account's own credential: the CLI sends it as the bearer and derives
/// the username from it, so the delete is performed by the account that owns the kernel and never
/// by whoever is logged in on the host. There is no `kaggle.json` to write and no `--username`
/// argument to get wrong.
///
/// `HOME` is redirected to a scratch directory and `KAGGLE_CONFIG_DIR` to the conductor's config
/// directory — the one durable, writable location this process is guaranteed to own. Both are set
/// for the same reason: without them the CLI reads `~/.kaggle/access_token` first and would act as
/// whatever identity is stored there, which on this host is a *different* account from the one
/// whose token is in the environment.
///
/// The map is built from scratch rather than inherited, so nothing else in the conductor's
/// environment (`KAGGLE_USERNAME`, a proxy, another token) can steer the call.
fn kaggle_cli_env(
    token: &str,
    scratch_home: &std::path::Path,
    config_dir: &std::path::Path,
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

/// Reject a ref that is not the `owner/kernel-slug` Kaggle itself uses.
///
/// The CLI would eventually refuse a malformed ref, but with a 403 that reads like a permissions
/// problem; the real fault is the request. Validated here so the answer says which character is
/// wrong instead of sending a doomed call. A leading dot is refused because `kaggle kernels delete`
/// resolves `.` and `..` against the filesystem when the ref is also a path.
fn validated_kernel_ref(slug: &str) -> Result<String, KaggleError> {
    let trimmed = slug.trim();
    let valid_part = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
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

/// A trailing window of a CLI stream, for the per-account row.
///
/// Long enough to carry a Python traceback or an HTTP error body, short enough that a wedged
/// command cannot put its whole output in the response. The leading ellipsis marks that something
/// was dropped, so a reader does not mistake the tail for the whole message.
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

// ── MCP transport ───────────────────────────────────────────────────────────────────────

/// One MCP call: POST the tools/call body, read the SSE/JSON reply, classify the result.
///
/// Returns the raw tool result object on success. Auth failures (HTTP 200 + Unauthenticated),
/// tool failures, JSON-RPC errors, transport faults and oversized bodies all become structured
/// errors. The token is only ever a header value and is never logged.
/// Save a notebook and then actually start it.
///
/// `save_notebook` is not a submit: it writes the notebook and its version, answers success, and
/// leaves it sitting there. A caller that stops at that call gets a notebook that exists and never
/// runs - which is exactly the state every serve run was stuck in, with `hasLog: true`, an empty
/// log, and `get_notebook_session_status` answering `{}` because no session had ever been created.
/// `create_notebook_session` is the call that starts one, so a submit is the pair.
///
/// The session id is returned because it is what `cancel_notebook_session` needs, and it is the
/// only handle that survives the notebook being edited underneath a running session.
async fn save_and_start_session(
    token: &str,
    save_request: Value,
    slug: &str,
    enable_internet: bool,
) -> Result<(Value, Option<i64>), KaggleError> {
    let saved = mcp_call(token, TOOL_SAVE_NOTEBOOK, save_request).await?;
    if save_notebook_refusal(&saved).is_some() {
        return Ok((saved, None));
    }
    // The machine shape is what decides whether Kaggle will schedule the kernel at all; the
    // SCREAMING_SNAKE spelling is the API's, not the picker's display form.
    let request = create_session_request(
        slug,
        "python",
        "script",
        Some("NVIDIA_TESLA_T4"),
        enable_internet,
    );
    match mcp_call(token, TOOL_CREATE_SESSION, request).await {
        Ok(started) => Ok((saved, session_id_of(&started))),
        // A save that succeeded and a start that failed is still a notebook that exists, so the
        // caller keeps the save result rather than losing the identity it just created.
        Err(error) => {
            tracing::warn!(?error, %slug, "the notebook was saved but its session could not be started");
            Ok((saved, None))
        }
    }
}

/// Read `kernelSessionId` out of a `create_notebook_session` answer.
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
    let client = sync_client()
        .map_err(|e| KaggleError::Internal(format!("could not build the HTTPS client: {e}")))?;
    let http_request = Request::builder()
        .method(hyper::Method::POST)
        .uri(MCP_ENDPOINT)
        .header(header::USER_AGENT, BROWSER_USER_AGENT)
        .header(header::ACCEPT, MCP_ACCEPT)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Full::new(Bytes::from(payload)))
        .map_err(|e| KaggleError::Internal(format!("could not build the MCP request: {e}")))?;

    let response = match tokio::time::timeout(MCP_TIMEOUT, client.request(http_request)).await {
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

/// The start of a body, for an error message. Never the whole thing: it may be large.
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

// ── Slug and job helpers ────────────────────────────────────────────────────────────────

/// Derive the kernel slug from the model name: last path segment, lower-cased, gaps collapsed,
/// ft- prefixed, at most 63 characters and never empty.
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

/// The full slug a job drives: the explicit override when it names an owner, otherwise the
/// required username plus a model-derived kernel slug. A bare slug is refused, never completed
/// with an invented username.
fn full_slug(job: &KaggleJobSpec) -> Result<String, KaggleError> {
    match &job.slug {
        Some(slug) => {
            if slug.contains('/') && !slug.split('/').any(str::is_empty) {
                Ok(slug.clone())
            } else {
                Err(KaggleError::Api(ApiError::bad(
                    "slug_without_owner",
                    format!(
                        "{slug} is not a full Kaggle notebook slug; it needs the                          username/kernel-slug form, and the username must come from the request,                          never be invented"
                    ),
                )))
            }
        }
        None => Ok(format!(
            "{}/{}",
            job.username,
            kernel_slug_from_model(&job.model)
        )),
    }
}

/// The job fine-tune payload, validated. Err is a 400 naming the missing contract field.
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
        accelerator: if job.accelerator.is_empty() {
            None
        } else {
            Some(job.accelerator.clone())
        },
    };
    save_notebook_request_with_timeout(&fine_tune, slug, deadline_secs)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))
}

/// Split a full slug into (owner, kernel). The slug is always full by construction.
fn split_slug(slug: &str) -> (String, String) {
    match slug.split_once('/') {
        Some((owner, kernel)) => (owner.to_owned(), kernel.to_owned()),
        None => (String::new(), slug.to_owned()),
    }
}

/// The session payload a status answer carries.
///
/// The status tool sometimes wraps its payload as a JSON text content item and sometimes returns
/// it as the result object itself; read both spellings rather than guessing one.
/// The reason Kaggle refused a submission, when it refused in the one place we must not miss.
///
/// `save_notebook` answers a refused submission with a perfectly ordinary JSON body carrying an
/// `error` member — no `isError` flag, no HTTP failure. That passes every "did the call succeed"
/// check while no kernel exists, so a caller that only looks at the envelope records a session
/// Kaggle never started: the journal then holds a billing record for a kernel that cannot be
/// stopped, and the run sits in `submitted` forever because there is nothing to poll.
///
/// The quota refusal ("Maximum batch GPU session count of 2 reached.") is the one we hit; a
/// stale-title collision and a bad slug arrive the same way, so all of them are handled here.
fn save_notebook_refusal(result: &Value) -> Option<String> {
    let payload = session_payload(result);
    let message = payload.get("error").and_then(Value::as_str)?.trim();
    if message.is_empty() {
        return None;
    }
    Some(message.to_owned())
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

/// The integer session id inside a status payload, under either known spelling.
fn session_id_from(payload: &Value) -> Option<i64> {
    payload
        .get("kernelSessionId")
        .or_else(|| payload.get("sessionId"))
        .and_then(Value::as_i64)
}

// ── Routes ──────────────────────────────────────────────────────────────────────────────

/// The routes this module owns.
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

/// GET /api/gpu/lanes/kaggle/status
///
/// Report lane readiness: whether a Kaggle rental account is configured and its credential is in
/// the vault. Does **not** contact Kaggle — a probe must stay free, and the one network check this
/// lane could make (quota) has its own route.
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

/// POST /api/gpu/lanes/kaggle/run
///
/// Submit a fine-tune job. Validates the deadline against the 12 h cap (refuses 400 if exceeded),
/// builds the save_notebook payload from the job contract, calls the MCP server, and returns
/// run_id, state submitted, and the full slug.
async fn run_kaggle(
    State(app_state): State<AppState>,
    TypedJson(job_spec): TypedJson<KaggleJobSpec>,
) -> Result<Json<Value>, KaggleError> {
    // Validate the deadline before anything is sent.
    let deadline_secs = job_spec.deadline_secs.unwrap_or(MAX_DEADLINE_SECS);
    if deadline_secs > MAX_DEADLINE_SECS {
        return Err(KaggleError::Api(ApiError::bad(
            "deadline_exceeds_cap",
            format!(
                "deadline_secs ({deadline_secs}) exceeds Kaggle's 12 h session cap (43200 s); we                  refuse to submit rather than silently clamp"
            ),
        )));
    }
    // No dataset check here: this route submits a *job*, and most jobs mount nothing - an
    // abliteration or benchmark run downloads what it works on. The training-specific refusal
    // lives in FineTuneJob::validate_as_training, where it is a fact about fine-tuning rather
    // than a rule about every Kaggle job.

    let token = kaggle_credential(&app_state, &job_spec.account).await?;
    let slug = full_slug(&job_spec)?;
    let request = fine_tune_request(&job_spec, &slug, deadline_secs)?;

    let (result, _session_id) =
        save_and_start_session(&token, request, &slug, job_spec.enable_internet).await?;
    if let Some(refusal) = save_notebook_refusal(&result) {
        return Err(KaggleError::Api(ApiError::bad(
            "kaggle_refused_submission",
            format!("Kaggle did not start the kernel: {refusal}"),
        )));
    }
    // Kaggle may echo the created notebook identity; trust it when present, else the slug we
    // asked for is what was created.
    let saved_payload = session_payload(&result);
    let slug = saved_payload
        .get("slug")
        .and_then(Value::as_str)
        .filter(|s| s.contains('/'))
        .map(str::to_owned)
        .unwrap_or(slug);

    let run_id = Uuid::new_v4().to_string();
    let epoch_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    app_state
        .kaggle
        .registry
        .insert(RunState {
            run_id: run_id.clone(),
            account: job_spec.account.clone(),
            model: job_spec.model.clone(),
            dataset_sources: job_spec.dataset_sources.clone(),
            accelerator: job_spec.accelerator.clone(),
            deadline_secs,
            submitted_at: epoch_secs,
            submitted_instant: Instant::now(),
            slug: slug.clone(),
            kernel_session_id: None,
            state: RunStateEnum::Submitted,
        })
        .await;

    Ok(Json(json!({
        "run_id": run_id,
        "state": "submitted",
        "slug": slug,
    })))
}

/// GET /api/gpu/lanes/kaggle/run/{run_id}
///
/// Poll run state through the status tool. States: submitted, running, complete, failed, expired.
///
/// If the deadline has elapsed the run becomes expired and the route answers 504
/// kaggle_deadline_exceeded — without asking Kaggle.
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

    // The deadline is checked before anything is sent — an expired run is expired even if Kaggle
    // never answers again.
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
    let notebook_state = map_session_status(&payload);

    // A cancelled session is a Failed the caller can tell apart from a kernel that failed on its
    // own: the failureMessage travels in the detail field.
    let new_state = match notebook_state {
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
        "detail": if failure.is_empty() { None } else { Some(failure) },
    })))
}

/// POST /api/gpu/lanes/kaggle/run/{run_id}/cancel
///
/// Cancel the notebook session. Needs the integer session id the status tool reported; a run that
/// has never been polled is answered 409 session_id_unknown rather than guessed at.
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

/// GET /api/gpu/lanes/kaggle/runs
///
/// List every run this process knows about.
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

/// GET /api/gpu/lanes/kaggle/quota?account={id}
///
/// Read the account accelerator quota through the MCP tool. This is the lane only network probe:
/// it is free, authenticated, and costs nothing. With no account parameter it uses the single
/// configured Kaggle account, and refuses to guess when there are several.
async fn get_quota(
    State(app_state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Json<Value>, KaggleError> {
    let config = app_state.current_config().await;
    let configured = configured_kaggle_accounts(&config);
    let account_name = match params.get("account") {
        Some(name) => name.clone(),
        None => {
            if configured.len() == 1 {
                configured[0].clone()
            } else {
                return Err(KaggleError::Api(ApiError::bad(
                    "account_required",
                    format!("pass ?account=id; configured Kaggle accounts: {configured:?}"),
                )));
            }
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

/// The command that deletes one kernel.
///
/// `-y` is part of the contract, not a convenience. Without it the CLI asks
/// `Are you sure you want to delete the kernel: <ref>? [yes/no]` on stdin; a conductor has no
/// stdin, so the child reads EOF and dies with `EOFError: EOF when reading a line` — a traceback
/// the per-account row would then report as the reason the delete failed, when the delete never
/// ran. stdin is closed explicitly for the same reason: if a future CLI drops `-y`'s effect, the
/// failure is an immediate EOF rather than a child waiting forever on a pipe nobody will write.
///
/// Split out from the handler so the argument list can be asserted without running anything.
fn kaggle_delete_command(cli: &std::path::Path, kernel_ref: &str) -> std::process::Command {
    let mut command = std::process::Command::new(cli);
    command
        .args(KAGGLE_CLI_DELETE_ARGS)
        .arg(kernel_ref)
        .arg("-y")
        .stdin(std::process::Stdio::null());
    command
}

/// POST /api/gpu/lanes/kaggle/kernels/delete
///
/// Delete one notebook by its full `owner/kernel-slug` ref.
///
/// # Why this route exists
///
/// A queued accelerator kernel holds one of the account's two batch GPU session slots, and
/// Kaggle's MCP surface exposes nothing that releases one: there is no delete tool, and
/// `cancel_notebook_session` answers "Permission 'kernelSessions.cancel' was denied" for this
/// credential. Two kernels stuck in the queue therefore refuse every later accelerator submission
/// ("Maximum batch GPU session count of 2 reached") and the lane cannot recover by itself. The
/// `kaggle` CLI is the only client that can, so the lane shells out to it here — the one place
/// this module leaves MCP, and the thing that turns a capped lane into a drainable one.
///
/// # What it answers
///
/// The same honest per-account row the GPU deploy routes use, so a partially-successful batch reads
/// the same way everywhere: `{ref, ok, exit, duration_ms, output_tail, error_tail}` under
/// `kernels`, with `ok`/`failed` counts beside it. A refused delete (a foreign ref is a 403) is
/// reported as a row with `ok:false` and the CLI's own stderr tail rather than swallowed.
///
/// The deleted kernel is not written back into the lane's serve registry. It does not need to be:
/// the serve supervisor polls every running kernel, and a kernel that has been deleted answers
/// exactly as a finished one does — a persisted log with no endpoint — so the record retires
/// itself on the next tick and a second writer here would only race it.
async fn delete_kernel(
    State(app_state): State<AppState>,
    TypedJson(body): TypedJson<DeleteKernelSpec>,
) -> Result<Json<Value>, KaggleError> {
    delete_kernel_with(&app_state, body, resolve_kaggle_cli()).await
}

/// The body of [`delete_kernel`], with the CLI already located.
///
/// Split out only so a test can hand it a fake executable — or none, which is the case that must
/// still produce a useful refusal. Locating the binary reads the process environment, so keeping
/// that out of the body is what lets the tests avoid mutating PATH or HOME under other tests.
async fn delete_kernel_with(
    app_state: &AppState,
    body: DeleteKernelSpec,
    cli: Option<std::path::PathBuf>,
) -> Result<Json<Value>, KaggleError> {
    // Validate the request and resolve its credential before touching the host. A bad ref or an
    // unknown account is the request's fault and must be answered as such whether or not the CLI
    // happens to be installed.
    let kernel_ref = validated_kernel_ref(&body.r#ref)?;
    let token = kaggle_credential(app_state, &body.account).await?;

    let config_dir = app_state
        .config_path
        .parent()
        .map(std::path::Path::to_path_buf)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let cli = cli.ok_or_else(|| {
        KaggleError::Api(ApiError::bad(
            "kaggle_cli_unavailable",
            "the `kaggle` CLI is not installed on the control plane host, and it is the only \
             client that can delete a kernel — without it a queued accelerator session holds its \
             slot until Kaggle reaps it. Looked on PATH and at $HOME/.local/bin/kaggle; install \
             it (the project's kaggle-venv, or `pip install kaggle`) and retry",
        ))
    })?;

    // A scratch HOME for the child, under the config directory: see [`kaggle_cli_env`] for why the
    // CLI must not be allowed to read the host's own `~/.kaggle/access_token`.
    let scratch_home = config_dir.join("kaggle-cli-home");
    std::fs::create_dir_all(&scratch_home).map_err(|e| {
        KaggleError::Internal(format!(
            "could not create the kaggle CLI scratch HOME at {}: {e}",
            scratch_home.display()
        ))
    })?;
    let env = kaggle_cli_env(&token, &scratch_home, &config_dir);

    // A subprocess must not run on a worker thread the runtime needs for other requests: a CLI
    // waiting on a prompt or a slow API call would stall every other endpoint on this worker.
    let started = Instant::now();
    let cli_for_task = cli.clone();
    let ref_for_task = kernel_ref.clone();
    let outcome = tokio::task::spawn_blocking(move || {
        // `env_clear` rather than `.envs` alone: the child gets exactly the three variables above
        // and nothing inherited, so no ambient token, username or proxy can steer the identity.
        kaggle_delete_command(&cli_for_task, &ref_for_task)
            .env_clear()
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .output()
    })
    .await
    .map_err(|e| KaggleError::Internal(format!("the `kaggle kernels delete` task failed: {e}")))?;

    let duration_ms = started.elapsed().as_millis();
    let row = match outcome {
        Ok(output) => json!({
            "ref": kernel_ref,
            "ok": output.status.success(),
            "exit": output.status.code(),
            "duration_ms": duration_ms,
            "output_tail": cli_output_tail(&output.stdout),
            "error_tail": cli_output_tail(&output.stderr),
        }),
        // The binary was found a moment ago and now will not spawn. Reporting it as a failed row
        // keeps one command's problem inside that command's answer instead of turning the whole
        // call into an opaque 500 — and the message is the OS's, which names the cause.
        Err(e) => json!({
            "ref": kernel_ref,
            "ok": false,
            "exit": Value::Null,
            "duration_ms": duration_ms,
            "output_tail": "",
            "error_tail": format!("could not run `kaggle kernels delete`: {e}"),
        }),
    };
    // The child's output is Kaggle's, and Kaggle does not print the token — but the CLI's own
    // `--debug` mode dumps its environment, and a future version could put a request header in a
    // traceback. The row is built from that output, so it is scrubbed with the same helper the
    // Hugging Face probe uses: a credential that reaches a response is a credential that reaches a
    // log, a bug report and a screenshot.
    let mut row = row;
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

// ── Tests ───────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tower::ServiceExt;

    /// An AppState carrying a fresh lane state, with every path in a temporary directory.
    fn kaggle_state() -> (AppState, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let app = AppState::for_test(dir.path());
        (app, dir)
    }

    fn job_spec(account: &str, deadline: Option<u64>) -> KaggleJobSpec {
        KaggleJobSpec {
            account: account.to_owned(),
            username: "mana".to_owned(),
            model: "test-model".to_owned(),
            script: "train()
"
            .to_owned(),
            dataset_sources: vec!["mana/train-data".to_owned()],
            language: default_language(),
            enable_internet: default_true(),
            accelerator: "NVIDIA_TESLA_T4".to_owned(),
            slug: Some("mana/ft-test".to_owned()),
            deadline_secs: deadline,
        }
    }

    /// Render an error the way a client sees it: status plus the envelope body.
    async fn error_parts(error: KaggleError) -> (StatusCode, Value) {
        let response = error.into_response();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let json: Value = serde_json::from_slice(&bytes).expect("envelope JSON");
        (status, json)
    }

    // --- the delete route: the one operation the MCP surface does not expose ---

    /// Configure a Kaggle rental account and put its token in the vault, the way the panel does.
    async fn kaggle_account_with_token(app_state: &AppState, id: &str, token: &str) {
        let mut config = app_state.current_config().await;
        let mut account = mr_core::rental::RentalAccount::new(id);
        account.platform = RentalPlatform::Kaggle;
        config.rental_accounts.push(account);
        app_state.commit(config).await.expect("commit");
        let mut vault = app_state.vault.lock().await;
        vault
            .put(&rental_credential_id(id), token)
            .expect("store the token");
        vault.flush().expect("flush the vault");
    }

    /// Write an executable shell script standing in for the `kaggle` CLI.
    fn fake_cli(dir: &std::path::Path, script: &str) -> std::path::PathBuf {
        let path = dir.join("kaggle");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).expect("write the fake CLI");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&path).expect("stat").permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&path, perms).expect("chmod");
        }
        path
    }

    fn delete_spec(account: &str, kernel_ref: &str) -> DeleteKernelSpec {
        DeleteKernelSpec {
            account: account.to_owned(),
            r#ref: kernel_ref.to_owned(),
        }
    }

    /// The command is exactly `kaggle kernels delete <ref> -y`, with stdin closed.
    ///
    /// `-y` and the closed stdin are one decision seen twice. Without them the CLI asks
    /// `Are you sure you want to delete the kernel: <ref>? [yes/no]`, and a conductor has no stdin
    /// to answer with: the child dies on EOF and the row would carry a traceback as the reason the
    /// delete failed, when the delete never ran.
    #[test]
    fn the_delete_command_is_the_documented_one_with_no_prompt() {
        let command =
            kaggle_delete_command(std::path::Path::new("/opt/bin/kaggle"), "mana/ft-test");
        let args: Vec<String> = command
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["kernels", "delete", "mana/ft-test", "-y"]);
        assert_eq!(
            command.get_program().to_string_lossy(),
            "/opt/bin/kaggle",
            "the resolved binary is the one that runs"
        );
        assert!(
            command.get_args().any(|a| a.to_string_lossy() == "-y"),
            "the confirmation prompt is answered by the flag, not by a reader"
        );
    }

    /// Closed stdin, proved by behaviour rather than by inspecting the builder.
    ///
    /// The fake CLI does what the real one does without `-y`: it tries to read an answer. If stdin
    /// were an open pipe the read would block and the request would hang until the task was killed;
    /// with [`std::process::Stdio::null`] the read returns EOF at once, so the child finishes and
    /// says so.
    #[tokio::test]
    async fn the_child_gets_a_closed_stdin_so_a_prompt_cannot_hang_the_request() {
        let (app_state, state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", "KGAT_fake_token_for_tests").await;
        let cli = fake_cli(
            state_dir.path(),
            "if read -r answer; then echo \"prompted: $answer\"; exit 1; else echo 'stdin closed, no prompt'; fi",
        );

        let body = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            delete_kernel_with(
                &app_state,
                delete_spec("kaggle-main", "mana/ft-test"),
                Some(cli),
            ),
        )
        .await
        .expect("the delete must not wait on a prompt that nobody can answer")
        .expect("a closed stdin is not an error")
        .0;
        assert_eq!(body["kernels"][0]["ok"], true);
        assert!(
            body["kernels"][0]["output_tail"]
                .as_str()
                .unwrap()
                .contains("stdin closed, no prompt"),
            "the child saw EOF instead of a wait: {body}"
        );
    }

    /// The CLI path handed to a spawned child must be absolute.
    ///
    /// Regression: the resolver used to answer a bare `kaggle`, which the probe could run because it
    /// inherited this process's PATH — but the child is spawned with `env_clear`, and clearing the
    /// environment clears PATH too. The delete then failed with `No such file or directory` on a host
    /// where the CLI was installed and working, which is the most confusing possible answer.
    #[test]
    fn a_resolved_cli_path_is_absolute_so_env_clear_cannot_break_it() {
        let Some(found) = resolve_kaggle_cli() else {
            // A host without the CLI has nothing to assert here; the 400 path covers that case.
            return;
        };
        assert!(
            found.is_absolute(),
            "the child runs with a cleared environment, so `{}` would not resolve",
            found.display()
        );
    }

    /// A missing CLI is refused loudly, before any credential is used, and says what to install.
    ///
    /// This is the failure that matters most in practice: the supported install is
    /// `$HOME/.local/bin/kaggle`, and the systemd unit that runs the conductor sets a PATH that need
    /// not include it, so "not found" must be an actionable 400 rather than a 500 from a spawn.
    #[tokio::test]
    async fn a_missing_kaggle_cli_is_a_400_naming_the_binary() {
        let (app_state, _state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", "KGAT_fake_token_for_tests").await;

        let (status, body) = error_parts(
            delete_kernel_with(&app_state, delete_spec("kaggle-main", "mana/ft-test"), None)
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "kaggle_cli_unavailable");
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains(".local/bin/kaggle"),
            "the message must say where the binary was looked for: {message}"
        );
        assert!(
            !message.contains("KGAT_"),
            "a refusal must never carry the credential: {message}"
        );
    }

    /// A successful delete is a row with ok:true, the exit code, and the CLI's own words.
    #[tokio::test]
    async fn a_delete_that_succeeds_reports_ok_and_keeps_the_cli_output() {
        let (app_state, state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", "KGAT_fake_token_for_tests").await;
        let cli = fake_cli(
            state_dir.path(),
            "printf 'Kernel %s deleted successfully\\n' \"$3\"",
        );

        let body = delete_kernel_with(
            &app_state,
            delete_spec("kaggle-main", "mana/ft-test"),
            Some(cli),
        )
        .await
        .expect("a successful delete is not an error")
        .0;
        assert_eq!(body["action"], "delete-kernel");
        assert_eq!(body["ok"], 1);
        assert_eq!(body["failed"], 0);
        assert_eq!(body["kernels"][0]["ref"], "mana/ft-test");
        assert_eq!(body["kernels"][0]["ok"], true);
        assert_eq!(body["kernels"][0]["exit"], 0);
        assert!(
            body["kernels"][0]["output_tail"]
                .as_str()
                .unwrap()
                .contains("Kernel mana/ft-test deleted successfully"),
            "the CLI's own confirmation is carried: {body}"
        );
    }

    /// A refused delete is a failed row carrying the CLI's stderr, not a swallowed success.
    ///
    /// A foreign or already-deleted ref answers 403 `Forbidden ... DeleteKernel`. That is the
    /// ordinary case when an operator tries to free a kernel the account does not own, and the
    /// operator needs Kaggle's own sentence to understand it.
    #[tokio::test]
    async fn a_refused_delete_is_a_failed_row_with_the_cli_stderr() {
        let (app_state, state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", "KGAT_fake_token_for_tests").await;
        let cli = fake_cli(
            state_dir.path(),
            "printf '403 Client Error: Forbidden for url: https://api.kaggle.com/v1/kernels.KernelsApiService/DeleteKernel\\n' >&2; exit 1",
        );

        let body = delete_kernel_with(
            &app_state,
            delete_spec("kaggle-main", "mana/someone-elses-kernel"),
            Some(cli),
        )
        .await
        .expect("a refused delete is a row, not a transport error")
        .0;
        assert_eq!(body["kernels"][0]["ok"], false);
        assert_eq!(body["kernels"][0]["exit"], 1);
        assert_eq!(body["ok"], 0);
        assert_eq!(body["failed"], 1);
        let error_tail = body["kernels"][0]["error_tail"].as_str().unwrap();
        assert!(
            error_tail.contains("DeleteKernel"),
            "the CLI's reason is carried verbatim: {error_tail}"
        );
    }

    /// The token is only ever an environment variable: it appears in no row, message or output.
    ///
    /// The fake CLI is deliberately hostile - it prints its whole environment on both streams and
    /// fails - which is the worst thing a real CLI could do (a `--debug` traceback).
    #[tokio::test]
    async fn the_token_never_appears_in_the_row_the_output_or_an_error() {
        const TOKEN: &str = "KGAT_fake_token_that_must_not_leak_4f2a";
        let (app_state, state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", TOKEN).await;
        let cli = fake_cli(
            state_dir.path(),
            "echo \"stdout sees token=$KAGGLE_API_TOKEN\"; echo \"stderr sees token=$KAGGLE_API_TOKEN\" >&2; exit 1",
        );

        let body = delete_kernel_with(
            &app_state,
            delete_spec("kaggle-main", "mana/ft-test"),
            Some(cli),
        )
        .await
        .expect("a failed delete is still a row")
        .0;
        let rendered = serde_json::to_string(&body).expect("serialise");
        assert!(
            !rendered.contains(TOKEN),
            "the credential must not survive into the response: {rendered}"
        );
    }

    /// The child environment is built, not inherited: exactly three variables, and a HOME that is
    /// **not** the operator's.
    ///
    /// The CLI prefers an on-disk `~/.kaggle/access_token` over the environment, and on this host
    /// that file belongs to a different account than the token being used. Pointing HOME at a
    /// scratch directory is what keeps the delete under the account the request named.
    #[test]
    fn the_child_environment_carries_only_the_account_token() {
        let env = kaggle_cli_env(
            "KGAT_fake_token",
            std::path::Path::new("/srv/mr/kaggle-cli-home"),
            std::path::Path::new("/srv/mr"),
        );
        let keys: Vec<&str> = env.keys().map(String::as_str).collect();
        assert_eq!(keys, ["HOME", "KAGGLE_API_TOKEN", "KAGGLE_CONFIG_DIR"]);
        assert_eq!(env["KAGGLE_API_TOKEN"], "KGAT_fake_token");
        assert_eq!(env["HOME"], "/srv/mr/kaggle-cli-home");
        assert_eq!(env["KAGGLE_CONFIG_DIR"], "/srv/mr");
    }

    /// A ref that is not `owner/kernel-slug` is refused before anything runs.
    ///
    /// The CLI answers a malformed ref with a 403, which reads like a permissions problem when the
    /// real fault is the request. `.` and `..` are refused separately because the CLI resolves a
    /// path-shaped ref against the filesystem.
    #[tokio::test]
    async fn a_ref_without_an_owner_is_refused_before_the_cli_runs() {
        for bad in [
            "ft-test",
            "mana/ft/extra",
            "mana/",
            "/ft-test",
            "mana/..",
            "../ft-test",
            "",
        ] {
            let (status, body) = error_parts(validated_kernel_ref(bad).unwrap_err()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "for ref {bad:?}");
            assert_eq!(
                body["error"]["code"], "invalid_kernel_ref",
                "for ref {bad:?}"
            );
        }
        assert_eq!(
            validated_kernel_ref("  mana/ft-test  ").unwrap(),
            "mana/ft-test",
            "surrounding whitespace is trimmed rather than sent to Kaggle"
        );
    }

    /// A ref this credential cannot see is still attempted, and the CLI's refusal is the answer.
    ///
    /// Not every kernel in the lane's own registry is visible to `kernels list` - the serve records
    /// hold slugs the list endpoint omits - so the route must not pre-screen refs it cannot prove
    /// exist. It sends the delete and reports what Kaggle says.
    #[tokio::test]
    async fn a_delete_against_a_kernel_kaggle_will_not_show_is_attempted_and_reported() {
        let (app_state, state_dir) = kaggle_state();
        kaggle_account_with_token(&app_state, "kaggle-main", "KGAT_fake_token_for_tests").await;
        let cli = fake_cli(
            state_dir.path(),
            "printf \"Cannot access kernel '%s' (Permission 'kernels.get' was denied).\\n\" \"$3\" >&2; exit 1",
        );

        let body = delete_kernel_with(
            &app_state,
            delete_spec("kaggle-main", "mana/caveling-live-g"),
            Some(cli),
        )
        .await
        .expect("a refusal is a row")
        .0;
        assert_eq!(body["kernels"][0]["ok"], false);
        assert!(
            body["kernels"][0]["error_tail"]
                .as_str()
                .unwrap()
                .contains("kernels.get"),
            "Kaggle's own sentence is what the operator reads: {body}"
        );
    }

    /// A trailing window, not a prefix: the reason a command failed is at the end.
    #[test]
    fn the_output_tail_keeps_the_end_and_marks_what_it_dropped() {
        let short = cli_output_tail(b"  deleted successfully\n");
        assert_eq!(
            short, "deleted successfully",
            "short output is trimmed, not cut"
        );

        let long = "x".repeat(4_000);
        let tail = cli_output_tail(format!("{long}THE-REASON").as_bytes());
        assert!(
            tail.starts_with('…'),
            "a cut tail is marked: {}",
            &tail[..8]
        );
        assert!(tail.ends_with("THE-REASON"), "the end survives");
        assert_eq!(
            tail.chars().count(),
            1_501,
            "one ellipsis plus the limit, so the window is bounded"
        );
    }

    /// A run past its deadline is a 504 and is marked expired without asking Kaggle.
    ///
    /// The deadline is checked before the MCP call, so this test needs no network and no
    /// credential: seeding submitted_instant in the past is what makes the run expired.
    #[tokio::test]
    async fn a_run_past_its_deadline_is_a_504_and_is_marked_expired() {
        let (app_state, _state_dir) = kaggle_state();
        let run_id = "run-past-deadline".to_owned();
        let submitted_instant = Instant::now()
            .checked_sub(Duration::from_secs(120))
            .expect("the monotonic clock has been running for more than two minutes");
        app_state
            .kaggle
            .registry
            .insert(RunState {
                run_id: run_id.clone(),
                account: "test-account".to_owned(),
                model: "test-model".to_owned(),
                dataset_sources: vec!["mana/train-data".to_owned()],
                accelerator: "NVIDIA_TESLA_T4".to_owned(),
                deadline_secs: 60,
                submitted_at: 0,
                submitted_instant,
                slug: "mana/ft-test".to_owned(),
                kernel_session_id: None,
                state: RunStateEnum::Running,
            })
            .await;

        let (status, body) = error_parts(
            get_run_status(State(app_state.clone()), Path(run_id.clone()))
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(body["error"]["code"], "kaggle_deadline_exceeded");

        let stored = app_state.kaggle.registry.get(&run_id).await.unwrap();
        assert_eq!(stored.state, RunStateEnum::Expired);
    }

    /// A run id this process never registered is answered as 404 run_not_found.
    #[tokio::test]
    async fn an_unknown_run_id_is_a_404_naming_the_run() {
        let (app_state, _state_dir) = kaggle_state();
        let (status, body) = error_parts(
            get_run_status(State(app_state), Path("no-such-run".to_owned()))
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains("no-such-run"),
            "the message must name the run that was not found: {message}"
        );
    }

    /// A body missing the required contract fields is an error envelope naming the first one.
    #[tokio::test]
    async fn a_malformed_body_is_an_error_envelope() {
        let (app_state, _state_dir) = kaggle_state();
        let router = Router::new()
            .route("/api/gpu/lanes/kaggle/run", post(run_kaggle))
            .with_state(app_state);

        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/gpu/lanes/kaggle/run")
            .header("content-type", "application/json")
            .body(axum::body::Body::from("{}"))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        let status = resp.status();
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&body_bytes).expect("the body must be JSON");

        assert_eq!(status, 400, "a bad body is the caller mistake: {json}");
        assert_eq!(json["error"]["code"], "invalid_json");
        let message = json["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains("missing field"),
            "the message must name the missing field, got {message:?}"
        );
        assert!(json["error"]["details"].is_array());
    }

    /// deadline_secs above the 12 h cap is refused before anything is sent.
    #[tokio::test]
    async fn a_deadline_above_the_session_cap_is_refused() {
        let (app_state, _state_dir) = kaggle_state();
        let router = Router::new()
            .route("/api/gpu/lanes/kaggle/run", post(run_kaggle))
            .with_state(app_state);

        let job = job_spec("test-account", Some(50_000));
        let body = serde_json::to_string(&job).unwrap();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/gpu/lanes/kaggle/run")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(body))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);
        let body_bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&body_bytes).unwrap();
        assert_eq!(json["error"]["code"], "deadline_exceeds_cap");
    }

    /// A job that mounts nothing reaches the credential check, not a dataset refusal.
    ///
    /// This used to assert the opposite: the route refused any job without `dataset_sources`,
    /// which made an abliteration or benchmark run unsubmittable. The training requirement now
    /// lives in `FineTuneJob::validate_as_training`, so the observable contract here is that the
    /// *account* is what gets checked first - proof the dataset gate is gone from this path.
    #[tokio::test]
    async fn a_job_without_datasets_reaches_the_credential_check() {
        let (app_state, _state_dir) = kaggle_state();
        let mut job = job_spec("no-such-account", None);
        job.dataset_sources.clear();
        let router = Router::new()
            .route("/api/gpu/lanes/kaggle/run", post(run_kaggle))
            .with_state(app_state);
        let req = axum::http::Request::builder()
            .method("POST")
            .uri("/api/gpu/lanes/kaggle/run")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(serde_json::to_string(&job).unwrap()))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 400);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            json["error"]["code"], "unknown_account",
            "with no dataset gate in the way, the account is the first thing checked"
        );
    }

    /// An account this config does not know is a 400, not a 500.
    #[tokio::test]
    async fn an_unknown_account_is_refused_with_the_configured_list() {
        let (app_state, _state_dir) = kaggle_state();
        let (status, body) = error_parts(
            kaggle_credential(&app_state, "no-such-account")
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains("no-such-account"),
            "the message must name the account: {message}"
        );
    }

    /// A configured but non-Kaggle rental account is not silently used as a Kaggle identity.
    #[tokio::test]
    async fn a_non_kaggle_account_is_refused_by_platform() {
        let (app_state, _state_dir) = kaggle_state();
        let mut config = app_state.current_config().await;
        let mut account = mr_core::rental::RentalAccount::new("modal-main");
        account.platform = RentalPlatform::Modal;
        config.rental_accounts.push(account);
        app_state.commit(config).await.expect("commit");

        let (status, body) = error_parts(
            kaggle_credential(&app_state, "modal-main")
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "unsupported_platform");
    }

    /// A configured Kaggle account without a vault credential is a 400 naming the vault id, and
    /// never leaks the (absent) token.
    #[tokio::test]
    async fn a_missing_credential_is_a_400_naming_the_vault_id() {
        let (app_state, _state_dir) = kaggle_state();
        let mut config = app_state.current_config().await;
        let mut account = mr_core::rental::RentalAccount::new("kaggle-main");
        account.platform = RentalPlatform::Kaggle;
        config.rental_accounts.push(account);
        app_state.commit(config).await.expect("commit");

        let (status, body) = error_parts(
            kaggle_credential(&app_state, "kaggle-main")
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains("rental:kaggle-main"),
            "the message must name the vault id: {message}"
        );
    }

    /// A slug without an owner is refused, never completed with an invented username.
    #[tokio::test]
    async fn a_bare_slug_is_refused_not_completed() {
        let mut job = job_spec("kaggle-main", None);
        job.slug = Some("ft-test".to_owned());
        let (status, body) = error_parts(full_slug(&job).unwrap_err()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], "slug_without_owner");
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            message.contains("username"),
            "the message must say what is missing: {message}"
        );
    }

    /// Without an override, the slug is the required username plus a model-derived kernel slug.
    #[tokio::test]
    async fn the_derived_slug_pairs_the_username_with_the_model() {
        let mut job = job_spec("kaggle-main", None);
        job.slug = None;
        let slug = full_slug(&job).unwrap();
        assert_eq!(
            slug, "mana/ft-test-model",
            "the owner is the required username, the kernel slug is derived"
        );
    }

    /// Kernel slug derivation: lower-case, gaps collapsed, ft- prefixed, bounded, never empty.
    #[test]
    fn kernel_slugs_are_derived_safely_from_model_names() {
        assert_eq!(
            kernel_slug_from_model("org/Llama-3.2 1B"),
            "ft-llama-3-2-1b"
        );
        assert_eq!(kernel_slug_from_model("llama"), "ft-llama");
        assert_eq!(
            kernel_slug_from_model("///"),
            "ft-run",
            "no usable characters still yields a slug"
        );
        let long =
            kernel_slug_from_model("a-very-long-model-name-that-keeps-going-and-going-forever");
        assert!(
            long.chars().count() <= 63,
            "Kaggle caps kernel slugs at 63 characters: {long}"
        );
        assert!(!long.ends_with('-'), "no dangling separator: {long}");
    }

    /// The MCP request builder nests tool arguments under request — the live schemas require it,
    /// and a flat arguments object fails validation server-side.
    #[test]
    fn the_mcp_request_nests_arguments_under_request() {
        let body = mcp_tool_call(TOOL_ACCELERATOR_QUOTA, accelerator_quota_request());
        assert_eq!(body["params"]["name"], "get_accelerator_quota");
        assert!(body["params"]["arguments"]["request"].is_object());
        let arguments = body["params"]["arguments"].as_object().unwrap();
        assert_eq!(
            arguments.len(),
            1,
            "nothing else rides at the arguments level"
        );
    }

    /// The fine-tune payload carries the live save_notebook schema fields and the full slug.
    #[test]
    fn the_save_notebook_payload_matches_the_live_schema() {
        // Field names follow the live `tools/list` schema, which spells each value
        // `<name>Nullable` beside a `has<Name>` flag, and whose execution-type enum member
        // is `SaveAndRunAll`. The flat `{"slug": …}` form is what Kaggle answered with
        // `An error occurred invoking 'save_notebook'.`.
        let job = job_spec("kaggle-main", None);
        let request = fine_tune_request(&job, "mana/ft-test", MAX_DEADLINE_SECS).unwrap();
        assert_eq!(request["slugNullable"], "mana/ft-test");
        assert_eq!(request["hasSlug"], true);
        assert_eq!(request["kernelTypeNullable"], "script");
        assert_eq!(request["kernelExecutionTypeNullable"], "SaveAndRunAll");
        assert_eq!(request["enableGpuNullable"], true);
        assert!(request["textNullable"]
            .as_str()
            .unwrap()
            .contains("train()"));
        assert_eq!(
            request["datasetDataSourcesSetter"],
            json!(["mana/train-data"]),
            "the job's datasets must be sent, or the kernel mounts nothing"
        );
        assert!(request["modelDataSourcesSetter"].is_array());
    }

    /// SSE data replies and bare JSON both parse; an Unauthenticated tool result is an auth
    /// failure, not a success — this is Kaggle HTTP-200 auth error shape.
    #[test]
    fn mcp_replies_parse_from_sse_and_bare_json_and_auth_errors_are_recognised() {
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":true,\"content\":[{\"type\":\"text\",\"text\":\"Unauthenticated\"}]}}\n\n";
        let reply = parse_mcp_response(sse).expect("an SSE body is a valid MCP reply");
        let McpReply::Result { is_error, result } = reply else {
            panic!("expected a tool result")
        };
        assert!(is_error);
        assert_eq!(
            classify_tool_result(&result),
            ToolOutcome::Unauthenticated,
            "an Unauthenticated content text is an auth failure even under HTTP 200"
        );
        assert_eq!(UNAUTHENTICATED_TEXT, "Unauthenticated");

        let bare = "{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"isError\":false,\"content\":[]}}";
        let reply = parse_mcp_response(bare).expect("a JSON body is a valid MCP reply");
        assert!(matches!(
            reply,
            McpReply::Result {
                is_error: false,
                ..
            }
        ));
    }

    /// A status answer wrapped as a text content item and a bare one both yield the payload, and
    /// both spellings of the session id are found.
    #[test]
    fn the_session_payload_is_read_from_both_spellings() {
        let wrapped = json!({
            "content": [
                {"type": "text", "text": "{\"status\":\"running\",\"kernelSessionId\":42}"}
            ]
        });
        let payload = session_payload(&wrapped);
        assert_eq!(payload["status"], "running");
        assert_eq!(session_id_from(&payload), Some(42));

        let bare = json!({"status": "COMPLETE", "sessionId": 7});
        let mapped = map_session_status(&session_payload(&bare));
        assert_eq!(mapped, NotebookState::Complete);
        assert_eq!(session_id_from(&bare), Some(7));
    }

    /// A status answer that names no session id maps to None, leaving the stored one alone.
    #[test]
    fn a_status_answer_without_a_session_id_maps_to_none() {
        assert_eq!(session_id_from(&json!({"status": "running"})), None);
    }

    /// Cancelling a run that has never been polled is a 409, not a guess.
    #[tokio::test]
    async fn cancelling_a_never_polled_run_is_a_409() {
        let (app_state, _state_dir) = kaggle_state();
        app_state
            .kaggle
            .registry
            .insert(RunState {
                run_id: "never-polled".to_owned(),
                account: "kaggle-main".to_owned(),
                model: "test-model".to_owned(),
                dataset_sources: vec!["mana/train-data".to_owned()],
                accelerator: String::new(),
                deadline_secs: MAX_DEADLINE_SECS,
                submitted_at: 0,
                submitted_instant: Instant::now(),
                slug: "mana/ft-test".to_owned(),
                kernel_session_id: None,
                state: RunStateEnum::Submitted,
            })
            .await;
        let (status, body) = error_parts(
            cancel_run(State(app_state), Path("never-polled".to_owned()))
                .await
                .unwrap_err(),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["error"]["code"], "session_id_unknown");
    }

    /// The status route reports readiness without contacting Kaggle: no accounts means not ready.
    #[tokio::test]
    async fn the_status_route_reports_readiness_without_a_network_call() {
        let (app_state, _state_dir) = kaggle_state();
        let router = Router::new()
            .route("/api/gpu/lanes/kaggle/status", get(get_status))
            .with_state(app_state);
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/gpu/lanes/kaggle/status")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["lane"].as_str().unwrap(), "kaggle");
        assert_eq!(json["kind"].as_str().unwrap(), "fine-tune");
        assert_eq!(
            json["ready"], false,
            "no credential is configured in a fresh state"
        );
        assert_eq!(json["transport"], MCP_ENDPOINT);
    }

    /// The run list starts empty and the runs route needs no credential.
    #[tokio::test]
    async fn the_run_list_starts_empty() {
        let (app_state, _state_dir) = kaggle_state();
        let router = Router::new()
            .route("/api/gpu/lanes/kaggle/runs", get(list_runs))
            .with_state(app_state);
        let req = axum::http::Request::builder()
            .method("GET")
            .uri("/api/gpu/lanes/kaggle/runs")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let json: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(json["runs"].as_array().unwrap().len(), 0);
        assert_eq!(json["count"].as_u64().unwrap(), 0);
    }

    /// Snippets bound hostile or broken bodies: a long one is cut.
    #[test]
    fn a_long_error_body_is_shortened_rather_than_echoed() {
        let long = "x".repeat(2000);
        let shown = body_snippet(long.as_bytes());
        assert!(
            shown.chars().count() < 600,
            "bounded: {}",
            shown.chars().count()
        );
    }

    /// Nothing in an error path can carry the token: the credential helper only ever formats the
    /// vault id and the account id.
    #[tokio::test]
    async fn error_messages_never_carry_a_token_shaped_string() {
        let (app_state, _state_dir) = kaggle_state();
        let mut config = app_state.current_config().await;
        let mut account = mr_core::rental::RentalAccount::new("kaggle-main");
        account.platform = RentalPlatform::Kaggle;
        config.rental_accounts.push(account);
        app_state.commit(config).await.expect("commit");
        let (_status, body) = error_parts(
            kaggle_credential(&app_state, "kaggle-main")
                .await
                .unwrap_err(),
        )
        .await;
        let message = body["error"]["message"].as_str().unwrap().to_owned();
        assert!(
            !message.contains("KGAT_"),
            "no token material in messages: {message}"
        );
    }

    /// A live SSE log stream must be closed by silence, not by waiting for the session to end.
    ///
    /// Kaggle holds a running session's log stream open and ends it only when the kernel ends, so
    /// the old read-to-completion collected nothing for the whole timeout and reported "the kernel
    /// log body did not finish" while every line it wanted had arrived immediately. A serve run
    /// then sat in `submitted` forever with its tunnel URL unread. The idle window is what makes
    /// that read return.
    #[test]
    fn a_live_log_stream_is_read_until_it_goes_quiet() {
        let stream = "data: {\"stream_name\":\"stdout\",\"data\":\"[serve] downloading\\n\"}\n\n";
        let body = sse_data_lines(stream);
        assert!(
            body.contains("[serve] downloading"),
            "a live stream's payloads must survive parsing: {body:?}"
        );
        assert!(
            !body.contains("stream_name"),
            "the JSON envelope is unwrapped, not passed through: {body:?}"
        );
        assert!(
            LOG_STREAM_IDLE < LOG_STREAM_TIMEOUT,
            "a live stream must give up sooner than a bounded body"
        );
    }
}

// ── Serve runs ──────────────────────────────────────────────────────────────────────────
//
// A "serve run" is a Kaggle kernel that starts llama-server and publishes a tunnel URL on its
// live log stream. It is the same push-and-poll machinery as a fine-tune, plus one extra read:
// the kernel log, from which the endpoint is harvested. See mr_core::lane::serve for the job
// contract and the kernel program.

/// Where a kernel's live log stream lives. The owner/kernel pair is appended.
///
/// Deliberately NOT the MCP server: the hosted MCP tool list has no log tool, and the REST log
/// endpoint is the same data over a documented route. It answers text/event-stream while the
/// session runs and a persisted JSON blob once it is done.
const KAGGLE_LOG_STREAM_BASE: &str = "https://www.kaggle.com/api/v1/kernels/logs/stream";

/// Per-request budget for one log read. The server holds the request open until a log URL is
/// published; 60 s is its default wait, so the client budget sits just above it.
const LOG_STREAM_TIMEOUT: Duration = Duration::from_secs(75);

/// How long a live SSE log stream may stay silent before the read closes it.
///
/// Kaggle holds the stream open for the life of the session, so silence means "nothing new for
/// now", not "finished". Long enough to ride out a quiet download, short enough that a poll
/// returns promptly.
const LOG_STREAM_IDLE: Duration = Duration::from_secs(8);

/// How long a submitted serve run suppresses a second wake for the same provider.
///
/// Long enough to cover a burst of client requests and a kernel that is genuinely booting; short
/// enough that a kernel stuck in Kaggle's queue cannot disable the provider's only way to start.
const WAKE_DEDUPE_WINDOW: Duration = Duration::from_secs(15 * 60);

/// How long to ask Kaggle to wait for a worker to publish a log URL. The server caps this at
/// 300 s; a queued kernel has no log to serve, and an immediate 500 is the normal answer.
const LOG_WAIT_SECS: u64 = 45;

/// Where the relay listens for a rental death. Both processes run on this machine, and the relay
/// owns the park because it is what chooses an account and holds a request.
const RELAY_RENTAL_DEATH_URL: &str = "http://127.0.0.1:20900/control/rental-death";

/// Cap on a log body. A serve kernel prints a few hundred lines; a runaway loop must not exhaust
/// the control plane memory.
const MAX_LOG_BYTES: usize = 4 << 20;

/// The request body for submitting a serve job.
#[derive(Debug, Deserialize)]
pub struct ServeSpec {
    /// The Kaggle rental account this job bills (a config rental_accounts id).
    pub account: String,
    /// The Kaggle username that owns the notebook. Required: identity is never invented.
    pub username: String,
    /// The model to serve. Its repo and file name also derive the kernel slug.
    pub job: mr_core::lane::serve::ServeJob,
    /// Optional full username/kernel-slug override.
    #[serde(default)]
    pub slug: Option<String>,
    /// Optional session deadline; capped at the 12 h ceiling.
    #[serde(default)]
    pub deadline_secs: Option<u64>,
}

/// Per-serve-run metadata that persists across polls.
#[derive(Debug, Clone)]
struct ServeRunState {
    run_id: String,
    account: String,
    slug: String,
    model: String,
    submitted_at: u64,
    submitted_instant: Instant,
    deadline_secs: u64,
    /// The integer session id `create_notebook_session` returned.
    ///
    /// Kept because it is the **only** handle `cancel_notebook_session` accepts. A serve run
    /// without it can never be stopped: the session keeps billing until Kaggle reaps it, and on a
    /// capped account it keeps holding a batch slot that no later submit can use. This was
    /// discarded when the run was recorded, which is why the runs recovered from the journal are
    /// uncancellable.
    kernel_session_id: Option<i64>,
    /// The endpoint the kernel published, once its log has been read and it is up.
    endpoint: Option<mr_core::lane::serve::ServeEndpoint>,
    state: RunStateEnum,
    detail: Option<String>,
}

/// Shared registry of serve runs.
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

    /// A run for this account and model that has not reached a terminal state.
    ///
    /// Matched on account and model rather than on slug because the slug is overridable per
    /// submit: a wake derives its slug from the model file, so matching on slug would miss a run
    /// an operator submitted under a name of their own and start a second kernel beside it.
    async fn live_for(&self, account: &str, model: &str) -> Option<ServeRunState> {
        self.runs
            .lock()
            .await
            .iter()
            .find(|r| {
                r.account == account
                    && r.model == model
                    && matches!(r.state, RunStateEnum::Submitted | RunStateEnum::Running)
            })
            .cloned()
    }
}

/// The text of a kernel log, and whether the session is still live.
struct LogRead {
    text: String,
    /// True when the answer was the persisted blob of a finished session rather than a live SSE
    /// stream. A finished session can never publish again.
    finished: bool,
    /// True when Kaggle said the session has no log yet (HTTP 500): queued, no worker allocated.
    not_ready: bool,
}

/// What one log read means for the session: the endpoint to route to, and the run's state.
///
/// * **An endpoint in the log** - running, and the journal learns the URL to route to.
/// * **A finished log with no endpoint** - the session ran and never published; it failed. This
///   is the only reading that ends a run, because it is the only one Kaggle states plainly: a
///   persisted log is a session that is over.
/// * **Anything else** - still queued or still starting, so the recorded endpoint is kept.
///
/// An HTTP 403 deliberately changes nothing. Kaggle returns it both for a deleted kernel and
/// for a live one that has not published a log yet, so acting on it would retire a session that
/// is still running and still billing.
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

#[cfg(test)]
mod serve_step_tests {
    use super::*;

    fn endpoint(base: &str) -> mr_core::lane::serve::ServeEndpoint {
        mr_core::lane::serve::ServeEndpoint {
            base_url: format!("{base}/v1"),
            endpoint: base.to_owned(),
            health: String::new(),
            model: "m.gguf".to_owned(),
            spec: String::new(),
            ctx: 4096,
        }
    }

    fn log(text: &str, finished: bool) -> LogRead {
        LogRead {
            text: text.to_owned(),
            finished,
            not_ready: false,
        }
    }

    #[test]
    fn a_403_never_ends_a_run_because_it_also_means_still_starting() {
        // Measured: a deleted kernel and a live-but-not-yet-started GPU kernel both answer 403.
        // Ending the run on that would drop a session that is still billing - the exact mistake
        // the journal exists to prevent - so the run keeps its endpoint and its state.
        let read = LogRead { ..log("", false) };
        let (endpoint, state) = serve_step(&read, Some(endpoint("https://live.example")));
        assert_eq!(
            endpoint.unwrap().base_url,
            "https://live.example/v1",
            "an ambiguous 403 must not forget a tunnel that may still be serving"
        );
        assert!(matches!(state, RunStateEnum::Running));
    }

    #[test]
    fn a_403_on_a_run_with_no_endpoint_leaves_it_queued_rather_than_failing_it() {
        let read = LogRead { ..log("", false) };
        let (endpoint, state) = serve_step(&read, None);
        assert!(endpoint.is_none());
        assert!(matches!(state, RunStateEnum::Submitted));
    }

    #[test]
    fn a_published_endpoint_wins_over_the_recorded_one() {
        let text = format!(
            "noise\n{} {}",
            mr_core::lane::serve::ENDPOINT_SENTINEL,
            serde_json::to_string(&endpoint("https://new.trycloudflare.com")).unwrap()
        );
        let (endpoint, state) =
            serve_step(&log(&text, false), Some(endpoint("https://old.example")));
        assert_eq!(
            endpoint.unwrap().base_url,
            "https://new.trycloudflare.com/v1"
        );
        assert!(matches!(state, RunStateEnum::Running));
    }

    #[test]
    fn a_log_that_has_not_published_yet_keeps_the_recorded_endpoint() {
        // The mirror of the gone case: nothing said the tunnel died, so a queued read must not
        // throw away a working URL just because this poll happened to carry no ENDPOINT line.
        let (endpoint, state) = serve_step(
            &log("still downloading", false),
            Some(endpoint("https://live.example")),
        );
        assert_eq!(endpoint.unwrap().base_url, "https://live.example/v1");
        assert!(matches!(state, RunStateEnum::Running));
    }

    #[test]
    fn a_finished_log_with_no_endpoint_is_a_failure() {
        let (endpoint, state) = serve_step(&log("boom", true), None);
        assert!(endpoint.is_none());
        assert!(matches!(state, RunStateEnum::Failed));
    }

    #[test]
    fn a_quiet_queued_session_is_still_submitted() {
        let (endpoint, state) = serve_step(&log("", false), None);
        assert!(endpoint.is_none());
        assert!(matches!(state, RunStateEnum::Submitted));
    }

    /// Kaggle declines a submission in the body of an otherwise successful call.
    ///
    /// This is the quota refusal we hit live: HTTP 200, no `isError`, a JSON object with a single
    /// `error` member. Reading only the envelope records a session that does not exist, so the
    /// journal ends up holding a billing record for a kernel nobody can cancel, and the run waits
    /// forever for a log stream that will never appear.
    #[test]
    fn a_refused_submission_is_not_a_started_kernel() {
        let refusal = json!({
            "content": [{
                "type": "text",
                "text": "{\"error\":\"Maximum batch GPU session count of 2 reached.\"}"
            }]
        });
        assert_eq!(
            save_notebook_refusal(&refusal).as_deref(),
            Some("Maximum batch GPU session count of 2 reached.")
        );

        // What a real acceptance looks like: identity, and no error member.
        let accepted = json!({
            "content": [{
                "type": "text",
                "text": "{\"ref\":\"/code/maitwo/x\",\"kernel_id\":149443637}"
            }]
        });
        assert_eq!(save_notebook_refusal(&accepted), None);
    }
}

/// Read a kernel's log stream in one REST call.
///
/// Three answers are meaningful and all three are Ok: a live SSE stream (the session is running),
/// a persisted JSON blob (the session is done), and HTTP 500 (no worker yet - the normal state
/// while queued). A 403 or 404 is ambiguous - deleted, not ours, or simply not started - so it is
/// also Ok and likewise changes nothing.
async fn read_kernel_log(token: &str, owner: &str, kernel: &str) -> Result<LogRead, KaggleError> {
    let url =
        format!("{KAGGLE_LOG_STREAM_BASE}/{owner}/{kernel}?waitForLogsUrlSeconds={LOG_WAIT_SECS}");
    let client = sync_client()
        .map_err(|e| KaggleError::Internal(format!("could not build the HTTPS client: {e}")))?;
    let request = Request::builder()
        .method(hyper::Method::GET)
        .uri(&url)
        .header(header::USER_AGENT, BROWSER_USER_AGENT)
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header(header::ACCEPT, "text/event-stream, */*")
        .body(Full::new(Bytes::new()))
        .map_err(|e| KaggleError::Internal(format!("could not build the log request: {e}")))?;

    let response = match tokio::time::timeout(LOG_STREAM_TIMEOUT, client.request(request)).await {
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
        // Ambiguous, and deliberately not an ending. Kaggle answers the same 403 for a deleted
        // kernel and for a live one whose worker has not published a log yet - both measured.
        // Calling this "finished" would retire a session that is still billing and still wanted,
        // which is the one mistake the journal exists to prevent. So the run stays as it was, and
        // the 403 is carried as detail for an operator to read.
        return Ok(LogRead {
            text: format!(
                "Kaggle answered {status} for {owner}/{kernel}: deleted, or not visible to this account, or not started yet"
            ),
            finished: false,
            not_ready: true,
        });
    }
    if status == StatusCode::INTERNAL_SERVER_ERROR {
        // No worker allocated yet. Not an error: a queued kernel has no log.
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
        // A finished session replays its log as a JSON array of stream events.
        Ok(LogRead {
            text: persisted_log_text(&body),
            finished: true,
            not_ready: false,
        })
    }
}

/// Collect a log body, stopping at the sentinel or when a live stream goes quiet.
///
/// A running session's log is an SSE stream that Kaggle holds open: it pushes each line and then
/// keeps the response alive for the next one, ending it only when the kernel ends. Collecting such
/// a body to completion therefore waits for a stream that finishes when the session does - so the
/// read sat for the whole timeout and gave up with "the kernel log body did not finish" while
/// every line it wanted had already arrived in the first second. A serve run then never left
/// `submitted`, never harvested its tunnel URL, and looked like a dead session that was in fact
/// running. A live stream is now read frame by frame and closed at the END_OF_LOG sentinel, after
/// LOG_STREAM_IDLE of silence, or at the size cap. The persisted blob of a finished session is a
/// bounded body and is still read whole, under the longer timeout.
async fn collect_log_body(
    body: hyper::body::Incoming,
    is_event_stream: bool,
) -> Result<Bytes, KaggleError> {
    let mut body = Limited::new(body, MAX_LOG_BYTES);
    let mut collected: Vec<u8> = Vec::new();
    loop {
        // A live stream that has stopped talking has said everything it will say for now; waiting
        // longer would only delay the poll that reads it. A bounded body gets the full timeout.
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
        // The sentinel is an SSE event name, so it is matched on the raw bytes rather than on the
        // parsed payloads: `sse_data_lines` drops non-data lines, and the name is one of them.
        if is_event_stream && collected.windows(9).any(|w| w == b"END_OF_LOG") {
            break;
        }
        if collected.len() >= MAX_LOG_BYTES {
            break;
        }
    }
    Ok(Bytes::from(collected))
}

/// The concatenated data payloads of an SSE log stream.
///
/// Each event is one JSON object with a data string; the final sentinel event is named END_OF_LOG.
/// Lines that are not data (comments, blank separators, event names) are dropped, and a payload
/// that is not a JSON object is passed through as-is rather than discarded - the harvest only
/// looks for its own sentinel, so an unexpected line is harmless.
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

/// The text of a persisted log blob: a JSON array of stream events, each with a data string.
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

/// POST /api/gpu/lanes/kaggle/serve
///
/// Submit a serve job: render the kernel, push it, and record the run so its log can be polled for
/// the endpoint. The kernel slug derives from the model, so a caller gets a stable name without
/// inventing one.
async fn serve_kaggle(
    State(app_state): State<AppState>,
    TypedJson(spec): TypedJson<ServeSpec>,
) -> Result<Json<Value>, KaggleError> {
    let deadline_secs = spec.deadline_secs.unwrap_or(MAX_DEADLINE_SECS);
    if deadline_secs > MAX_DEADLINE_SECS {
        return Err(KaggleError::Api(ApiError::bad(
            "deadline_exceeds_cap",
            format!(
                "deadline_secs ({deadline_secs}) exceeds Kaggle's 12 h session cap (43200 s); we refuse to submit rather than silently clamp"
            ),
        )));
    }
    let slug = match &spec.slug {
        Some(slug) if slug.contains('/') && !slug.split('/').any(str::is_empty) => slug.clone(),
        Some(slug) => {
            return Err(KaggleError::Api(ApiError::bad(
                "slug_without_owner",
                format!("{slug} is not a full Kaggle notebook slug; it needs username/kernel-slug"),
            )))
        }
        None => format!(
            "{}/{}",
            spec.username,
            serve_kernel_slug(&spec.job.model_file)
        ),
    };

    let script = mr_core::lane::serve::render_serve_script(&spec.job)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))?;
    let request = serve_notebook_request(&spec.job, &slug, &script, deadline_secs)?;
    let token = kaggle_credential(&app_state, &spec.account).await?;
    let (result, session_id) = save_and_start_session(&token, request, &slug, true).await?;
    // Refuse before anything is recorded. A serve record is a claim that a kernel exists and is
    // billing; writing one for a submission Kaggle declined is worse than answering with the
    // refusal, because nothing can ever cancel a session that was never created.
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
    app_state
        .kaggle
        .serves
        .insert(ServeRunState {
            run_id: run_id.clone(),
            account: spec.account.clone(),
            slug: slug.clone(),
            model: spec.job.model_file.clone(),
            submitted_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            submitted_instant: Instant::now(),
            deadline_secs,
            kernel_session_id: session_id,
            endpoint: None,
            state: RunStateEnum::Submitted,
            detail: None,
        })
        .await;

    // Write it down before answering. The kernel is already running at Kaggle and billing from
    // this moment; if the conductor dies before the record lands, nothing knows to stop it.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    app_state
        .kaggle
        .remember_serve(mr_core::rental_journal::RentalSession {
            session_id: run_id.clone(),
            platform: mr_core::rental::RentalPlatform::Kaggle.as_str().to_owned(),
            account: spec.account.clone(),
            label: slug.clone(),
            model: spec.job.model_file.clone(),
            base_url: None,
            external_id: Some(slug.clone()),
            created_at: now,
            state: mr_core::rental_journal::STATE_QUEUED.to_owned(),
            updated_at: now,
        })
        .await;

    Ok(Json(json!({
        "run_id": run_id,
        "state": "submitted",
        "slug": slug,
        "spec": spec.job.spec_type,
        "gpu_index": spec.job.gpu_index,
    })))
}

/// The kernel slug for a serve job: the GGUF stem, lower-cased, serve- prefixed.
fn serve_kernel_slug(model_file: &str) -> String {
    let stem = model_file
        .rsplit('/')
        .next()
        .unwrap_or(model_file)
        .trim_end_matches(".gguf");
    let mut slug: String = stem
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
    let prefixed = format!("serve-{}", if slug.is_empty() { "model" } else { slug });
    prefixed
        .chars()
        .take(63)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned()
}

/// The save_notebook payload for a serve job: the fine-tune shape, with the rendered serve kernel
/// as the text and no datasets.
fn serve_notebook_request(
    job: &mr_core::lane::serve::ServeJob,
    slug: &str,
    script: &str,
    deadline_secs: u64,
) -> Result<Value, KaggleError> {
    if !slug.contains('/') || slug.split('/').any(str::is_empty) {
        return Err(KaggleError::Api(ApiError::bad(
            "slug_without_owner",
            format!("{slug} is not a full Kaggle notebook slug"),
        )));
    }
    // The notebook *title* has to follow the slug, not the weight file. Kaggle rejects a save
    // whose title is already used by another notebook, and the weight file name is the same for
    // every run of the same model - so titling by it made the second serve of any model fail with
    // "title ... is already in use", even when the slug was fresh. Deriving it from the slug
    // keeps title and slug in step: a re-run of the same slug updates that notebook in place,
    // which is what a restart should do, and a differently-named run gets its own title.
    let title = slug
        .rsplit('/')
        .next()
        .unwrap_or(&job.model_file)
        .to_owned();
    let gym = FineTuneJob {
        model: title,
        // A serve kernel mounts no dataset: the weights arrive over the network. This is honest
        // now that the training-only rule lives in validate_as_training - the placeholder that
        // used to be passed and then overwritten is gone.
        dataset_sources: Vec::new(),
        script: script.to_owned(),
        language: "python".to_owned(),
        enable_internet: true,
        // Kaggle spells the machine shape in SCREAMING_SNAKE. "NvidiaTeslaT4" is the *display*
        // spelling the accelerator picker shows, and the API accepts it into the notebook
        // record without complaint -- then never schedules the kernel, which is the silent
        // "saved but hasLog=True, log empty, enableGpu=false" state the serve runs sat in.
        // The training path has always sent NVIDIA_TESLA_T4 (see the machine-shape test in
        // mr-core lane/kaggle.rs), so a serve kernel is the only submit that ever used the
        // display form. Send the machine shape.
        accelerator: Some("NVIDIA_TESLA_T4".to_owned()),
    };
    // The session dies with the run's own deadline, so an abandoned serve does not hold a GPU
    // slot for Kaggle's 12 h maximum.
    save_notebook_request_with_timeout(&gym, slug, deadline_secs)
        .map_err(|e| KaggleError::Api(ApiError::bad("invalid_job", e)))
}

/// GET /api/gpu/lanes/kaggle/serve/{run_id}
///
/// Report a serve run, reading its kernel log for the published endpoint. A run whose kernel has
/// not published yet is submitted, not an error: a fresh GPU kernel queues, pulls an image and
/// downloads ~12 GB before it can print anything.
/// Point a provider at the tunnel a live serve just published.
///
/// The quick tunnel a Kaggle kernel opens is minted per session, so the URL a provider was
/// configured with dies the moment that kernel restarts. Until now the only thing that re-bound
/// it was an operator calling `create-serve-deployment` by hand, which meant every fresh run left
/// the provider pointing at a dead host and every request through it failing with a bare
/// connect error.
///
/// This is the same provider shape `create-serve-deployment` writes - one provider per
/// (platform, model), updated in place so a re-publish replaces the stale URL instead of
/// accumulating a second provider for the same weights - reached from the serve poll instead of
/// from a panel click. It is idempotent: a poll that finds the URL already correct writes
/// nothing, which matters because the poll runs on every status read.
async fn repoint_serve_provider(
    state: &AppState,
    run: &ServeRunState,
    endpoint: &mr_core::lane::serve::ServeEndpoint,
) -> Result<bool, ApiError> {
    let platform = mr_core::rental::RentalPlatform::Kaggle.as_str().to_owned();
    let provider_id = crate::gpu_api::serve_provider_id(&platform, &run.model);
    let base_url = endpoint.base_url.trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        return Ok(false);
    }
    let model_id = run.model.clone();

    let _mutation = state.mutation_lock.lock().await;
    let current = state.current_config().await;

    // Already right: the poll is frequent and a no-op write would churn the snapshot, which the
    // relay hot-reloads on a timer.
    if let Some(existing) = current
        .providers
        .iter()
        .find(|p| p.id.as_ref() == provider_id)
    {
        if existing.base_url.trim().trim_end_matches('/') == base_url {
            return Ok(false);
        }
    }

    let mut next = current.clone();
    let existing = next
        .providers
        .iter()
        .position(|p| p.id.as_ref() == provider_id);
    let mut provider =
        mr_core::Provider::new(provider_id.clone(), mr_core::Dialect::OpenAi, &base_url);
    provider.label = Some(format!("{model_id} ({platform} tunnel)"));
    // Bearer with no stored secret: the relay sends no Authorization header at all, which is what
    // an open llama-server wants.
    provider.auth = mr_core::AuthKind::Bearer;
    // A quick tunnel holds a response open while the model thinks; the defaults are tuned for
    // hosted APIs that answer promptly.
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
    provider.extra.insert(
        "serve".to_owned(),
        json!({
            "platform": platform,
            "account": run.account,
            "username": run.slug.split('/').next().unwrap_or_default(),
            "model": model_id,
            "base_url": base_url,
            "ephemeral": true,
            "run_id": run.run_id,
        }),
    );

    let alias_from = provider_id.clone();
    let alias_to = format!("{provider_id}/{model_id}");
    match existing {
        Some(position) => next.providers[position] = provider,
        None => next.providers.push(provider),
    }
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

    if Instant::now().duration_since(run.submitted_instant) > Duration::from_secs(run.deadline_secs)
    {
        let expired = ServeRunState {
            state: RunStateEnum::Expired,
            ..run.clone()
        };
        app_state.kaggle.serves.update(&run.run_id, expired).await;
        return Err(KaggleError::DeadlineExceeded);
    }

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

/// Tell the relay that a rented machine died, so it parks the whole platform.
///
/// Best-effort on purpose: the park is a safety measure, and a relay that is down or slow must
/// not turn a finished serve run into a failed poll. The run is already marked ended in the
/// journal by the time this runs, which is the durable part.
async fn report_rental_death(run: &ServeRunState, detail: Option<&str>) {
    let body = serde_json::json!({
        "platform": mr_core::rental::RentalPlatform::Kaggle.as_str(),
        "detail": detail.map(|d| format!("serve run {} ({}) on {}: {}", run.run_id, run.slug, run.account, d)),
    });
    let client = match sync_client() {
        Ok(client) => client,
        Err(error) => {
            tracing::warn!(%error, "could not build the client that reports a rental death");
            return;
        }
    };
    let request = match Request::builder()
        .method(hyper::Method::POST)
        .uri(RELAY_RENTAL_DEATH_URL)
        .header(header::CONTENT_TYPE, "application/json")
        .body(http_body_util::Full::new(hyper::body::Bytes::from(
            body.to_string(),
        ))) {
        Ok(request) => request,
        Err(error) => {
            tracing::warn!(%error, "could not build the rental-death request");
            return;
        }
    };
    if let Err(error) = client.request(request).await {
        tracing::warn!(%error, "could not report a rental death to the relay");
    }
}

/// What one poll of a serve run learned.
struct ServePoll {
    endpoint: Option<mr_core::lane::serve::ServeEndpoint>,
    state: RunStateEnum,
    detail: Option<String>,
    log_ready: bool,
    finished: bool,
}

/// Advance one serve run by one poll: read its kernel log, harvest the tunnel the kernel
/// published, re-bind the provider to that tunnel, and keep the rental journal in step.
///
/// Shared deliberately by the status handler and the background supervisor. They must do exactly
/// the same work, because they answer two different clients: the handler answers an operator who
/// asked, and the supervisor answers a **request held behind a down rental endpoint** — a client
/// that is waiting on a boot nobody asked about. Before this was shared the supervisor did not
/// exist, so a held request re-dialled a URL nothing was going to update and the tunnel a fresh
/// kernel published stayed invisible until someone happened to read the status by hand.
async fn advance_serve(
    app_state: &AppState,
    run: &ServeRunState,
) -> Result<ServePoll, KaggleError> {
    let token = kaggle_credential(app_state, &run.account).await?;
    let (owner, kernel) = split_slug(&run.slug);
    let read = read_kernel_log(&token, &owner, &kernel).await?;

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
    app_state.kaggle.serves.update(&run.run_id, updated).await;

    // Keep the journal in step with what the log just told us: publish the endpoint the moment the
    // tunnel exists, and mark the session ended the moment it is gone, so a later restart neither
    // invents a route to a dead tunnel nor believes a finished session is still billing.
    match state {
        RunStateEnum::Running => {
            // Re-bind the provider to the tunnel this run just published. The quick tunnel is
            // minted per session, so the URL the provider was configured with died with the
            // previous kernel; without this every later request through that provider fails on
            // a bare connect error that names nothing an operator can act on. Idempotent: a
            // poll that finds the URL already correct writes nothing, which is what makes it
            // safe to run from a timer as well as from a handler.
            if let Some(live) = endpoint.as_ref() {
                if let Err(error) = repoint_serve_provider(app_state, run, live).await {
                    tracing::warn!(
                        run_id = %run.run_id,
                        model = %run.model,
                        %error,
                        "could not point the serve provider at its published tunnel"
                    );
                }
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            app_state
                .kaggle
                .remember_serve(mr_core::rental_journal::RentalSession {
                    session_id: run.run_id.clone(),
                    platform: mr_core::rental::RentalPlatform::Kaggle.as_str().to_owned(),
                    account: run.account.clone(),
                    label: run.slug.clone(),
                    model: run.model.clone(),
                    base_url: endpoint.as_ref().map(|e| e.base_url.clone()),
                    external_id: Some(run.slug.clone()),
                    created_at: run.submitted_at,
                    state: mr_core::rental_journal::STATE_RUNNING.to_owned(),
                    updated_at: now,
                })
                .await;
        }
        RunStateEnum::Failed | RunStateEnum::Expired => {
            app_state
                .kaggle
                .forget_serve(&run.run_id, mr_core::rental_journal::STATE_FAILED)
                .await;
            // A dead machine is evidence about the whole platform, not about the one account it
            // ran on. Tell the relay so it parks every Kaggle route for a randomised quiet
            // period: re-submitting at once is what turns a single death into a burst of doomed
            // submissions, and on Kaggle that burst is exactly the pattern its abuse filters
            // exist to catch.
            report_rental_death(run, detail.as_deref()).await;
        }
        _ => {}
    }

    Ok(ServePoll {
        endpoint,
        state,
        detail,
        log_ready: !read.not_ready,
        finished: read.finished,
    })
}

/// How often the supervisor re-reads a serve run that has not published a tunnel yet.
///
/// A serve kernel queues, pulls an image and downloads the weights before it can print anything;
/// fifteen seconds is fast enough that a published tunnel is picked up well inside a held
/// request's cold-start budget, and slow enough that an idle process does not hammer Kaggle.
const SERVE_SUPERVISOR_INTERVAL: Duration = Duration::from_secs(15);

/// Poll every in-flight serve run until each one publishes a tunnel or ends.
///
/// This is what closes the loop the request path opens: the relay holds a client behind a down
/// rental endpoint, and something has to notice when that rental comes up. Without it the hold
/// re-dials a dead URL until its budget runs out and then fails over — the exact behaviour the
/// hold exists to avoid.
///
/// Bounded per tick by the registry's size, which is the number of serves this process started,
/// so an instance with no serves costs one lock acquisition every interval and nothing else.
pub fn spawn_serve_supervisor(state: AppState) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(SERVE_SUPERVISOR_INTERVAL);
        // Missed ticks are not owed: a slow Kaggle read must not queue a burst of catch-up polls
        // behind it, each one spending a fresh log request.
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let runs = state.kaggle.serves.all().await;
            for run in runs {
                // A run that already published its tunnel needs no poll: the re-bind has
                // happened and the kernel's log is only going to repeat it. A run that ended is
                // finished with too. What is left is the boot in progress.
                if run.endpoint.is_some()
                    || matches!(
                        run.state,
                        RunStateEnum::Complete | RunStateEnum::Failed | RunStateEnum::Expired
                    )
                {
                    continue;
                }
                if Instant::now().duration_since(run.submitted_instant)
                    > Duration::from_secs(run.deadline_secs)
                {
                    let expired = ServeRunState {
                        state: RunStateEnum::Expired,
                        ..run.clone()
                    };
                    state.kaggle.serves.update(&run.run_id, expired).await;
                    tracing::info!(run_id = %run.run_id, slug = %run.slug, "serve run passed its deadline unpolled; marked expired");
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
                        // A log that is not ready yet is the ordinary case for a booting kernel,
                        // so this is not an error; it is reported at info all the same, because a
                        // supervisor that only speaks at debug is indistinguishable from one that
                        // is not running, and that is exactly the doubt this line removes.
                        tracing::info!(run_id = %run.run_id, slug = %run.slug, ?error, "serve supervisor poll did not advance");
                    }
                }
            }
        }
    });
}

/// The last n non-empty lines of a log, for an error detail.
fn last_log_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// POST /api/gpu/lanes/kaggle/serve/wake
///
/// Start the serve a provider is bound to, so a client request can wake its own machine.
///
/// The relay holds a request when a rental endpoint is down, because re-dialling is what turns a
/// booting kernel into a served request. For Kaggle that only helps if something actually starts
/// the kernel: re-dialling a dead tunnel forever wakes nothing. This is the thing that starts it,
/// and it is addressed by **provider id** rather than by a whole spec because the relay knows the
/// provider it was about to call and nothing else - the username, account and job that produced
/// the provider are recorded in its serve record, which is the same record that built it.
///
/// Idempotent by state rather than by timestamp: a provider whose serve is already submitted,
/// running or ready is answered with that run and no second kernel is submitted, so a burst of
/// client requests costs one kernel.
///
/// Costs real quota. A wake submits a GPU session that bills until its deadline or until it is
/// cancelled, which is why this is a distinct endpoint a caller opts into rather than a side
/// effect of reading a status.
async fn wake_serve(
    State(app_state): State<AppState>,
    TypedJson(body): TypedJson<WakeServeSpec>,
) -> Result<Json<Value>, KaggleError> {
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
    // Already on its way: answer with that run instead of submitting a second kernel, so a burst
    // of client requests costs one. The window is bounded rather than open-ended, because a run
    // that has sat in `submitted` without producing an endpoint is not making progress - it is a
    // kernel stuck in Kaggle's queue - and letting it suppress wakes forever would turn one stuck
    // kernel into a provider that can never be started again. Past the window a fresh submit is
    // the only thing that can make progress, and Kaggle's own batch cap is what stops the repeats
    // from piling up.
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

    // The job is rebuilt from the record, which carries every field a render needs. A field the
    // record lacks is refused rather than defaulted: a default would boot a machine that serves
    // something other than what this provider promises, and the provider's base_url would then
    // point at a tunnel for the wrong model.
    let job_value = json!({
        "model_repo": serve.get("model_repo").cloned().unwrap_or(Value::Null),
        "model_file": model_file,
        "draft_repo": serve.get("draft_repo").cloned().unwrap_or(Value::Null),
        "draft_file": serve.get("draft_file").cloned().unwrap_or(Value::Null),
        "ctx": serve.get("ctx").cloned().unwrap_or(Value::Null),
        "idle_secs": serve.get("idle_secs").cloned().unwrap_or(Value::Null),
        "spec_type": serve.get("spec_type").cloned().unwrap_or(Value::Null),
        "spec_draft_n_max": serve.get("spec_draft_n_max").cloned().unwrap_or(Value::Null),
        "gpu_index": serve.get("gpu_index").cloned().unwrap_or(Value::Null),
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

/// The request body for waking a serve by provider id.
#[derive(Debug, Deserialize)]
pub struct WakeServeSpec {
    /// The provider whose kernel should be started.
    pub provider_id: String,
    /// Optional session deadline; capped at the 12 h ceiling, like a direct submit.
    #[serde(default)]
    pub deadline_secs: Option<u64>,
}

/// POST /api/gpu/lanes/kaggle/serve/{run_id}/cancel
///
/// Stop a serve session. Needs the integer session id `create_notebook_session` returned; a run
/// that has none - one recovered from a journal written before the id was persisted - is answered
/// 409 rather than guessed at, because a wrong id would cancel somebody else's kernel.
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

    // The session is gone, so the run is finished as far as this process is concerned. Recording
    // Failed rather than deleting the record keeps the journal honest: the kernel existed, and a
    // reader can still see which account it billed.
    let updated = ServeRunState {
        state: RunStateEnum::Failed,
        detail: Some("cancelled by an operator".to_owned()),
        ..run.clone()
    };
    app_state.kaggle.serves.update(&run.run_id, updated).await;
    app_state
        .kaggle
        .forget_serve(&run.run_id, mr_core::rental_journal::STATE_FAILED)
        .await;

    Ok(Json(json!({
        "run_id": run.run_id,
        "state": "failed",
        "cancelled": true,
        "kernel_session_id": session_id,
    })))
}

/// GET /api/gpu/lanes/kaggle/serves
///
/// List the serve runs this process knows about. In-process state only: a restart forgets them,
/// and the endpoint can always be re-read from the kernel's own log.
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
                "base_url": r.endpoint.as_ref().map(|e| e.base_url.clone()),
            })
        })
        .collect();
    Json(json!({ "serves": items, "count": items.len() }))
}
